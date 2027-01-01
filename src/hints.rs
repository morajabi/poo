//! Hints that agents, scripts and tools leave about what they create, so poo can find it and
//! tell when it is safe to remove.
//!
//! - `.poo.json` at the root of build output: who made it, for which checkout, how to bring
//!   it back, and when it may go.
//! - `~/.config/poo/hints/*.json`: the same, with a `path`, for output where poo does not look
//!   (`/tmp`, another volume, a tool's own folder).
//! - `poo.json` in a checkout's git dir (`git rev-parse --git-dir`): the agent working there,
//!   whether its task is active or done, and which untracked folders are its build output.
//!
//! Hints go stale: agents crash, folders move, tasks continue after "done". So a hint never
//! decides alone. What poo can check, it checks on every scan (the owner path, the process,
//! that an output is untracked and inside its checkout). A hint that asks for more care is
//! taken as is. A hint that allows less care only shortens a wait: running builds, recent
//! use, an open agent or editor, uncommitted or unpushed work, your safety lists and the
//! safety floor still decide.
//!
//! Off by default (`hints.enabled`): until it is on, poo reads no hint at all. On or off,
//! nothing git tracks and no checkout below is ever deleted because a hint called it build
//! output (`deletable`, checked on every scan and again right before cleaning).

use crate::model::Cost;
use crate::procs::Proc;
use serde::Serialize;
use serde_json::Value;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

pub const FOLDER_HINT: &str = ".poo.json";
pub const CHECKOUT_HINT: &str = "poo.json";
/// "active" from a hint nobody rewrote for this long is a crashed or forgotten agent.
pub const ACTIVE_STALE_SECS: i64 = 72 * 3600;
const MAX_BYTES: u64 = 64 * 1024;
/// Folders `deletable` looks through for a checkout before it gives up and says no.
const WALK_LIMIT: usize = 250_000;

static ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Set from `hints.enabled` whenever the catalog loads. Off until then, so anything that runs
/// before reads no hints.
pub fn set_enabled(on: bool) {
    ENABLED.store(on, std::sync::atomic::Ordering::SeqCst);
}

pub fn enabled() -> bool {
    ENABLED.load(std::sync::atomic::Ordering::SeqCst)
}

/// What a hint says about one folder of build output.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ArtifactHint {
    /// The project or worktree it was built for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// The agent or tool that made it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rebuild: Option<String>,
    /// rebuild, redownload or data. Never lowers a rule's cost.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<Cost>,
    /// A process using it now; only believed while that process runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub process: Option<String>,
    /// Cold once unused this long.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_hours: Option<u64>,
    /// Cold after this time (unix seconds).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires: Option<i64>,
    /// Warm until this time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep_until: Option<i64>,
    /// Review before deleting.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub keep: bool,
    /// Orphaned once the owner is gone (default true).
    pub delete_with_owner: bool,
    /// folder, registry or checkout.
    pub source: String,
    /// When the hint was written (its file's mtime).
    pub written: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Active,
    Done,
    Abandoned,
    Keep,
}

/// One untracked folder (or file) a checkout hint says is build output.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Output {
    pub path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rebuild: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<Cost>,
}

/// What an agent says about the checkout it works in.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct CheckoutHint {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<Status>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub process: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr: Option<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<Output>,
    /// Untracked paths that hold work (notes, local env files): the checkout needs a look.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub keep_paths: Vec<PathBuf>,
    pub written: i64,
}

fn read_json(f: &Path) -> Option<(Value, i64)> {
    let md = std::fs::symlink_metadata(f).ok().filter(|m| m.is_file() && m.len() <= MAX_BYTES)?;
    let written = md.modified().ok().map(crate::util::system_time_secs).unwrap_or(0);
    let v: Value = serde_json::from_slice(&std::fs::read(f).ok()?).ok()?;
    Some((v, written))
}

fn text(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(|x| x.as_str()).map(str::trim).filter(|x| !x.is_empty()).map(|s| s.chars().take(500).collect())
}

fn clean_path(s: &str) -> Option<PathBuf> {
    let p = PathBuf::from(crate::util::expand(s));
    (!p.components().any(|c| matches!(c, Component::ParentDir))).then_some(p)
}

fn abs_path(v: &Value, k: &str) -> Option<PathBuf> {
    text(v, k).and_then(|s| clean_path(&s)).filter(|p| p.is_absolute())
}

fn cost_of(v: &Value) -> Option<Cost> {
    match text(v, "cost").as_deref() {
        Some("rebuild") => Some(Cost::Rebuild),
        Some("redownload") => Some(Cost::Redownload),
        Some("data") => Some(Cost::Data),
        // "none" would make it junk: a hint cannot do that.
        _ => None,
    }
}

fn pid_of(v: &Value) -> Option<i32> {
    v.get("pid").and_then(|x| x.as_i64()).filter(|p| *p > 1 && *p < i32::MAX as i64).map(|p| p as i32)
}

/// Unix seconds, or an ISO 8601 date or time (`2026-12-15`, `2026-12-15T18:00:00Z`,
/// `...+01:00`). A date alone is midnight UTC.
pub fn parse_time(v: &Value) -> Option<i64> {
    if let Some(n) = v.as_i64() {
        return Some(if n > 100_000_000_000 { n / 1000 } else { n });
    }
    let s = v.as_str()?.trim();
    let num = |a: usize, b: usize| s.get(a..b).and_then(|x| x.parse::<i64>().ok());
    let (y, m, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    if s.get(4..5) != Some("-") || s.get(7..8) != Some("-") || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let mut secs = days_from_civil(y, m as u32, d as u32) * 86400;
    if s.len() > 10 {
        let rest = s.get(10..)?;
        if !rest.starts_with('T') && !rest.starts_with(' ') {
            return None;
        }
        let (hh, mm) = (num(11, 13)?, num(14, 16)?);
        let ss = if s.get(16..17) == Some(":") { num(17, 19)? } else { 0 };
        secs += hh * 3600 + mm * 60 + ss;
        let tz = &rest[rest.find(|c: char| c == 'Z' || c == '+' || (c == '-')).unwrap_or(rest.len())..];
        if tz.len() >= 6 && (tz.starts_with('+') || tz.starts_with('-')) {
            let off = tz.get(1..3)?.parse::<i64>().ok()? * 3600 + tz.get(4..6)?.parse::<i64>().ok()? * 60;
            secs += if tz.starts_with('+') { -off } else { off };
        }
    }
    Some(secs)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

pub fn parse_artifact(v: &Value, source: &str, written: i64) -> ArtifactHint {
    ArtifactHint {
        owner: abs_path(v, "owner"),
        kind: text(v, "kind"),
        by: text(v, "by"),
        session: text(v, "session"),
        rebuild: text(v, "rebuild"),
        cost: cost_of(v),
        pid: pid_of(v),
        process: text(v, "process"),
        idle_hours: v.get("idle_hours").and_then(|x| x.as_u64()).filter(|h| *h > 0),
        expires: v.get("expires").and_then(parse_time),
        keep_until: v.get("keep_until").and_then(parse_time),
        keep: v.get("keep").and_then(|x| x.as_bool()).unwrap_or(false),
        delete_with_owner: v.get("delete_with_owner").and_then(|x| x.as_bool()).unwrap_or(true),
        source: source.into(),
        written,
    }
}

/// `.poo.json` in the folder itself.
pub fn folder_hint(dir: &Path) -> Option<ArtifactHint> {
    if !enabled() {
        return None;
    }
    let (v, written) = read_json(&dir.join(FOLDER_HINT))?;
    v.is_object().then(|| parse_artifact(&v, "folder", written))
}

pub fn registry_dir() -> PathBuf {
    crate::config::config_dir().join("hints")
}

/// Every entry in the registry: one object with a `path` per file, or an array of them.
/// Entries whose path is gone are left out; nothing here is ever deleted by poo.
pub fn registry() -> Vec<(PathBuf, ArtifactHint)> {
    if !enabled() {
        return vec![];
    }
    let Ok(rd) = std::fs::read_dir(registry_dir()) else { return vec![] };
    let mut files: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.extension().map_or(false, |x| x == "json")).collect();
    files.sort();
    let mut out: Vec<(PathBuf, ArtifactHint)> = vec![];
    for f in files {
        let Some((v, written)) = read_json(&f) else { continue };
        let list = match v {
            Value::Array(a) => a,
            Value::Object(_) => vec![v],
            _ => continue,
        };
        for e in list.iter().take(1000) {
            let Some(p) = abs_path(e, "path") else { continue };
            if std::fs::symlink_metadata(&p).map_or(true, |m| m.file_type().is_symlink()) || in_git_dir(&p) || is_git_dir(&p) || out.iter().any(|(q, _)| q == &p) {
                continue;
            }
            out.push((p, parse_artifact(e, "registry", written)));
        }
    }
    out
}

/// The hint for a folder: its own `.poo.json`, else its registry entry.
pub fn artifact_hint(dir: &Path, registry: &[(PathBuf, ArtifactHint)]) -> Option<ArtifactHint> {
    folder_hint(dir).or_else(|| registry.iter().find(|(p, _)| p == dir).map(|(_, h)| h.clone()))
}

fn parse_output(v: &Value, checkout: &Path) -> Option<Output> {
    let (raw, obj) = match v {
        Value::String(s) => (s.clone(), None),
        Value::Object(_) => (text(v, "path")?, Some(v)),
        _ => return None,
    };
    let p = clean_path(raw.trim_end_matches('/'))?;
    let p = if p.is_absolute() { p } else { checkout.join(p) };
    // Inside the checkout and not the checkout itself.
    if !p.starts_with(checkout) || p == checkout || in_git_dir(&p) {
        return None;
    }
    Some(Output { path: p, kind: obj.and_then(|o| text(o, "kind")), rebuild: obj.and_then(|o| text(o, "rebuild")), cost: obj.and_then(cost_of) })
}

pub fn parse_checkout(v: &Value, checkout: &Path, written: i64) -> CheckoutHint {
    let list = |k: &str| v.get(k).and_then(|x| x.as_array()).cloned().unwrap_or_default();
    CheckoutHint {
        by: text(v, "by"),
        session: text(v, "session"),
        task: text(v, "task"),
        status: match text(v, "status").as_deref() {
            Some("active") => Some(Status::Active),
            Some("done") => Some(Status::Done),
            Some("abandoned") => Some(Status::Abandoned),
            Some("keep") => Some(Status::Keep),
            _ => None,
        },
        pid: pid_of(v),
        process: text(v, "process"),
        pr: v.get("pr").filter(|x| x.is_u64() || x.is_string()).cloned(),
        outputs: list("outputs").iter().take(100).filter_map(|o| parse_output(o, checkout)).collect(),
        keep_paths: list("keep_paths").iter().take(100).filter_map(|o| parse_output(o, checkout)).map(|o| o.path).collect(),
        written,
    }
}

/// `poo.json` in the checkout's git dir: outside the working tree, so git status never sees
/// it, and gone with the worktree.
pub fn checkout_hint(checkout: &Path) -> Option<CheckoutHint> {
    if !enabled() {
        return None;
    }
    let gd = crate::providers::git::git_dir(checkout)?;
    let (v, written) = read_json(&gd.join(CHECKOUT_HINT))?;
    v.is_object().then(|| parse_checkout(&v, checkout, written))
}

/// The running process a hint names, if it still runs under that name.
pub fn alive<'a>(procs: &'a [Proc], pid: i32, process: Option<&str>) -> Option<&'a Proc> {
    procs.iter().find(|p| {
        p.pid == pid
            && process.map_or(true, |want| {
                let w = want.to_lowercase();
                let (n, t) = (p.name.to_lowercase(), p.tool.to_lowercase());
                n == w || t == w || (n.len() >= 15 && w.starts_with(&n))
            })
    })
}

// The disk can ignore case even when Git's index retains the old spelling
// after a rename. Probe the checkout itself, independent of core.ignoreCase.
fn literal_magic(checkout: &Path) -> Option<(&'static str, bool)> {
    let icase = checkout.join(".GIT").try_exists().ok()?;
    Some((if icase { ":(literal,icase)" } else { ":(literal)" }, icase))
}

/// Whether git tracks anything at or below `path` in `checkout` (unknown counts as yes).
/// The path is literal: a folder named `:x` or `*` is not a pathspec.
pub fn tracked(checkout: &Path, path: &Path) -> bool {
    let (Ok(checkout), Ok(path)) = (std::fs::canonicalize(checkout), std::fs::canonicalize(path)) else { return true };
    let (checkout, path) = (checkout.as_path(), path.as_path());
    let Some(rel) = path.strip_prefix(checkout).ok().and_then(Path::to_str) else { return true };
    let Some((magic, icase)) = literal_magic(checkout) else { return true };
    // Git's icase only folds ASCII. For non-ASCII names ask about the nearest
    // ASCII ancestor, then let the filesystem compare each indexed spelling.
    let prefix = Path::new(rel).ancestors().filter_map(Path::to_str).find(|p| !icase || p.is_ascii()).unwrap_or("");
    let spec = format!("{magic}{}", if prefix.is_empty() { "." } else { prefix });
    let Some(out) = crate::providers::git::git_bytes(checkout, &["ls-files", "-z", "--", &spec], 20) else { return true };
    if prefix == rel {
        return !out.is_empty();
    }
    let Ok(entries) = std::str::from_utf8(&out) else { return true };
    #[cfg(unix)]
    let identity = |p: &Path| {
        use std::os::unix::fs::MetadataExt;
        std::fs::symlink_metadata(p).map(|m| (m.dev(), m.ino()))
    };
    #[cfg(not(unix))]
    let identity = |p: &Path| std::fs::canonicalize(p);
    let Ok(target) = identity(path) else { return true };
    let depth = Path::new(rel).components().count();
    let mut previous = None;
    for entry in entries.split_terminator('\0') {
        let candidate: PathBuf = Path::new(entry).components().take(depth).collect();
        if previous.as_ref() == Some(&candidate) {
            continue;
        }
        match identity(&checkout.join(&candidate)) {
            Ok(id) if id == target => return true,
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return true,
            _ => {}
        }
        previous = Some(candidate);
    }
    false
}

/// A path through a `.git` folder or file, in any case (the disk ignores case).
pub fn in_git_dir(p: &Path) -> bool {
    p.components().any(|c| c.as_os_str().to_string_lossy().eq_ignore_ascii_case(".git"))
}

/// A git dir by its shape (a bare repo, a `.git` reached by another name).
pub fn is_git_dir(p: &Path) -> bool {
    p.join("HEAD").is_file() && p.join("objects").is_dir() && p.join("refs").is_dir()
}

/// What `first_below` does with one entry.
pub(crate) enum Look {
    Hit,
    /// Not a match, and not looked into if it is a folder.
    Skip,
    Go,
}

/// Find the first matching entry below `dir`, without following links. An unfinished
/// walk returns an error because it cannot establish that no match exists.
pub(crate) fn first_below(
    dir: &Path,
    look: &dyn Fn(&Path, bool) -> Look,
    root_dev: Option<u64>,
) -> Result<Option<PathBuf>, String> {
    walk_pending::<true>(&mut vec![dir.to_path_buf()], look, root_dev, &AtomicUsize::new(0), usize::MAX, Pass::All)
}

/// Directory counts from successful inspections. Zero requests a fresh walk.
pub(crate) type Branches = std::collections::HashMap<PathBuf, usize>;

#[derive(Clone, Copy)]
enum Pass<'a> {
    All,
    Divide(&'a Branches, &'a std::sync::Mutex<Vec<(PathBuf, usize)>>),
    Count(&'a AtomicUsize),
}

fn charge(seen: &AtomicUsize, n: usize) -> Result<(), String> {
    if n > WALK_LIMIT || seen.fetch_add(n, Ordering::Relaxed) > WALK_LIMIT - n {
        return Err(format!("more than {} folders to look through", WALK_LIMIT));
    }
    Ok(())
}

/// Broad caches need only directory markers. During a scan share a wide
/// tree across the existing pool, with the same error handling and a single
/// walk limit. Outside that pool (including cleanup), walk it synchronously.
pub(crate) fn first_dir_below(
    dir: &Path,
    look: &(dyn Fn(&Path, bool) -> Look + Sync),
    dev: u64,
    branches: &mut Branches,
) -> Result<Option<PathBuf>, String> {
    use rayon::prelude::*;
    let seen = AtomicUsize::new(0);
    if branches.is_empty() {
        return walk_dirs(dir, look, dev, &seen, Pass::All);
    }
    // Visit each branch's entry in its parent, even on a hit. For example,
    // a new sibling README can make an unchanged "fuzz" directory private.
    let pending = std::sync::Mutex::new(Vec::new());
    if let Some(hit) = walk_dirs(dir, look, dev, &seen, Pass::Divide(branches, &pending))? {
        return Ok(Some(hit));
    }
    let mut pending = pending.into_inner().unwrap();
    let hit = pending.par_iter_mut().map(|(path, count)| -> Result<_, String> {
        if *count > 0 {
            charge(&seen, *count)?;
            return Ok(None);
        }
        let local = AtomicUsize::new(0);
        let hit = walk_dirs(path, look, dev, &seen, Pass::Count(&local))?;
        *count = local.into_inner();
        Ok(hit)
    }).find_any(|result| !matches!(result, Ok(None))).unwrap_or(Ok(None))?;
    // An excluded or missing path was never reached. Don't certify it.
    *branches = pending.into_iter().collect();
    Ok(hit)
}

fn walk_dirs(
    dir: &Path, look: &(dyn Fn(&Path, bool) -> Look + Sync), dev: u64, seen: &AtomicUsize, pass: Pass<'_>,
) -> Result<Option<PathBuf>, String> {
    use rayon::prelude::*;
    let mut stack = vec![dir.to_path_buf()];
    let split = match rayon::current_thread_index() {
        Some(_) if rayon::current_num_threads() > 1 => rayon::current_num_threads() * 2,
        _ => usize::MAX,
    };
    let hit = walk_pending::<false>(&mut stack, look, Some(dev), seen, split, pass)?;
    if hit.is_some() || stack.is_empty() {
        return Ok(hit);
    }
    stack.into_par_iter()
        .map(|p| walk_pending::<false>(&mut vec![p], look, Some(dev), seen, usize::MAX, pass))
        .find_any(|result| !matches!(result, Ok(None)))
        .unwrap_or(Ok(None))
}

fn walk_pending<const FILES: bool>(
    stack: &mut Vec<PathBuf>,
    look: &dyn Fn(&Path, bool) -> Look,
    root_dev: Option<u64>,
    seen: &AtomicUsize,
    split: usize,
    pass: Pass<'_>,
) -> Result<Option<PathBuf>, String> {
    while let Some(d) = stack.pop() {
        charge(seen, 1)?;
        if let Pass::Count(count) = pass {
            count.fetch_add(1, Ordering::Relaxed);
        }
        let rd =
            std::fs::read_dir(&d).map_err(|e| format!("could not read {}: {}", d.display(), e))?;
        for e in rd {
            let e = e.map_err(|e| format!("could not read directory entry: {}", e))?;
            let is_dir = e
                .file_type()
                .map_err(|e| format!("could not inspect directory entry: {}", e))?
                .is_dir();
            if !FILES && !is_dir {
                continue;
            }
            let path = e.path();
            match look(&path, is_dir) {
                Look::Hit => return Ok(Some(path)),
                Look::Skip => continue,
                Look::Go => {}
            }
            if is_dir {
                #[cfg(unix)]
                if let Some(root_dev) = root_dev {
                    use std::os::unix::fs::MetadataExt;
                    let metadata = std::fs::symlink_metadata(&path)
                        .map_err(|e| format!("could not inspect directory: {}", e))?;
                    if !metadata.file_type().is_dir() {
                        return Err("directory changed during credential check".into());
                    }
                    if metadata.dev() != root_dev {
                        return Err("mount boundary in build output".into());
                    }
                }
                #[cfg(not(unix))]
                let _ = root_dev;
                if let Pass::Divide(branches, pending) = pass {
                    if let Some(&count) = branches.get(&path) {
                        pending.lock().unwrap().push((path, count));
                        continue;
                    }
                }
                stack.push(path);
            }
        }
        if stack.len() >= split {
            break;
        }
    }
    Ok(None)
}

/// A checkout (including a linked worktree) or a bare repository. Ask about
/// the shape of the parent only for a HEAD entry, not for every directory.
pub(crate) fn git_marker(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default();
    name.eq_ignore_ascii_case(".git") || (name == "HEAD" && path.parent().is_some_and(is_git_dir))
}

pub(crate) fn git_below(dir: &Path) -> Result<Option<PathBuf>, String> {
    let dev = crate::fsutil::dev_of(dir).ok_or("could not inspect the folder")?;
    first_below(dir, &|path, _| if git_marker(path) { Look::Hit } else { Look::Go }, Some(dev))
}

/// A nested checkout does not stop an outer repository tracking the same files.
/// Check every index except a worktree registration confirmed to be missing.
/// An inaccessible ancestor or a failed Git command counts as tracked.
fn any_index<'a>(path: &'a Path, orphan: Option<&Path>, mut check: impl FnMut(&'a Path) -> bool) -> bool {
    for parent in path.ancestors().skip(1) {
        match std::fs::symlink_metadata(parent.join(".git")) {
            Ok(_) if Some(parent) != orphan && check(parent) => return true,
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return true,
        }
    }
    false
}

pub(crate) fn tracked_in_checkout(path: &Path, orphan: Option<&Path>) -> bool {
    any_index(path, orphan, |parent| tracked(parent, path))
}

/// Group this scan's artifact probes by every enclosing checkout. Only a
/// successful, empty answer clears a whole group. If Git finds anything,
/// ask about each path as usual, including its filesystem spelling checks.
/// Never persist the results: a worktree's index can be outside the scan.
pub(crate) fn tracked_for_scan<'a>(
    artifacts: impl Iterator<Item = (&'a Path, Option<&'a Path>)>,
) -> std::collections::HashSet<&'a Path> {
    use rayon::prelude::*;
    use std::collections::{HashMap, HashSet};
    let mut groups: HashMap<&Path, Vec<&Path>> = HashMap::new();
    let mut blocked = HashSet::new();
    for (path, orphan) in artifacts {
        if any_index(path, orphan, |repo| {
            groups.entry(repo).or_default().push(path);
            false
        }) {
            blocked.insert(path);
        }
    }
    // Keep argument lists bounded and limit the cost of falling back in
    // a large checkout containing a mix of tracked and untracked output.
    let hits: Vec<_> = groups.into_par_iter().map(|(repo, paths)| {
        paths.par_chunks(16)
            .filter(|chunk| chunk.len() == 1 || all_untracked(repo, chunk) != Some(true))
            .flat_map(|chunk| chunk.par_iter().copied())
            .filter(|p| tracked(repo, p))
            .collect::<Vec<_>>()
    }).collect();
    blocked.extend(hits.into_iter().flatten());
    blocked
}

fn all_untracked(repo: &Path, paths: &[&Path]) -> Option<bool> {
    let repo = std::fs::canonicalize(repo).ok()?;
    let (magic, icase) = literal_magic(&repo)?;
    let mut args = vec![String::from("ls-files"), "-z".into(), "--".into()];
    for path in paths {
        let real = std::fs::canonicalize(path).ok()?;
        let rel = real.strip_prefix(&repo).ok()?.to_str()?;
        if rel.is_empty() || (icase && !rel.is_ascii()) {
            return None;
        }
        args.push(format!("{magic}{rel}"));
    }
    Some(crate::providers::git::git_bytes(&repo, &args, 20)?.is_empty())
}

/// What anything a hint declares must pass before poo deletes it, whatever the hint says:
/// no checkout anywhere below it, and nothing git tracks at or below it in the checkout
/// around it. Not knowing counts as no.
pub fn deletable(path: &Path) -> Result<(), String> {
    let md = std::fs::symlink_metadata(path).map_err(|_| "not there".to_string())?;
    if md.file_type().is_symlink() {
        return Err("is a symlink".into());
    }
    // Its name on disk: `.GIT` is `.git`, `Build` is `build`.
    let real = std::fs::canonicalize(path).map_err(|e| format!("could not resolve it: {}", e))?;
    let path = real.as_path();
    if in_git_dir(path) || is_git_dir(path) {
        return Err("is a git folder".into());
    }
    if md.is_dir() {
        if let Some(g) = git_below(path)? {
            let at = g.parent().unwrap_or(path);
            return Err(if at == path { "is a git checkout".to_string() } else { format!("holds a git checkout ({})", at.strip_prefix(path).unwrap_or(at).display()) });
        }
    }
    // The checkout around it, if any: git tracks nothing at or below it there.
    if tracked_in_checkout(path, None) {
        return Err("git tracks files in it".into());
    }
    Ok(())
}

/// Whether an item is there only because a hint says so: the hint rules, and output the
/// registry or a checkout hint declared that an artifact rule then recognised.
pub fn declared(rule: &str, meta: &std::collections::BTreeMap<String, Value>) -> bool {
    rule.starts_with("hint.") || meta.get("declared").and_then(|v| v.as_bool()) == Some(true) || matches!(meta.get("hint").and_then(|h| h.get("source")).and_then(|s| s.as_str()), Some("registry" | "checkout"))
}

/// Checks a declared output before poo believes it: there, not a link, inside its checkout
/// through real folders, no checkout anywhere inside, nothing git tracks.
pub fn verify_output(checkout: &Path, o: &Output) -> Result<(), String> {
    let md = std::fs::symlink_metadata(&o.path).map_err(|_| "not there".to_string())?;
    if md.file_type().is_symlink() {
        return Err("is a symlink".into());
    }
    if std::fs::canonicalize(&o.path).map_or(true, |r| in_git_dir(&r) || is_git_dir(&r)) {
        return Err("is a git folder".into());
    }
    let mut a = o.path.parent();
    while let Some(d) = a {
        if d == checkout {
            break;
        }
        if std::fs::symlink_metadata(d).map_or(true, |m| m.file_type().is_symlink()) {
            return Err("a folder above it is a symlink".into());
        }
        a = d.parent();
    }
    if md.is_dir() {
        if let Some(g) = git_below(&o.path)? {
            return Err(format!("holds a git checkout ({})", g.parent().unwrap_or(&o.path).display()));
        }
    }
    if tracked(checkout, &o.path) {
        return Err("git tracks files in it".into());
    }
    Ok(())
}

/// Before cleaning an item poo only knows from a hint: is it still declared, and still safe
/// to call build output?
pub fn still_declared(path: &Path, project: Option<&Path>) -> Result<(), String> {
    if !enabled() {
        return Err("hints are off (hints.enabled)".into());
    }
    if registry().iter().any(|(p, _)| p == path) {
        return deletable(path);
    }
    let checkout = project.ok_or("no hint declares it any more")?;
    let h = checkout_hint(checkout).ok_or("its checkout's hint is gone")?;
    let o = h.outputs.iter().find(|o| o.path == path).ok_or("its checkout's hint no longer lists it")?;
    verify_output(checkout, o)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[cfg(unix)]
    #[test]
    fn directory_search_shares_the_walk_limit_and_never_follows_links() {
        let base = std::env::temp_dir().join(format!("poo-dir-search-{}", std::process::id()));
        let dir = base.join("root");
        let kept = dir.join("kept");
        let outside = base.join("outside");
        for i in 0..24 {
            std::fs::create_dir_all(dir.join(format!("{i}/nested"))).unwrap();
        }
        std::fs::create_dir_all(kept.join("marker")).unwrap();
        std::fs::create_dir_all(outside.join("marker")).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("link")).unwrap();
        std::fs::write(dir.join("marker"), "a file").unwrap();
        let look = |p: &Path, is_dir: bool| {
            assert!(is_dir);
            if p == kept { Look::Skip } else if p.ends_with("marker") { Look::Hit } else { Look::Go }
        };
        let dev = crate::fsutil::dev_of(&dir).unwrap();
        let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap();
        pool.install(|| {
            assert_eq!(first_dir_below(&dir, &look, dev, &mut Branches::new()).unwrap(), None);
            assert!(first_dir_below(&dir, &look, dev ^ 1, &mut Branches::new()).is_err());
            let mut branches = Branches::from([(dir.join("19"), 0), (kept.clone(), 0), (dir.join("link"), 0)]);
            assert_eq!(first_dir_below(&dir, &look, dev, &mut branches).unwrap(), None);
            assert_eq!(branches, Branches::from([(dir.join("19"), 2)]));
            let mut too_many = Branches::from([(dir.join("19"), WALK_LIMIT)]);
            assert!(first_dir_below(&dir, &look, dev, &mut too_many).is_err());
            let mut boundary = Branches::from([(dir.join("19"), 2)]);
            let hit = |p: &Path, _: bool| if p.ends_with("19") { Look::Hit } else { Look::Go };
            assert_eq!(first_dir_below(&dir, &hit, dev, &mut boundary).unwrap(), Some(dir.join("19")));
            let marker = dir.join("19/nested/marker");
            std::fs::create_dir(&marker).unwrap();
            let mut fresh = Branches::from([(dir.join("19"), 0)]);
            assert_eq!(first_dir_below(&dir, &look, dev, &mut fresh).unwrap(), Some(marker.clone()));
            assert_eq!(first_dir_below(&dir, &look, dev, &mut Branches::new()).unwrap(), Some(marker));
        });
        let seen = AtomicUsize::new(WALK_LIMIT - 1);
        let mut pending = vec![dir.clone()];
        walk_pending::<false>(&mut pending, &look, Some(dev), &seen, 2, Pass::All).unwrap();
        assert!(walk_pending::<false>(&mut pending, &look, Some(dev), &seen, usize::MAX, Pass::All).is_err());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn times() {
        assert_eq!(parse_time(&json!("1970-01-02")), Some(86400));
        assert_eq!(parse_time(&json!("2026-12-08T00:00:00Z")), Some(1796688000));
        assert_eq!(parse_time(&json!("2026-12-08T01:00:00+01:00")), Some(1796688000));
        assert_eq!(parse_time(&json!("2026-12-08 00:30")), Some(1796689800));
        assert_eq!(parse_time(&json!(1796688000)), Some(1796688000));
        assert_eq!(parse_time(&json!(1796688000123i64)), Some(1796688000));
        assert_eq!(parse_time(&json!("soon")), None);
        assert_eq!(parse_time(&json!("2026-13-01")), None);
    }

    #[test]
    #[cfg_attr(windows, ignore = "Unix paths: /w/a is not absolute on Windows")]
    fn artifact_fields_and_limits() {
        let h = parse_artifact(&json!({"owner": "/w/a", "cost": "none", "pid": 1, "idle_hours": 0, "expires": "2026-12-09", "keep": true}), "folder", 5);
        assert_eq!(h.owner.as_deref(), Some(Path::new("/w/a")));
        assert_eq!((h.cost, h.pid, h.idle_hours), (None, None, None), "no junk, no launchd, no zero window");
        assert!(h.keep && h.delete_with_owner && h.expires.is_some());
        assert_eq!(parse_artifact(&json!({"owner": "relative/x"}), "folder", 0).owner, None);
        assert_eq!(parse_artifact(&json!({"owner": "/w/../etc"}), "folder", 0).owner, None);
    }

    #[test]
    fn outputs_stay_inside_their_checkout() {
        let k = Path::new("/w/app");
        let h = parse_checkout(&json!({"status": "done", "outputs": ["build/dd/", {"path": "/w/app/.cache", "cost": "redownload"}, "../other", "/etc", ".", ".git/x"], "keep_paths": ["notes"]}), k, 0);
        assert_eq!(h.status, Some(Status::Done));
        assert_eq!(h.outputs.iter().map(|o| o.path.clone()).collect::<Vec<_>>(), vec![k.join("build/dd"), k.join(".cache")]);
        assert_eq!(h.outputs[1].cost, Some(Cost::Redownload));
        assert_eq!(h.keep_paths, vec![k.join("notes")]);
    }
}

/// Fields `poo hint` sets. Absent ones keep what the file already says.
#[derive(Default)]
pub struct Write {
    pub fields: serde_json::Map<String, Value>,
    pub outputs: Vec<String>,
    pub keep_paths: Vec<String>,
}

/// Merges `w` into the JSON object at `f` (creating it), writing atomically. Returns the object.
fn merge_into(f: &Path, w: &Write) -> Result<Value, String> {
    // A hint poo cannot read is someone's, half written or too big: never replaced unseen.
    let mut obj = match std::fs::symlink_metadata(f) {
        Err(_) => Default::default(),
        Ok(_) => read_json(f)
            .and_then(|(v, _)| v.as_object().cloned())
            .ok_or_else(|| format!("{} is not a JSON object poo can read (at most 64 KB); fix or remove it first", f.display()))?,
    };
    for (k, v) in &w.fields {
        if v.is_null() {
            obj.remove(k);
        } else {
            obj.insert(k.clone(), v.clone());
        }
    }
    for (key, add) in [("outputs", &w.outputs), ("keep_paths", &w.keep_paths)] {
        if add.is_empty() {
            continue;
        }
        let mut list: Vec<Value> = obj.get(key).and_then(|v| v.as_array().cloned()).unwrap_or_default();
        for a in add {
            if !list.iter().any(|x| x.as_str() == Some(a) || x["path"].as_str() == Some(a)) {
                list.push(Value::String(a.clone()));
            }
        }
        obj.insert(key.into(), Value::Array(list));
    }
    let v = Value::Object(obj);
    if let Some(d) = f.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("{}: {}", d.display(), e))?;
    }
    let tmp = f.with_extension(format!("json.{}", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec_pretty(&v).unwrap_or_default()).map_err(|e| format!("{}: {}", tmp.display(), e))?;
    std::fs::rename(&tmp, f).map_err(|e| format!("{}: {}", f.display(), e))?;
    Ok(v)
}

/// Writes an artifact hint: `.poo.json` in the folder, or a registry entry for it.
/// A checkout is never build output, so its root is refused.
pub fn write_artifact(dir: &Path, w: &mut Write, registry: bool) -> Result<(PathBuf, Value), String> {
    let dir = std::fs::canonicalize(dir).map_err(|e| format!("{}: {}", dir.display(), e))?;
    if !dir.is_dir() {
        return Err(format!("{} is not a folder", dir.display()));
    }
    if dir.join(".git").exists() {
        return Err(format!("{} is a checkout, not build output; use --checkout", dir.display()));
    }
    if in_git_dir(&dir) || is_git_dir(&dir) {
        return Err(format!("{} is a git folder, not build output", dir.display()));
    }
    if dir == crate::util::home() || dir.parent().is_none() {
        return Err(format!("{} is too broad to be build output", dir.display()));
    }
    let f = if registry {
        w.fields.insert("path".into(), Value::String(dir.to_string_lossy().into()));
        let full = dir.to_string_lossy();
        let slug: String = full.trim_start_matches('/').chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '.' { c } else { '_' }).collect();
        // The hash keeps /a/b_c and /a_b/c apart.
        registry_dir().join(format!("{}-{}.json", &slug[slug.len().saturating_sub(160)..], crate::util::short_hash(&full)))
    } else {
        dir.join(FOLDER_HINT)
    };
    let v = merge_into(&f, w)?;
    Ok((f, v))
}

/// Writes the checkout hint in the git dir of the checkout holding `dir`.
pub fn write_checkout(dir: &Path, w: &mut Write) -> Result<(PathBuf, PathBuf, Value), String> {
    let dir = std::fs::canonicalize(dir).map_err(|e| format!("{}: {}", dir.display(), e))?;
    let checkout = dir.ancestors().find(|a| a.join(".git").exists()).ok_or_else(|| format!("{} is not inside a git checkout", dir.display()))?.to_path_buf();
    let gd = crate::providers::git::git_dir(&checkout).ok_or("its git dir could not be found")?;
    if let Some(s) = w.fields.get("status").and_then(|s| s.as_str()) {
        if !["active", "done", "abandoned", "keep"].contains(&s) {
            return Err(format!("status is active, done, abandoned or keep, not {}", s));
        }
    }
    // Stored relative to the checkout, so they still hold if it moves.
    for list in [&mut w.outputs, &mut w.keep_paths] {
        for p in list.iter_mut() {
            let abs = if Path::new(p.as_str()).is_absolute() { PathBuf::from(&*p) } else { dir.join(&*p) };
            let rel = abs.strip_prefix(&checkout).map(Path::to_path_buf).unwrap_or_default();
            if rel.as_os_str().is_empty() || rel.components().any(|c| !matches!(c, Component::Normal(_))) || rel.starts_with(".git") {
                return Err(format!("{} is not a path inside {}", p, checkout.display()));
            }
            *p = rel.to_string_lossy().into_owned();
        }
    }
    let v = merge_into(&gd.join(CHECKOUT_HINT), w)?;
    Ok((checkout, gd.join(CHECKOUT_HINT), v))
}
