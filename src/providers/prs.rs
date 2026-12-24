//! Merged pull requests per branch, asked through the GitHub CLI and cached on disk so a
//! scan asks at most once per branch per `RECHECK` seconds. A merged answer never expires.

use super::git;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// How long a "no merged PR yet" answer is reused.
const RECHECK: i64 = 20 * 60;
/// After gh fails (offline, signed out), how long before asking again.
const FAILED_RETRY: i64 = 2 * 3600;
/// Entries older than this are dropped when the cache is saved.
const FORGET: i64 = 60 * 86400;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Entry {
    checked_at: i64,
    /// (number, merged head sha)
    merged: Option<(u64, String)>,
    #[serde(default)]
    failed: bool,
}

pub struct PrCache {
    path: PathBuf,
    entries: Mutex<HashMap<String, Entry>>,
    dirty: Mutex<bool>,
    gh: OnceLock<bool>,
}

fn key(repo: &Path, branch: &str, base: Option<&str>) -> String {
    format!("{}\t{}\t{}", repo.to_string_lossy(), branch, base.unwrap_or_default())
}

impl PrCache {
    pub fn load(enabled: bool) -> Self {
        let path = crate::config::state_dir().join("prs.json");
        let entries = std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        let gh = OnceLock::new();
        if !enabled || std::env::var_os("POO_NO_GH").is_some() {
            let _ = gh.set(false);
        }
        PrCache { path, entries: Mutex::new(entries), dirty: Mutex::new(false), gh }
    }

    /// A squash merge can show up only in the PR after main moves on.
    pub fn landed(&self, repo: &Path, head: &str, targets: &[String], default: Option<&str>, branch: Option<&str>) -> Option<git::Landed> {
        let landed = git::landed_on(repo, head, targets, branch);
        if !landed.as_ref().is_some_and(|l| l.complete()) {
            let base = default.map(|d| d.strip_prefix("origin/").unwrap_or(d));
            if let Some((number, merged_head)) = branch.and_then(|b| self.merged(repo, b, base)) {
                let extra = git::commits_after(repo, &merged_head, head);
                return Some(git::Landed::Pr { number, extra });
            }
        }
        landed
    }

    /// The merged PR for `branch`, from the cache or from gh when the cached answer is old.
    fn merged(&self, repo: &Path, branch: &str, base: Option<&str>) -> Option<(u64, String)> {
        let k = key(repo, branch, base);
        let now = crate::util::now();
        if let Some(e) = self.entries.lock().unwrap().get(&k) {
            let ttl = if e.failed { FAILED_RETRY } else { RECHECK };
            if e.merged.is_some() || now - e.checked_at < ttl {
                return e.merged.clone();
            }
        }
        if !*self.gh.get_or_init(|| crate::util::run_capture(&["gh", "--version"], 5).is_some()) {
            return None;
        }
        let answer = git::merged_pr(repo, branch, base);
        let entry = Entry { checked_at: now, merged: answer.clone().flatten(), failed: answer.is_none() };
        let merged = entry.merged.clone();
        self.entries.lock().unwrap().insert(k, entry);
        *self.dirty.lock().unwrap() = true;
        merged
    }

    pub fn save(&self) {
        if !*self.dirty.lock().unwrap() {
            return;
        }
        let now = crate::util::now();
        let mut entries = self.entries.lock().unwrap().clone();
        entries.retain(|_, e| now - e.checked_at < FORGET);
        if let Ok(text) = serde_json::to_string(&entries) {
            let tmp = self.path.with_extension(format!("json.{}.tmp", std::process::id()));
            if std::fs::create_dir_all(self.path.parent().unwrap_or(Path::new("."))).is_ok() && std::fs::write(&tmp, text).is_ok() {
                let _ = std::fs::rename(&tmp, &self.path);
            }
        }
    }
}
