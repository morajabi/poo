//! Names that indicate a build folder may contain files a rebuild cannot recreate.
use crate::clean::CleanOptions;
use crate::model::{ActionKind, Item, Risk, RiskLevel, Tier};
use rayon::prelude::*;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

fn env_name(name: &str) -> bool {
    name == ".env" || name.starts_with(".env.") || (name.starts_with('.') && name.ends_with(".env"))
}

pub(crate) fn credential_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let env = env_name(&name);
    if env && (name.ends_with(".d.ts") || name.split('.').any(|part| matches!(part, "example" | "sample" | "template" | "dist" | "defaults"))) {
        return false;
    }
    env
        || matches!(
            name.as_str(),
            "id_rsa" | "id_dsa" | "id_ecdsa" | "id_ed25519" | "key.properties" | "signing.pem" | "service-account.json"
        )
        // Android's debug.keystore is made again on the next debug build.
        || (name != "debug.keystore" && [".p12", ".pfx", ".p8", ".jks", ".keystore", ".key"].iter().any(|suffix| name.ends_with(suffix)))
}

/// Downloaded dependencies: reinstalling brings back every file in them, test keys included
/// (GRDB alone ships a .pfx). Not looked into, which also keeps the walk short.
fn dependency_dir(name: &str) -> bool {
    matches!(name, "node_modules" | "checkouts" | "SourcePackages" | "repositories" | "Pods")
}

pub(crate) fn applies(bucket: &str, tags: &[String], action: ActionKind, is_virtual: bool) -> bool {
    !is_virtual && matches!(action, ActionKind::Delete | ActionKind::Trash) && (bucket == "build" || tags.iter().any(|tag| tag == "build-output"))
}

pub(crate) fn below(dir: &Path) -> Result<bool, String> {
    let root = std::fs::symlink_metadata(dir).map_err(|e| e.to_string())?;
    if root.file_type().is_file() {
        return Ok(false);
    }
    if !root.file_type().is_dir() {
        return Err("build output is not a directory".into());
    }
    #[cfg(unix)]
    let root_dev = {
        use std::os::unix::fs::MetadataExt;
        Some(root.dev())
    };
    #[cfg(not(unix))]
    let root_dev = None;
    use crate::hints::Look;
    crate::hints::first_below(
        dir,
        &|path, is_dir| {
            let Some(name) = path.file_name().map(|n| n.to_string_lossy()) else { return Look::Go };
            match is_dir {
                true if dependency_dir(&name) => Look::Skip,
                false if credential_name(&name) => Look::Hit,
                _ => Look::Go,
            }
        },
        root_dev,
    )
    .map(|hit| hit.is_some())
}

/// A folder's answer, kept while its size, file count and newest file stay the same: an
/// added, removed or rewritten file changes one of them. Walking every build folder again
/// on each scan cost 1.4 to 2.3 seconds. Cleaning always checks again.
#[derive(serde::Serialize, serde::Deserialize)]
struct Seen {
    bytes: u64,
    files: u64,
    newest: i64,
    found: bool,
}

fn cache_path() -> PathBuf {
    crate::config::state_dir().join("credential-checks.json")
}

fn load_seen() -> HashMap<PathBuf, Seen> {
    std::fs::read(cache_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn save_seen<K: serde::Serialize + std::hash::Hash + Eq>(seen: &HashMap<K, Seen>) {
    let path = cache_path();
    let _ = std::fs::create_dir_all(crate::config::state_dir());
    if let Ok(bytes) = serde_json::to_vec(seen) {
        let _ = crate::util::replace_file(&path, bytes);
    }
}

/// Forget a folder's answer, so the next scan walks it again.
fn forget(path: &Path) {
    let mut seen = load_seen();
    if seen.remove(path).is_some() {
        save_seen(&seen);
    }
}

pub(crate) fn checks(raws: &[crate::providers::Raw], cat: &crate::catalog::Catalog, cfg: &crate::config::Config) -> HashMap<PathBuf, Result<bool, String>> {
    let seen = load_seen();
    let answers: Vec<(&PathBuf, Option<&crate::fsutil::Sized>, Result<bool, String>)> = raws
        .par_iter()
        .filter_map(|raw| {
            let rule = cat.rule(&raw.rule)?;
            let size = raw.sized.as_ref().map(|(size, _)| size);
            let bytes = size.map_or(0, |s| s.bytes);
            let size_unknown = raw.meta.get("size_unknown").and_then(|v| v.as_bool()) == Some(true);
            if bytes < cfg.scan.min_item_bytes.max(rule.min_bytes) && !size_unknown {
                return None;
            }
            if !applies(&rule.bucket, &rule.tags, raw.action.unwrap_or(rule.action), raw.is_virtual) {
                return None;
            }
            let cached = size.zip(seen.get(&raw.path)).filter(|(s, c)| (s.bytes, s.files, s.newest) == (c.bytes, c.files, c.newest));
            let answer = match cached {
                Some((_, c)) => Ok(c.found),
                None => below(&raw.path),
            };
            Some((&raw.path, size, answer))
        })
        .collect();
    // Only answers poo is sure of, for the folders this scan found.
    let keep: HashMap<&PathBuf, Seen> = answers
        .iter()
        .filter_map(|(path, size, answer)| {
            let (s, found) = (size.as_ref()?, *answer.as_ref().ok()?);
            Some((*path, Seen { bytes: s.bytes, files: s.files, newest: s.newest, found }))
        })
        .collect();
    save_seen(&keep);
    answers.into_iter().map(|(path, _, answer)| (path.clone(), answer)).collect()
}

/// Add the same generic review reason without disclosing any nested name.
pub(crate) fn review(result: &Result<bool, String>, tier: &mut Tier, reasons: &mut Vec<String>, risks: &mut Vec<Risk>) {
    let (reason, message) = match result {
        Ok(true) => ("holds a likely credential", "deleting it erases a file poo cannot recreate"),
        Err(_) => ("could not finish checking it for credentials", "it could hold a file poo cannot recreate"),
        Ok(false) => return,
    };
    if tier.rank() < Tier::Review.rank() {
        *tier = Tier::Review;
    }
    reasons.push(reason.into());
    let tag = if result.is_ok() { "credential" } else { "credential-check-incomplete" };
    risks.push(Risk::new(tag, RiskLevel::Force, message));
}

pub(crate) fn admit(item: &Item, rule: &crate::catalog::Rule, opts: &CleanOptions) -> Result<Vec<String>, String> {
    if !applies(
        &rule.bucket,
        &rule.tags,
        if item.meta.get("owner_cleanup").and_then(|v| v.as_bool()) == Some(true) { ActionKind::Delete } else { item.action.kind },
        item.path.contains("://"),
    ) {
        return Ok(vec![]);
    }
    let (message, found) = match below(Path::new(&item.path)) {
        Ok(true) => ("holds a likely credential", true),
        Err(_) => ("could not finish checking it for credentials", false),
        Ok(false) => return Ok(vec![]),
    };
    let unflagged = found && !item.risks.iter().any(|risk| risk.tag == "credential");
    if unflagged {
        // A file renamed to a credential's name changes no size: walk it again next scan.
        forget(Path::new(&item.path));
    }
    if opts.actor.starts_with("schedule") || opts.actor.starts_with("hook") || opts.unattended {
        return Err(format!("{}; only removed when someone picks it", message));
    }
    if unflagged {
        return Err("a likely credential appeared since the scan; rescan before cleaning".into());
    }
    if !found && opts.mode < RiskLevel::Force {
        return Err(format!("{} (needs --include-in-use)", message));
    }
    Ok(vec![message.into()])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn names_and_build_scope() {
        for name in [
            ".env",
            ".dev.env",
            ".env.production",
            "AuthKey_X.p8",
            "Release.JKS",
            "id_ed25519",
            "key.properties",
            "signing.pem",
            "private.key",
            "signing.key",
            "service-account.json",
            "api.example.com.p12",
            "release.key",
        ] {
            assert!(credential_name(name), "{name}");
        }
        for name in [".ENV.Example", ".env.example.local", ".env.d.ts", ".env.local.template", "id_rsa.pub", "cacert.pem", "service_account.py", "other.pem"] {
            assert!(!credential_name(name), "{name}");
        }
        assert!(applies("xcode", &["build-output".into()], ActionKind::Delete, false));
        assert!(!applies("build", &[], ActionKind::Command, false));
    }

    #[test]
    fn incomplete_checks_have_a_distinct_risk() {
        let mut tier = Tier::Junk;
        let mut reasons = vec![];
        let mut risks = vec![];
        review(&Err("unreadable".into()), &mut tier, &mut reasons, &mut risks);
        assert_eq!(risks[0].tag, "credential-check-incomplete");
        assert!(tier.rank() >= Tier::Review.rank());
    }

    #[test]
    fn nested_files_and_dependency_examples() {
        let dir = std::env::temp_dir().join(format!("poo-credentials-unit-{}", std::process::id()));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(dir.clone());
        for (fixture, expected) in [
            ("package/my-project/tests/data/.env", true),
            ("release/signing.key", true),
            ("app/build/outputs/release.jks", true),
            ("node_modules/pkg/.env", false),
            (".build/checkouts/GRDB.swift/Tests/vsixtest_TemporaryKey.pfx", false),
            ("SourcePackages/checkouts/x/Tests/fixtures/test.p12", false),
            ("Pods/Firebase/key.p8", false),
            ("app/build/intermediates/debug.keystore", false),
        ] {
            let path = dir.join(fixture);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "synthetic").unwrap();
            assert_eq!(below(&dir).unwrap(), expected, "{fixture}");
            std::fs::remove_file(path).unwrap();
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("missing", dir.join(".build/.env")).unwrap();
            assert!(below(&dir).unwrap());
            assert!(below(&dir.join(".build/.env")).is_err());
            std::fs::remove_file(dir.join(".build/.env")).unwrap();
        }
        assert!(below(&dir.join("missing")).is_err());
        std::fs::write(dir.join("build-file"), "synthetic").unwrap();
        assert!(!below(&dir.join("build-file")).unwrap());
    }
}
