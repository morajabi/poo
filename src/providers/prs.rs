//! Shared by scans and agent hooks. Git first, then (when enabled) a fork's
//! parent and merged pull requests. Never use a branch name alone as proof.

use super::git;
use crate::util::{now, replace_file, try_lock, which};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

const RECHECK: i64 = 20 * 60;
const FAILED_RETRY: i64 = 2 * 3600;
const FORGET: i64 = 60 * 86400;

#[derive(Debug, Clone, Serialize, Deserialize)]
enum Answer {
    Repo(git::GitHubRepo),
    Pulls(Vec<(u64, String)>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    checked_at: i64,
    answer: Option<Answer>,
}

struct Remote {
    slug: String,
    info: git::GitHubRepo,
    targets: Vec<String>,
}

type Entries = HashMap<String, Entry>;

pub struct PrCache {
    enabled: bool,
    path: PathBuf,
    entries: Mutex<Entries>,
    changes: Mutex<Entries>,
    remotes: Mutex<HashMap<PathBuf, Arc<OnceLock<Option<Remote>>>>>,
}

fn read_entries(path: &Path) -> Entries {
    std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

impl PrCache {
    pub fn load(enabled: bool) -> Self {
        let path = crate::config::state_dir().join("prs.json");
        let enabled = enabled && std::env::var_os("POO_NO_GH").is_none() && which("gh").is_some();
        let entries = if enabled { read_entries(&path) } else { Entries::new() };
        Self { enabled, path, entries: Mutex::new(entries), changes: Mutex::default(), remotes: Mutex::default() }
    }

    fn cached(&self, key: String, lookup: impl FnOnce() -> Option<Answer>) -> Option<Answer> {
        let checked_at = now();
        if let Some(e) = self.entries.lock().unwrap().get(&key) {
            // Even a merged result can be superseded when someone reuses a branch.
            let ttl = if e.answer.is_some() { RECHECK } else { FAILED_RETRY };
            if (0..ttl).contains(&checked_at.saturating_sub(e.checked_at)) {
                return e.answer.clone();
            }
        }
        let entry = Entry { checked_at, answer: lookup() };
        self.entries.lock().unwrap().insert(key.clone(), entry.clone());
        self.changes.lock().unwrap().insert(key, entry.clone());
        entry.answer
    }

    fn remote(&self, repo: &Path) -> Option<Remote> {
        let slug = git::github_slug(repo)?;
        let Answer::Repo(info) = self.cached(format!("repo\t{slug}"), || git::github_repo_info(&slug).map(Answer::Repo))? else { return None };
        let targets = info.parent.as_ref().map(|(name, base)| git::parent_targets(repo, name, base)).unwrap_or_default();
        Some(Remote { slug, info, targets })
    }

    /// Name the destination when it differs from the locally known default.
    pub fn landed(&self, repo: &Path, head: &str, default: Option<&str>, targets: &[String], branch: Option<&str>)
        -> (Option<git::Landed>, Option<String>)
    {
        // Resolve the scan's symbolic branch once. No falling back to a tag
        // if the branch went away, or comparing two different heads across gh.
        let oid;
        let head = if head.starts_with("refs/heads/") {
            let Some(found) = git::exact_ref(repo, head) else { return (None, None) };
            oid = found;
            oid.as_str()
        } else {
            head
        };
        let local = git::landed_on(repo, head, targets, branch);
        if local.as_ref().is_some_and(git::Landed::complete) || !self.enabled {
            return (local, None);
        }
        // Many worktrees share a repository. Never hold the map lock over a network call.
        let cell = self.remotes.lock().unwrap().entry(repo.to_owned()).or_default().clone();
        let Some(remote) = cell.get_or_init(|| self.remote(repo)) else { return (local, None) };
        for target in &remote.targets {
            if let Some(found) = git::landed_on(repo, head, std::slice::from_ref(target), None) {
                return (Some(found), Some(target.trim_start_matches("refs/remotes/").into()));
            }
        }
        let Some(branch) = branch else { return (local, None) };
        let origin = remote.slug.as_str();
        let known = default.map(|d| d.strip_prefix("origin/").unwrap_or(d));
        let parent = remote.info.parent.as_ref().map(|(s, b)| (s.as_str(), b.as_str()));
        let mut partial = None;
        for (target, base) in parent.into_iter().chain([(origin, remote.info.default.as_str())]) {
            let key = format!("pulls\t{origin}\t{target}\t{base}\t{branch}");
            let answer = self.cached(key, || git::merged_pulls(origin, target, base, branch).map(Answer::Pulls));
            let Some(Answer::Pulls(pulls)) = answer else { continue };
            for (number, sha) in pulls {
                if !git::valid_oid(&sha) {
                    continue;
                }
                let result = git::Landed::pr(repo, head, (number, sha));
                let dest = (target != origin || Some(base) != known).then(|| target.to_string());
                if result.complete() {
                    return (Some(result), dest);
                }
                partial.get_or_insert((Some(result), dest));
            }
        }
        partial.unwrap_or((local, None))
    }

    pub fn save(&self) {
        let mut changes = self.changes.lock().unwrap();
        if changes.is_empty() || std::fs::create_dir_all(self.path.parent().unwrap()).is_err() {
            return;
        }
        // A detached hook and a scan may have loaded different snapshots. Merge changes
        // under a short lock. Cache contention must never hold up a clean.
        let Ok(lock) = std::fs::OpenOptions::new().append(true).create(true).open(self.path.with_extension("lock")) else { return };
        if !try_lock(&lock) {
            return;
        }
        let mut entries = read_entries(&self.path);
        for (key, entry) in changes.drain() {
            if entries.get(&key).is_none_or(|old| old.checked_at <= entry.checked_at) {
                entries.insert(key, entry);
            }
        }
        let cutoff = now() - FORGET;
        entries.retain(|_, e| e.checked_at >= cutoff);
        if let Ok(data) = serde_json::to_vec(&entries) {
            let _ = replace_file(&self.path, data);
        }
    }
}
