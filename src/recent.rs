//! Clean-time recheck of recent use: an item used since the scan measured it is not as
//! unused as its tier says. Like `app-running` and `credentials::admit`, it refuses below the
//! mode that would allow it.
//!
//! Use is what the scan calls use: the newest modification time of a file inside the item
//! (`fsutil::Sized::newest`; a folder's own mtime is not use). The walk stops at the first
//! file used within `scan.hot_minutes`, and gives up after a time limit: a walk cut short,
//! or a folder it could not read, never counts as "unused".

use crate::clean::CleanOptions;
use crate::fsutil::Entry;
use crate::model::*;
use crate::util::now;
use rayon::prelude::*;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(windows)]
use crate::windows::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long the walk may take per item before it gives up (and the item is refused below
/// `--include-in-use`). A 400k-file node_modules takes well under a second.
pub const WALK_LIMIT: Duration = Duration::from_secs(20);

/// What the walk found below a folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    /// No file modified after the given time.
    Nothing,
    /// The newest modification time found after it. With a stop time, the walk ends at the
    /// first file modified at or after it, so this is a lower bound past that.
    Newer(i64),
    /// Could not tell: a folder could not be read, or the time limit ran out.
    Unknown(String),
}

/// The newest file modification below `path` (the item itself if it is a file) after `after`,
/// without following symlinks or crossing devices, as the scan sizes it. Folders in `skip`
/// are left out (items listed on their own inside it, which its clean keeps).
pub fn newer_than(path: &Path, after: i64, stop_at: i64, skip: &[PathBuf], limit: Duration) -> Found {
    let md = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Found::Nothing,
        Err(e) => return Found::Unknown(format!("could not read it ({})", e)),
    };
    if !md.is_dir() || md.file_type().is_symlink() {
        return if md.mtime() > after { Found::Newer(md.mtime()) } else { Found::Nothing };
    }
    let w = Walk {
        after,
        stop_at,
        skip,
        dev: md.dev(),
        deadline: Instant::now() + limit,
        newest: AtomicI64::new(i64::MIN),
        stop: AtomicBool::new(false),
        files: AtomicU64::new(0),
        failed: Mutex::new(None),
    };
    w.dir(path);
    if let Some(why) = w.failed.into_inner().unwrap_or_else(|e| e.into_inner()) {
        // A hot file found before the walk gave up still answers.
        let n = w.newest.load(Ordering::Relaxed);
        return if n != i64::MIN && n >= stop_at { Found::Newer(n) } else { Found::Unknown(why) };
    }
    match w.newest.load(Ordering::Relaxed) {
        i64::MIN => Found::Nothing,
        n => Found::Newer(n),
    }
}

struct Walk<'a> {
    after: i64,
    stop_at: i64,
    skip: &'a [PathBuf],
    dev: u64,
    deadline: Instant,
    newest: AtomicI64,
    stop: AtomicBool,
    files: AtomicU64,
    failed: Mutex<Option<String>>,
}

impl Walk<'_> {
    fn fail(&self, why: String) {
        self.stop.store(true, Ordering::Relaxed);
        let mut f = self.failed.lock().unwrap_or_else(|e| e.into_inner());
        f.get_or_insert(why);
    }

    fn dir(&self, dir: &Path) {
        if self.stop.load(Ordering::Relaxed) {
            return;
        }
        if Instant::now() >= self.deadline {
            let n = self.files.load(Ordering::Relaxed);
            return self.fail(format!("could not check all of it for recent use in {}s ({} files looked at)", WALK_LIMIT.as_secs(), n));
        }
        let entries = match read(dir) {
            Ok(v) => v,
            Err(why) => return self.fail(why),
        };
        let mut subdirs = vec![];
        let mut newest = i64::MIN;
        let mut files = 0u64;
        for e in entries {
            if e.is_dir && !e.is_symlink {
                if e.dev == self.dev && !self.skip.iter().any(|s| *s == e.path) {
                    subdirs.push(e.path);
                }
                continue;
            }
            files += 1;
            // Finder writes these when someone only looks.
            if e.mtime > self.after && e.name != ".DS_Store" {
                newest = newest.max(e.mtime);
            }
        }
        self.files.fetch_add(files, Ordering::Relaxed);
        if newest > i64::MIN {
            self.newest.fetch_max(newest, Ordering::Relaxed);
            if newest >= self.stop_at {
                self.stop.store(true, Ordering::Relaxed);
                return;
            }
        }
        subdirs.par_iter().for_each(|d| self.dir(d));
    }
}

/// A folder's entries, or why they could not be read. Unlike `fsutil::read_entries`, an
/// unreadable folder is an error here, not an empty one.
fn read(dir: &Path) -> Result<Vec<Entry>, String> {
    if !crate::fsutil::readable_without_blocking(dir) {
        return Err(format!("{} is guarded by macOS and was not read", crate::util::tilde(dir)));
    }
    let want = crate::bulk::Want { private: false, flags: false };
    if let Some(v) = crate::bulk::read_entries_bulk_with(dir, want) {
        return Ok(v.into_iter().map(|(e, _)| e).collect());
    }
    match std::fs::read_dir(dir) {
        // Removed meanwhile: nothing in it to use.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(format!("could not read {} ({})", crate::util::tilde(dir), e)),
        Ok(_) => Ok(crate::fsutil::read_entries_std(dir)),
    }
}

/// Refuses an item something used since the scan measured it, below the mode that would
/// allow it, or returns the warnings accepted to clean it.
///
/// - Used within `scan.hot_minutes`: in use right now, as the scan's `recent` risk says
///   (needs `--include-in-use`).
/// - Used since the scan, longer ago: no longer as unused as its tier; at least warm, so a run
///   whose limit is below warm (an agent's autonomy tier, a schedule) leaves it.
/// - Could not tell: refused below `--include-in-use`, never taken as unused.
///
/// Junk does not depend on use (nothing to rebuild), except where its rule lists only what
/// sat untouched for a while (`min_age_days`, temp files) or it keeps items inside it
/// (`inner`, chosen at scan time): those are refused after any change since the scan, below
/// `--include-in-use`. Not walked: check first and kept (only cleaned when picked), hot items
/// (their `recent` risk already asks for `--include-in-use`), and things not on disk.
pub fn admit(item: &Item, rule: Option<&crate::catalog::Rule>, opts: &CleanOptions) -> Result<Vec<String>, String> {
    if item.path.contains("://") || matches!(item.tier, Tier::Hot | Tier::Review | Tier::Protected) {
        return Ok(vec![]);
    }
    let inner: Vec<PathBuf> = item
        .meta
        .get("inner")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str().map(PathBuf::from)).collect())
        .unwrap_or_default();
    let junk = item.tier == Tier::Junk;
    if junk && inner.is_empty() && rule.map_or(true, |r| r.min_age_days == 0) {
        return Ok(vec![]);
    }
    let baseline = item.last_used.unwrap_or(i64::MIN);
    let t = now();
    let hot_at = t - opts.hot_minutes as i64 * 60;
    // Junk that changed at all no longer matches what the scan chose, so stop at any change.
    let stop_at = if junk { i64::MIN } else { hot_at };
    // What it keeps inside stays; a change there is not this item's. Junk that keeps things
    // is walked whole: what it keeps may have changed too.
    let skip = if junk { vec![] } else { inner };
    let mut found = newer_than(Path::new(&item.path), baseline, stop_at, &skip, WALK_LIMIT);
    // Listed for being untouched: put here since the scan counts too, whatever its files say.
    if rule.is_some_and(|r| r.min_age_days > 0) {
        if let Some(t) = crate::fsutil::changed_at(Path::new(&item.path)).filter(|t| *t > baseline) {
            found = match found {
                Found::Nothing => Found::Newer(t),
                Found::Newer(n) => Found::Newer(n.max(t)),
                unknown => unknown,
            };
        }
    }
    let mode = opts.mode;
    match found {
        Found::Nothing => Ok(vec![]),
        Found::Newer(n) if n >= hot_at || junk => {
            let e = format!("{} {} (since the scan)", if junk { "changed" } else { "used" }, crate::util::age(n));
            if mode < RiskLevel::Force {
                return Err(format!("{} (needs --include-in-use)", e));
            }
            Ok(vec![format!("recent: {}", e)])
        }
        Found::Newer(n) => {
            // The scan would call it warm at least now.
            let limit = opts.max_tier.filter(|l| l.rank() < Tier::Warm.rank() && item.tier.rank() < Tier::Warm.rank());
            if let Some(l) = limit {
                return Err(format!(
                    "used {} (since the scan), so it is no longer {}; above this run's limit ({})",
                    crate::util::age(n),
                    item.tier.label(),
                    l.label()
                ));
            }
            Ok(vec![])
        }
        Found::Unknown(why) => {
            if mode < RiskLevel::Force {
                return Err(format!("{}, so poo cannot tell it is unused (needs --include-in-use)", why));
            }
            Ok(vec![format!("recent: {}", why)])
        }
    }
}
