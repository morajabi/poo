//! Saved, content-addressed plan selections. Nothing in this file is executed.
use crate::{fsutil, plan::PlanResult, util};
use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf};

const LIFETIME: i64 = 3600;
const VERSION: u32 = 2;
#[derive(Debug, Serialize, Deserialize)]
pub struct Preview {
    pub version: u32,
    pub machine: String,
    pub made_at: i64,
    pub items: Vec<Saved>,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct Saved {
    pub id: String,
    pub path: String,
    pub name: String,
    pub bytes: u64,
    pub file: Option<fsutil::FileId>,
    pub action_hash: String,
}
fn dir() -> PathBuf {
    crate::config::state_dir().join("previews")
}
pub fn save(plan: &PlanResult, scanned_at: i64) -> Option<String> {
    let preview = Preview {
        version: VERSION,
        machine: util::machine_id()?,
        made_at: util::now(),
        items: plan
            .items
            .iter()
            .map(|i| Saved {
                id: i.id.clone(),
                path: i.path.clone(),
                name: i.name.clone(),
                bytes: i.total_bytes,
                file: file_from_report(fsutil::file_id(&i.path), scanned_at),
                action_hash: scope_hash(i),
            })
            .collect(),
    };
    save_preview(&preview)
}
// Scan timestamps have second precision. A birth time in the same second is inconclusive.
fn file_from_report(file: Option<fsutil::FileId>, scanned_at: i64) -> Option<fsutil::FileId> {
    file.filter(|id| {
        id.created_ns
            .is_none_or(|ns| (ns / 1_000_000_000) as i64 <= scanned_at)
    })
}

/// Bind the deletion action and its exclusion and contents-only settings.
pub fn scope_hash(item: &crate::model::Item) -> String {
    let scope = (
        &item.action,
        item.meta.get("inner"),
        item.meta.get("contents"),
    );
    util::sha256_hex(&serde_json::to_vec(&scope).unwrap_or_default())
}

/// Explain when the saved preview cannot cover the entire plan.
pub fn warning(plan: &PlanResult, id: &Option<String>) -> Option<String> {
    if id.is_none() {
        Some("Could not save a preview; clean by id or try planning again.".into())
    } else if plan
        .items
        .iter()
        .any(|i| i.action.kind == crate::model::ActionKind::Command)
    {
        Some("Plan totals include command items that clean --preview skips because their targets cannot be pinned; clean them by id.".into())
    } else {
        None
    }
}
fn save_preview(preview: &Preview) -> Option<String> {
    let dir = dir();
    fs::create_dir_all(&dir).ok()?;
    if !fs::symlink_metadata(&dir).ok()?.file_type().is_dir() {
        return None;
    }
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let saved = name.strip_suffix(".json").is_some_and(valid_id);
            let temp = name
                .strip_prefix('.')
                .and_then(|s| s.strip_suffix(".tmp"))
                .and_then(|s| s.split_once('.'))
                .is_some_and(|(id, pid)| {
                    valid_id(id) && !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit())
                });
            let owned = saved || temp;
            if owned
                && entry.file_type().is_ok_and(|t| t.is_file())
                && entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age.as_secs() > LIFETIME as u64)
            {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    let bytes = serde_json::to_vec(preview).ok()?;
    let id = util::sha256_hex(&bytes)[..12].to_string();
    let dest = dir.join(format!("{id}.json"));
    if dest.exists() {
        if !fs::symlink_metadata(&dest).ok()?.file_type().is_file()
            || fs::read(&dest).ok()? != bytes
        {
            return None;
        }
    } else {
        let tmp = dir.join(format!(".{id}.{}.tmp", std::process::id()));
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .ok()?;
        if file.write_all(&bytes).is_err() {
            let _ = fs::remove_file(&tmp);
            return None;
        }
        drop(file);
        if fs::rename(&tmp, &dest).is_err() {
            let _ = fs::remove_file(tmp);
            return None;
        }
    }
    Some(id)
}
fn valid_id(id: &str) -> bool {
    id.len() == 12
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
pub fn load(id: &str) -> anyhow::Result<Preview> {
    let missing = || {
        anyhow::anyhow!("no preview `{id}` on this machine; it expired or was made elsewhere; run `poo plan` again")
    };
    if !valid_id(id) || !fs::symlink_metadata(dir()).is_ok_and(|m| m.file_type().is_dir()) {
        return Err(missing());
    }
    let bytes = fs::read(dir().join(format!("{id}.json"))).map_err(|_| missing())?;
    if &util::sha256_hex(&bytes)[..12] != id {
        anyhow::bail!("preview `{id}` was changed after it was saved; run `poo plan` again");
    }
    let invalid = || anyhow::anyhow!("preview `{id}` has invalid data; run `poo plan` again");
    let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    let version = value
        .get("version")
        .and_then(|v| v.as_u64())
        .ok_or_else(invalid)?;
    if version != VERSION as u64 {
        anyhow::bail!("preview `{id}` uses an unsupported version; run `poo plan` again");
    }
    let preview: Preview = serde_json::from_value(value).map_err(|_| invalid())?;
    if util::now() - preview.made_at > LIFETIME || preview.made_at > util::now() {
        return Err(missing());
    }
    if Some(preview.machine.as_str()) != util::machine_id().as_deref() {
        anyhow::bail!(
            "preview `{id}` was made on another machine or before a restart; run `poo plan` again"
        );
    }
    Ok(preview)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_identity_rejects_birth_after_report_second() {
        let file = fsutil::FileId {
            dev: 1,
            ino: 2,
            created_ns: Some(11_000_000_000),
        };
        assert!(file_from_report(Some(file.clone()), 10).is_none());
        assert!(file_from_report(Some(file), 11).is_some());
        let item: crate::model::Item = serde_json::from_value(serde_json::json!({
            "id": "runtime", "path": "simruntime://abc", "name": "runtime", "rule": "fixture", "bucket": "caches", "group": "g",
            "bytes": 1, "total_bytes": 1, "files": 1, "tier": "cold", "cost": "redownload", "reasons": [],
            "action": {"kind": "command", "command": ["xcrun", "simctl", "runtime", "delete", "abc"]}
        })).unwrap();
        let plan = PlanResult {
            plan: "fixture".into(), preview: None, preview_warning: None, name: "fixture".into(),
            description: String::new(), bytes: 1, count: 1, target_bytes: None, items: vec![item],
        };
        let warning = warning(&plan, &Some("fixture".into())).unwrap();
        assert!(warning.contains("totals include") && warning.contains("command items"), "{warning}");
    }
}
