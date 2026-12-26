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
pub(crate) fn dependency_dir(name: &str, path: &Path) -> bool {
    matches!(name, "node_modules" | "checkouts" | "SourcePackages" | "repositories" | "Pods")
        // A checkout named like a dependency folder is still a checkout.
        && std::fs::symlink_metadata(path.join(".git")).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        && !crate::hints::is_git_dir(path)
}

pub(crate) fn applies(bucket: &str, tags: &[String], action: ActionKind, is_virtual: bool) -> bool {
    !is_virtual && matches!(action, ActionKind::Delete | ActionKind::Trash) && (bucket == "build" || tags.iter().any(|tag| tag == "build-output"))
}

/// Reuse the credential walk for two other things an ordinary build folder can
/// hide. A checkout or private cache needs stronger protection than a key alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum Finding {
    Clear,
    Credential,
    Protected(Protected),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum Protected {
    Checkout,
    PrivateGo,
}

impl Protected {
    fn reason(self) -> &'static str {
        match self {
            Self::Checkout => "the build folder contains a Git repository",
            Self::PrivateGo => "the build folder may contain a private Go cache. Check it separately",
        }
    }
}

pub(crate) fn below(dir: &Path, inner: Option<&serde_json::Value>) -> Result<Finding, String> {
    let root = std::fs::symlink_metadata(dir).map_err(|e| e.to_string())?;
    if root.file_type().is_file() {
        return Ok(Finding::Clear);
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
    use crate::hints::{git_marker, Look};
    let kept: std::collections::HashSet<_> = inner.and_then(|v| v.as_array()).into_iter().flatten()
        .filter_map(|v| v.as_str()).map(Path::new).collect();
    let credential = std::cell::Cell::new(false);
    let hit = crate::hints::first_below(
        dir,
        &|path, is_dir| {
            let Some(name) = path.file_name().map(|n| n.to_string_lossy()) else { return Look::Go };
            if is_dir && (kept.contains(path) || dependency_dir(&name, path)) {
                return Look::Skip;
            }
            if git_marker(path) || (is_dir && crate::providers::go::cache_marker(path)) {
                return Look::Hit;
            }
            if !is_dir && !credential.get() && credential_name(&name) {
                credential.set(true);
            }
            Look::Go
        },
        root_dev,
    );
    match hit {
        Ok(Some(path)) if git_marker(&path) => Ok(Finding::Protected(Protected::Checkout)),
        Ok(Some(_)) => Ok(Finding::Protected(Protected::PrivateGo)),
        // A later read failure cannot turn a known credential into an
        // incomplete check that a forced clean with a stale report can pass.
        _ if credential.get() => Ok(Finding::Credential),
        Ok(None) => Ok(Finding::Clear),
        Err(e) => Err(e),
    }
}

/// A folder's answer, kept while its size, file count and newest file stay the same: an
/// added, removed or rewritten file changes one of them. Walking every build folder again
/// on each scan cost 1.4 to 2.3 seconds. Cleaning always checks again.
#[derive(serde::Serialize, serde::Deserialize)]
struct Seen {
    bytes: u64,
    files: u64,
    newest: i64,
    // Older boolean answers did not check for Git or Go. Deserialization
    // deliberately misses those so the next scan inspects the folder again.
    found: Finding,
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

pub(crate) fn checks(raws: &[crate::providers::Raw], cat: &crate::catalog::Catalog, cfg: &crate::config::Config) -> HashMap<PathBuf, Result<Finding, String>> {
    let seen = load_seen();
    let answers: Vec<(&PathBuf, Option<&crate::fsutil::Sized>, Result<Finding, String>)> = raws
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
                None => below(&raw.path, raw.meta.get("inner")),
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
pub(crate) fn review(result: &Result<Finding, String>, tier: &mut Tier, reasons: &mut Vec<String>, risks: &mut Vec<Risk>) {
    let (reason, message) = match result {
        Ok(Finding::Credential) => ("holds a likely credential", "deleting it erases a file poo cannot recreate"),
        Err(_) => ("could not finish checking it for credentials", "it could hold a file poo cannot recreate"),
        Ok(Finding::Clear) => return,
        Ok(Finding::Protected(guard)) => {
            *tier = Tier::Protected;
            if !risks.iter().any(|r| r.tag == "protected-contents") {
                reasons.push(guard.reason().into());
                risks.push(Risk::new("protected-contents", RiskLevel::Danger, guard.reason()));
            }
            return;
        }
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
    let (message, found) = match below(Path::new(&item.path), item.meta.get("inner")) {
        Ok(Finding::Credential) => ("holds a likely credential", true),
        Err(_) => ("could not finish checking it for credentials", false),
        Ok(Finding::Clear) => return Ok(vec![]),
        Ok(Finding::Protected(guard)) => {
            if !item.risks.iter().any(|r| r.tag == "protected-contents") {
                forget(Path::new(&item.path));
            }
            return Err(guard.reason().into());
        }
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
    fn old_checks_do_not_clear_a_folder_for_new_guards() {
        let old = serde_json::json!({"bytes":1, "files":1, "newest":1, "found":false});
        assert!(serde_json::from_value::<Seen>(old).is_err());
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
            assert_eq!(below(&dir, None).unwrap() == Finding::Credential, expected, "{fixture}");
            std::fs::remove_file(path).unwrap();
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("missing", dir.join(".build/.env")).unwrap();
            assert_eq!(below(&dir, None).unwrap(), Finding::Credential);
            assert!(below(&dir.join(".build/.env"), None).is_err());
            std::fs::remove_file(dir.join(".build/.env")).unwrap();
        }
        assert!(below(&dir.join("missing"), None).is_err());
        std::fs::write(dir.join("build-file"), "synthetic").unwrap();
        assert_eq!(below(&dir.join("build-file"), None).unwrap(), Finding::Clear);

        // A key cannot hide a stronger refusal. A retained inner item, on
        // the other hand, is checked separately when it is selected.
        std::fs::write(dir.join("signing.key"), "test").unwrap();
        let modules = dir.join("modules");
        std::fs::create_dir_all(modules.join("cache/download")).unwrap();
        std::fs::create_dir_all(modules.join("example.com/dep@v1.0.0")).unwrap();
        std::fs::write(modules.join("example.com/dep@v1.0.0/main.go"), "keep edits").unwrap();
        assert_eq!(below(&dir, None).unwrap(), Finding::Protected(Protected::PrivateGo));
        let kept = serde_json::json!([modules]);
        assert_eq!(below(&dir, Some(&kept)).unwrap(), Finding::Credential);
        std::fs::create_dir_all(dir.join("node_modules/.git")).unwrap();
        assert_eq!(below(&dir, Some(&kept)).unwrap(), Finding::Protected(Protected::Checkout));
    }
}
