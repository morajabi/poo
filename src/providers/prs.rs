//! Merged pull requests per branch, asked through the GitHub CLI and cached on disk so a
//! scan asks at most once per branch per `RECHECK` seconds. Only merged origin answers skip rechecks.

use super::git;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// How long a parent lookup or negative origin answer is reused.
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent: Option<(String, String)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pulls: Vec<(u64, String)>,
}

impl Entry {
    fn pr(answer: Option<Option<(u64, String)>>) -> Self {
        Entry { failed: answer.is_none(), merged: answer.flatten(), ..Entry::default() }
    }
}

struct Fork {
    owner: String,
    parent: String,
    targets: Vec<String>,
}

pub struct PrCache {
    forks: Mutex<HashMap<PathBuf, Arc<OnceLock<Option<Fork>>>>>,
    path: PathBuf,
    entries: Mutex<HashMap<String, Entry>>,
    dirty: Mutex<bool>,
    gh: OnceLock<bool>,
}

fn key(repo: &Path, branch: &str) -> String {
    format!("{}\t{}", repo.to_string_lossy(), branch)
}

impl PrCache {
    pub fn load(enabled: bool) -> Self {
        let path = crate::config::state_dir().join("prs.json");
        let entries = std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        let gh = OnceLock::new();
        if !enabled || std::env::var_os("POO_NO_GH").is_some() {
            let _ = gh.set(false);
        }
        PrCache { forks: Mutex::default(), path, entries: Mutex::new(entries), dirty: Mutex::new(false), gh }
    }

    /// The merged PR for `branch`, from the cache or from gh when the cached answer is old.
    pub fn merged(&self, repo: &Path, branch: &str) -> Option<(u64, String)> {
        self.cached(key(repo, branch), || Entry::pr(git::merged_pr(repo, branch))).merged
    }

    fn fork(&self, repo: &Path, origin: Option<&str>) -> Option<Fork> {
        let slug = git::github_slug(repo)?;
        let entry = self.cached(format!("parent\t{}", slug), || {
            let answer = git::github_parent(&slug);
            Entry { failed: answer.is_none(), parent: answer.flatten(), ..Entry::default() }
        });
        let (parent, default) = entry.parent?;
        // Only the first origin target has already had its content checked.
        let mut targets = git::parent_targets(repo, &parent, &default);
        if !targets.is_empty() {
            let resolve = |r: &str| git::git(repo, &["rev-parse", "--verify", r], 5);
            let mut seen = origin.and_then(resolve).into_iter().collect::<HashSet<_>>();
            targets.retain(|r| resolve(r).is_some_and(|oid| seen.insert(oid)));
        }
        Some(Fork { owner: slug.split_once('/')?.0.into(), parent, targets })
    }

    /// Check each parent ref independently: landed_on tests content against its first ref.
    pub fn parent_landed(&self, repo: &Path, head: &str, branch: Option<&str>, origin: Option<&str>) -> Option<(git::Landed, String)> {
        let cell = self.forks.lock().unwrap().entry(repo.to_owned()).or_default().clone();
        let fork = cell.get_or_init(|| self.fork(repo, origin)).as_ref()?;
        for target in &fork.targets {
            if let Some(landed) = git::landed_on(repo, head, std::slice::from_ref(target), None) {
                return Some((landed, target.trim_start_matches("refs/remotes/").into()));
            }
        }
        let branch = branch?;
        let k = format!("prs\t{}\t{}\t{}", fork.parent, fork.owner, branch);
        let entry = self.cached(k, || {
            let pulls = git::parent_prs(&fork.parent, &fork.owner, branch);
            Entry { failed: pulls.is_none(), pulls: pulls.unwrap_or_default(), ..Entry::default() }
        });
        // A reused branch can have several merged PRs. Prefer one containing all local work.
        let mut result = None;
        for pr in entry.pulls {
            let landed = git::Landed::pr(repo, head, pr);
            if landed.complete() {
                return Some((landed, fork.parent.clone()));
            }
            result.get_or_insert(landed);
        }
        Some((result?, fork.parent.clone()))
    }

    fn cached(&self, k: String, lookup: impl FnOnce() -> Entry) -> Entry {
        let now = crate::util::now();
        let previous = self.entries.lock().unwrap().get(&k).cloned();
        let fresh = previous.as_ref().is_some_and(|e| {
            let ttl = if e.failed { FAILED_RETRY } else { RECHECK };
            e.merged.is_some() || now - e.checked_at < ttl
        });
        if fresh || !*self.gh.get_or_init(|| crate::util::run_capture(&["gh", "--version"], 5).is_some()) {
            return previous.unwrap_or_default();
        }
        let mut entry = Entry { checked_at: now, ..lookup() };
        if entry.failed {
            let previous = previous.unwrap_or_default();
            (entry.parent, entry.pulls) = (previous.parent, previous.pulls);
        }
        self.entries.lock().unwrap().insert(k, entry.clone());
        *self.dirty.lock().unwrap() = true;
        entry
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
