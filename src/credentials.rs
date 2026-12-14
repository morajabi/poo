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
    if name.rsplit('.').next().is_some_and(|part| {
        matches!(
            part,
            "example" | "sample" | "template" | "dist" | "defaults"
        )
    }) {
        return false;
    }
    env_name(&name)
        || matches!(
            name.as_str(),
            "id_rsa"
                | "id_dsa"
                | "id_ecdsa"
                | "id_ed25519"
                | "key.properties"
                | "signing.pem"
                | "private.key"
                | "signing.key"
                | "service-account.json"
        )
        || [".p12", ".pfx", ".p8", ".jks", ".keystore"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
}

pub(crate) fn applies(bucket: &str, tags: &[String], action: ActionKind, is_virtual: bool) -> bool {
    !is_virtual
        && matches!(action, ActionKind::Delete | ActionKind::Trash)
        && (bucket == "build" || tags.iter().any(|tag| tag == "build-output"))
}

pub(crate) fn below(dir: &Path) -> Result<bool, String> {
    let root = std::fs::symlink_metadata(dir).map_err(|e| e.to_string())?;
    if !root.file_type().is_dir() {
        return Err("build output is not a directory".into());
    }
    #[cfg(unix)]
    let root_dev = { use std::os::unix::fs::MetadataExt; Some(root.dev()) };
    #[cfg(not(unix))]
    let root_dev = None;
    crate::hints::first_below(dir, &|path, is_dir| {
        if is_dir {
            return false;
        }
        let Some(name) = path.file_name() else {
            return false;
        };
        let name = name.to_string_lossy();
        if !credential_name(&name) {
            return false;
        }
        let parts: Vec<_> = path.parent().and_then(|p| p.strip_prefix(dir).ok())
            .into_iter().flat_map(|p| p.components())
            .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase()).collect();
        let excluded = parts.iter().enumerate().any(|(i, part)| {
            // Only a package's own .env is packaged data, including scoped packages.
            let package_root = part == "node_modules" && name.eq_ignore_ascii_case(".env")
                && (parts.len() == i + 2 || (parts.len() == i + 3 && parts[i + 1].starts_with('@')));
            let fixture = matches!(part.as_str(), "node_modules" | "package" | "checkouts")
                && i + 3 < parts.len()
                && parts[i + 2..].windows(2).any(|w| matches!(w[0].as_str(), "test" | "tests")
                    && matches!(w[1].as_str(), "data" | "fixtures"));
            package_root || fixture
        });
        !excluded
    }, root_dev)
    .map(|hit| hit.is_some())
}

pub(crate) fn checks(
    raws: &[crate::providers::Raw],
    cat: &crate::catalog::Catalog,
    cfg: &crate::config::Config,
) -> HashMap<PathBuf, Result<bool, String>> {
    raws.par_iter()
        .filter_map(|raw| {
            let rule = cat.rule(&raw.rule)?;
            let bytes = raw.sized.as_ref().map_or(0, |(size, _)| size.bytes);
            let size_unknown = raw.meta.get("size_unknown").and_then(|v| v.as_bool()) == Some(true);
            if bytes < cfg.scan.min_item_bytes.max(rule.min_bytes) && !size_unknown {
                return None;
            }
            applies(
                &rule.bucket,
                &rule.tags,
                raw.action.unwrap_or(rule.action),
                raw.is_virtual,
            )
            .then(|| (raw.path.clone(), below(&raw.path)))
        })
        .collect()
}

/// Add the same generic review reason without disclosing any nested name.
pub(crate) fn review(
    result: &Result<bool, String>,
    tier: &mut Tier,
    reasons: &mut Vec<String>,
    risks: &mut Vec<Risk>,
) {
    let (reason, message) = match result {
        Ok(true) => (
            "holds a likely credential",
            "deleting it erases a file poo cannot recreate",
        ),
        Err(_) => (
            "could not finish checking it for credentials",
            "it could hold a file poo cannot recreate",
        ),
        Ok(false) => return,
    };
    if tier.rank() < Tier::Review.rank() {
        *tier = Tier::Review;
    }
    reasons.push(reason.into());
    let tag = if result.is_ok() {
        "credential"
    } else {
        "credential-check-incomplete"
    };
    risks.push(Risk::new(tag, RiskLevel::Force, message));
}

pub(crate) fn admit(
    item: &Item,
    rule: &crate::catalog::Rule,
    opts: &CleanOptions,
) -> Result<Vec<String>, String> {
    if !applies(
        &rule.bucket,
        &rule.tags,
        item.action.kind,
        item.path.contains("://"),
    ) {
        return Ok(vec![]);
    }
    let (message, found) = match below(Path::new(&item.path)) {
        Ok(true) => ("holds a likely credential", true),
        Err(_) => ("could not finish checking it for credentials", false),
        Ok(false) => return Ok(vec![]),
    };
    if opts.actor.starts_with("schedule") || opts.actor.starts_with("hook") || opts.unattended {
        return Err(format!("{}; only removed when someone picks it", message));
    }
    if found && !item.risks.iter().any(|risk| risk.tag == "credential") {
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
            "release.jks",
            "id_ed25519",
            "key.properties",
            "signing.pem",
            "private.key",
            "signing.key",
            "service-account.json",
            "api.example.com.p12",
        ] {
            assert!(credential_name(name), "{name}");
        }
        for name in [
            ".env.example",
            ".env.local.template",
            "id_rsa.pub",
            "cacert.pem",
            "service_account.py",
            "other.pem",
        ] {
            assert!(!credential_name(name), "{name}");
        }
        assert!(applies(
            "xcode",
            &["build-output".into()],
            ActionKind::Delete,
            false
        ));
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
        std::fs::create_dir_all(dir.join("node_modules/pkg")).unwrap();
        let pkg = dir.join("node_modules/pkg/.env");
        std::fs::write(&pkg, "synthetic").unwrap();
        assert!(!below(&dir).unwrap());
        std::fs::create_dir_all(dir.join("node_modules/@scope/pkg")).unwrap();
        std::fs::write(dir.join("node_modules/@scope/pkg/.env"), "synthetic").unwrap();
        assert!(!below(&dir).unwrap());
        std::fs::write(dir.join("node_modules/pkg/.env.production"), "synthetic").unwrap();
        assert!(below(&dir).unwrap());
        std::fs::remove_file(dir.join("node_modules/pkg/.env.production")).unwrap();
        std::fs::create_dir_all(dir.join("node_modules/pkg/config")).unwrap();
        std::fs::write(dir.join("node_modules/pkg/config/.env.production"), "synthetic").unwrap();
        assert!(below(&dir).unwrap());
        std::fs::remove_file(dir.join("node_modules/pkg/config/.env.production")).unwrap();
        std::fs::write(dir.join("node_modules/.env"), "synthetic").unwrap();
        assert!(below(&dir).unwrap());
        std::fs::remove_file(dir.join("node_modules/.env")).unwrap();
        std::fs::write(dir.join("node_modules/pkg/signing.pem"), "synthetic").unwrap();
        assert!(below(&dir).unwrap());
        std::fs::remove_file(dir.join("node_modules/pkg/signing.pem")).unwrap();
        std::fs::create_dir(dir.join(".build")).unwrap();
        std::fs::write(dir.join(".build/signing.pem"), "synthetic").unwrap();
        assert!(below(&dir).unwrap());
        std::fs::remove_file(dir.join(".build/signing.pem")).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("missing", dir.join(".build/.env")).unwrap();
            assert!(below(&dir).unwrap());
            assert!(below(&dir.join(".build/.env")).is_err());
            std::fs::remove_file(dir.join(".build/.env")).unwrap();
            use std::os::unix::ffi::OsStringExt;
            let name = std::ffi::OsString::from_vec(vec![0xff, b'.', b'p', b'1', b'2']);
            assert!(credential_name(&name.to_string_lossy()));
        }
        assert!(below(&dir.join("missing")).is_err());
        for fixture in [
            "package/foo/tests/data/test.p12",
            ".build/checkouts/x/Tests/fixtures/test.p12",
        ] {
            let path = dir.join(fixture);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "synthetic").unwrap();
            assert!(!below(&dir).unwrap());
            std::fs::remove_file(path).unwrap();
        }
    }
}
