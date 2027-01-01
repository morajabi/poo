//! Scan-only evidence for broad cache and temp folders. A full walk never
//! reuses this, and cleanup always calls clean::check_container directly.
//! Git state can live outside the watched tree; never cache it here.

use crate::catalog::{Catalog, Rule};
use crate::fsutil::{Sized, MEMO_MIN_BYTES};
use crate::model::RuleKind;
use crate::providers::Raw;
use rayon::prelude::*;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct Checks(HashMap<PathBuf, Inspection>);

#[derive(serde::Serialize, serde::Deserialize)]
struct Inspection {
    root: Clear,
    branches: HashMap<PathBuf, Branch>,
    #[serde(skip)]
    dirty: bool,
}

type Identity = (u64, u64, i64, i64, i64, i64);

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Branch {
    identity: Identity,
    size: (u64, u64, i64),
    folders: usize,
    parent: Option<Parent>,
    #[serde(skip)]
    verify_parent: bool,
}

/// A grandchild can also be covered by an unchanged immediate parent.
/// A normal event at the cache root may only be a temporary lock file.
#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Parent {
    identity: Identity,
    size: (u64, u64, i64),
}

/// A completed, successful inspection of precisely this folder with precisely
/// these exclusions. Size alone cannot detect an empty cache marker or rename.
#[derive(PartialEq, serde::Serialize, serde::Deserialize)]
struct Clear {
    rule: String,
    inner: Option<serde_json::Value>,
    full_access: bool,
    identity: Identity,
    size: (u64, u64, i64),
}

impl Checks {
    /// Called only after a successful journal replay. Use the original events
    /// before assigning them to the *nearest* indexed item or filtering state.
    pub(super) fn invalidate(&mut self, changes: &crate::fsevents::Changes) {
        if changes.lost {
            self.0.clear();
            return;
        }
        if self.0.is_empty() {
            return;
        }
        // A normal directory event is local to that directory. A new
        // sibling in TMPDIR needn't force a walk of every temp folder.
        // Check the folder's own identity again in inspect(). A higher
        // ancestor could have been moved away, edited and moved back under
        // the same name without changing the folder's own timestamps.
        let events: Vec<_> = changes.paths.iter().map(|p| event_path(p)).collect();
        let subtrees: Vec<_> = changes.rescan_dirs.iter().map(|p| event_path(p)).collect();
        let touched = |p: &Path| {
            let key = event_path(p);
            events.iter().any(|e| e.starts_with(&key) || (key.starts_with(e) && key.parent() != Some(e)))
                || subtrees.iter().any(|e| e.starts_with(&key) || key.starts_with(e))
        };
        self.0.retain(|p, inspected| {
            inspected.dirty = touched(p);
            if inspected.dirty {
                inspected.branches.retain(|path, branch| {
                    if !touched(path) {
                        return true;
                    }
                    // This is only possible for a normal event one level
                    // above the parent. Subtree flags, a change inside it,
                    // or a higher ancestor event invalidate both stamps.
                    branch.verify_parent = branch.parent.is_some() && path.parent().is_some_and(|parent| !touched(parent));
                    branch.verify_parent
                });
            }
            !inspected.dirty || !inspected.branches.is_empty()
        });
    }

    pub(super) fn inspect(&mut self, rows: &[Raw], cat: &Catalog, dirs: &[(PathBuf, Sized)]) -> HashMap<PathBuf, String> {
        let previous = std::mem::take(&mut self.0);
        let watched = super::watch_roots(&[]);
        let data_dev = crate::fsutil::dev_of(Path::new("/System/Volumes/Data"));
        let access = crate::util::has_full_disk_access();
        let results: Vec<_> = rows.par_iter().filter_map(|row| {
            let rule = cat.rule(&row.rule)?;
            let Some(root) = stamp(row, rule, &watched, data_dev, access) else {
                return crate::clean::check_container(rule, &row.path, row.meta.get("inner"))
                    .err().map(|e| (&row.path, Err(e)));
            };
            let old = previous.get(&row.path).filter(|old| {
                let s = &old.root;
                s.rule == root.rule && s.inner == root.inner && s.full_access == root.full_access
                    && (s.identity.0, s.identity.1) == (root.identity.0, root.identity.1)
                    && crate::clean::mounts_inside(&row.path).is_ok_and(|v| v.is_empty())
            });
            let reuse = old.is_some_and(|o| !o.dirty && o.root == root);
            let mut hits = 0;
            let branches = if let Some(o) = old.filter(|_| reuse) {
                o.branches.clone()
            } else {
                // A different stamp without an event explaining the change
                // is cause to inspect everything, including the branches.
                let old = old.filter(|o| o.dirty);
                let mut selected = large_branches(&row.path, &root, dirs);
                let mut counts = crate::hints::Branches::new();
                for (p, b) in &selected {
                    let count = old.and_then(|o| o.branches.get(p))
                        .filter(|s| s.identity == b.identity && s.size == b.size
                            && (!s.verify_parent || s.parent == b.parent))
                        .map_or(0, |s| s.folders);
                    counts.insert(p.clone(), count);
                    hits += usize::from(count > 0);
                }
                if let Err(e) = crate::clean::inspect_container(rule, &row.path, root.inner.as_ref(), &mut counts) {
                    return Some((&row.path, Err(e)));
                }
                selected.retain(|p, b| {
                    b.folders = counts.get(p).copied().unwrap_or(0);
                    b.folders > 0
                });
                selected
            };
            // A rename during inspection cannot vouch for a replacement.
            if stamp(row, rule, &watched, data_dev, access).as_ref() != Some(&root)
                || branches.iter().any(|(p, b)| identity(p) != Some(b.identity)
                    || b.parent.as_ref().is_some_and(|parent| p.parent().and_then(identity) != Some(parent.identity))) {
                return Some((&row.path, Err("the folder changed during inspection. Scan again".into())));
            }
            Some((&row.path, Ok((Inspection { root, branches, dirty: false }, reuse, hits))))
        }).collect();

        let mut protected = HashMap::new();
        let mut reused = 0;
        let mut partial = 0;
        for (path, result) in results {
            match result {
                Ok((s, hit, hits)) => {
                    partial += hits;
                    reused += usize::from(hit);
                    self.0.insert(path.clone(), s);
                }
                Err(reason) => { protected.insert(path.clone(), reason); }
            }
        }
        if std::env::var_os("POO_TRACE").is_some() {
            eprintln!("container checks: reused {reused} of {} clear folders, branch hits {partial}", self.0.len());
        }
        protected
    }
}

/// Use the size index to pick disjoint branches near the top of a cache.
/// A lock file in one package shouldn't force an inspection of every other
/// package. Prefer grandchildren where the first level is just a wrapper.
/// Omitted branches are walked normally. Bound the evidence per container.
fn large_branches(dir: &Path, root: &Clear, dirs: &[(PathBuf, Sized)]) -> HashMap<PathBuf, Branch> {
    if root.size.0 < MEMO_MIN_BYTES {
        return HashMap::new();
    }
    let mut candidates: Vec<_> = dirs.iter().filter(|(p, _)| {
        p.parent() == Some(dir) || p.parent().and_then(Path::parent) == Some(dir)
    }).collect();
    let wrappers: HashMap<_, _> = candidates.iter()
        .filter(|(p, _)| p.parent() == Some(dir))
        .map(|(p, size)| (p.as_path(), size)).collect();
    let parents: std::collections::HashSet<_> = candidates.iter().filter_map(|(p, _)| p.parent()).collect();
    candidates.retain(|(p, _)| !parents.contains(p.as_path()));
    candidates.sort_unstable_by_key(|(p, size)| (std::cmp::Reverse(size.files), p));
    candidates.into_iter().take(32).filter_map(|(p, size)| {
        let own = identity(p)?;
        if own.0 != root.identity.0 || !super::path_forms(&std::fs::canonicalize(p).ok()?).contains(p) {
            return None;
        }
        let parent = p.parent().and_then(|path| {
            let m = wrappers.get(path)?;
            let id = identity(path)?;
            (id.0 == root.identity.0).then_some(Parent { identity: id, size: (m.bytes, m.files, m.newest) })
        });
        let size = (size.bytes, size.files, size.newest);
        Some((p.clone(), Branch { identity: own, size, folders: 0, parent, verify_parent: false }))
    }).collect()
}

#[cfg(target_os = "macos")]
fn identity(path: &Path) -> Option<Identity> {
    use std::os::unix::fs::MetadataExt;
    let md = std::fs::symlink_metadata(path).ok()?;
    (md.is_dir() && path.to_str()?.is_ascii())
        .then(|| (md.dev(), md.ino(), md.ctime(), md.ctime_nsec(), md.mtime(), md.mtime_nsec()))
}

#[cfg(not(target_os = "macos"))]
fn identity(_: &Path) -> Option<Identity> { None }

/// Never reuse an earlier scan's Git answer, even for an unchanged folder.
pub(super) fn git_checks(rows: &[Raw], cat: &Catalog) -> HashMap<PathBuf, String> {
    let artifacts: Vec<_> = rows.iter().filter_map(|row| {
        let rule = cat.rule(&row.rule)?;
        let orphan = row.meta.get("orphan_root").and_then(|v| v.as_str()).map(Path::new);
        (rule.kind == RuleKind::Artifact).then_some((rule, row.path.as_path(), orphan))
    }).collect();
    let tracked = crate::hints::tracked_for_scan(artifacts.iter().map(|&(_, path, orphan)| (path, orphan)));
    artifacts.into_par_iter().filter_map(|(rule, path, orphan)| {
        crate::clean::artifact_index_check(rule, path, orphan, || tracked.contains(path))
            .err().map(|reason| (path.to_path_buf(), reason))
    }).collect()
}

// These are aliases for the same locations on macOS. False positives
// (including case-only differences on a case-sensitive disk) just rescan.
fn event_path(p: &Path) -> PathBuf {
    let p = PathBuf::from(p.to_string_lossy().to_lowercase());
    let path = p.strip_prefix("/system/volumes/data").map(|r| Path::new("/").join(r)).unwrap_or(p);
    for (real, alias) in [("/private/var", "/var"), ("/private/tmp", "/tmp")] {
        if let Ok(rest) = path.strip_prefix(real) {
            return Path::new(alias).join(rest);
        }
    }
    path
}

#[cfg(target_os = "macos")]
fn stamp(row: &Raw, rule: &Rule, watched: &[PathBuf], data_dev: Option<u64>, full_access: bool) -> Option<Clear> {
    if row.origin != "global" || rule.ignored || !rule.each || super::depth_of(rule) == 0 {
        return None;
    }
    let path = &row.path;
    let size = &row.sized.as_ref()?.0;
    let identity = identity(path)?;
    if data_dev != Some(identity.0) {
        return None;
    }
    // Only the watched home and temporary directories on the boot data volume.
    // Reject arbitrary symlink aliases, for which events name another path.
    let real = std::fs::canonicalize(path).ok()?;
    if !watched.iter().any(|p| real.starts_with(p)) || !super::path_forms(&real).contains(path) {
        return None;
    }
    Some(Clear {
        rule: rule.id.clone(),
        inner: row.meta.get("inner").cloned(),
        full_access,
        identity,
        size: (size.bytes, size.files, size.newest),
    })
}

#[cfg(not(target_os = "macos"))]
fn stamp(_: &Raw, _: &Rule, _: &[PathBuf], _: Option<u64>, _: bool) -> Option<Clear> {
    None
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use crate::fsevents::Changes;

    #[test]
    fn only_a_local_root_event_can_use_the_parent_stamp() {
        let root = Path::new("/Users/dev/.cache/tool");
        let branch = root.join("packages/pkg");
        let identity = (1, 2, 3, 4, 5, 6);
        let size = (7, 8, 9);
        let replay = |event: &Path, subtree: bool| {
            let record = Branch {
                identity, size, folders: 12, verify_parent: false,
                parent: Some(Parent { identity, size }),
            };
            let mut checks = Checks(HashMap::from([(root.to_path_buf(), Inspection {
                root: Clear { rule: "cache".into(), inner: None, full_access: false, identity, size },
                branches: HashMap::from([(branch.clone(), record)]), dirty: false,
            })]));
            checks.invalidate(&Changes {
                paths: vec![event.to_path_buf()],
                rescan_dirs: if subtree { vec![event.to_path_buf()] } else { vec![] },
                lost: false,
            });
            checks.0.get(root).and_then(|i| i.branches.get(&branch)).map(|b| b.verify_parent)
        };
        assert_eq!(replay(root, false), Some(true));
        assert_eq!(replay(root, true), None);
        assert_eq!(replay(&branch.join("nested"), false), None);
        assert_eq!(replay(branch.parent().unwrap(), true), None);
        assert_eq!(replay(Path::new("/Users/dev"), false), None);
        assert_eq!(replay(&root.join("locks"), false), Some(false));
    }

    #[test]
    fn replay_invalidates_ancestors_descendants_aliases_and_lost_history() {
        let clears = |p: &str| (PathBuf::from(p), Inspection {
            root: Clear {
                rule: "cache".into(), inner: None, full_access: false,
                identity: (1, 2, 3, 4, 5, 6), size: (7, 8, 9),
            },
            branches: HashMap::new(), dirty: false,
        });
        let base = "/var/folders/Temp/tool";
        let sibling = "/var/folders/Temp/tool-2";
        let mut checks = Checks(HashMap::from([
            clears(base), clears(sibling), clears("/Users/dev/.cache/a"), clears("/Users/test/.cache/tool"),
        ]));
        checks.invalidate(&Changes {
            paths: vec![
                "/private/var/folders/Temp".into(), "/System/Volumes/Data/private/var/folders/temp/TOOL/a/b".into(),
                "/Users/test".into(), "/Users/test/.moved/tool/a/b".into(),
            ],
            rescan_dirs: vec!["/Users/Dev/.cache".into()],
            lost: false,
        });
        assert_eq!(checks.0.len(), 1);
        assert!(checks.0.contains_key(Path::new(sibling)));
        checks.invalidate(&Changes { paths: vec![], rescan_dirs: vec![], lost: true });
        assert!(checks.0.is_empty());
    }
}
