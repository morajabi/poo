//! Git repos, linked worktrees and ignored folders.

use crate::util::run_capture;
use std::ffi::{OsStr, OsString};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(windows)]
use crate::windows::OsStrExt;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct WorktreeInfo {
    pub path: PathBuf,
    pub head: Option<String>,
    pub branch: Option<String>,
    pub detached: bool,
    pub locked: bool,
    pub prunable: bool,
    pub is_main: bool,
}

// Every git poo runs goes through `command`. poo runs git in repositories it did not
// make (an archive unpacked in Downloads can carry its own .git/config), and a
// repository's own config can name programs git runs: an fsmonitor command and hooks on
// any status, clean filters when git rereads a file, merge drivers in merge-tree. The
// first two are switched off for every call. Filters and merge drivers have names only
// the config knows, so the calls that can run them (status, stash, hash-object,
// merge-tree) take `driver_overrides` too.

/// GIT_* variables poo keeps: who commits a stash, and which global and system config
/// apply. The rest (GIT_DIR, GIT_INDEX_FILE, GIT_CONFIG_PARAMETERS, pathspec modes...)
/// come from a parent git, as when poo runs inside a hook, and would aim at another repo.
const KEEP_GIT_ENV: &[&str] = &[
    "GIT_AUTHOR_NAME",
    "GIT_AUTHOR_EMAIL",
    "GIT_AUTHOR_DATE",
    "GIT_COMMITTER_NAME",
    "GIT_COMMITTER_EMAIL",
    "GIT_COMMITTER_DATE",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
    "GIT_CONFIG_NOSYSTEM",
    "GIT_EXEC_PATH",
];

/// `git -C dir` with the repository's fsmonitor and hooks switched off and a clean GIT_* environment.
pub fn command(dir: &Path) -> std::process::Command {
    // With the tool PATH, as every tool poo runs: git starts git-lfs and other helpers by
    // name, and the app and launchd give poo only the system folders.
    let program = crate::util::which("git").unwrap_or_else(|| "git".into());
    let mut c = std::process::Command::new(&program);
    c.env("PATH", crate::util::tool_path(&program.to_string_lossy()));
    for (key, _) in std::env::vars_os() {
        let k = key.to_string_lossy();
        if k.starts_with("GIT_") && !KEEP_GIT_ENV.contains(&k.as_ref()) {
            c.env_remove(&key);
        }
    }
    // Even merge-tree and cat-file can fetch missing objects in a partial
    // clone. Poo's Git commands are local. Deny transports too for older
    // versions of Git that don't support GIT_NO_LAZY_FETCH.
    c.env("GIT_NO_LAZY_FETCH", "1").env("GIT_ALLOW_PROTOCOL", "");
    c.args(["-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null"]).arg("-C").arg(dir);
    c
}

/// Runs `command(dir)` plus `args` with a timeout: stdout when git exits 0.
pub fn git_bytes(dir: &Path, args: &[impl AsRef<OsStr>], timeout: u64) -> Option<Vec<u8>> {
    let mut c = command(dir);
    // --no-optional-locks: never refresh .git/index, which would make poo itself look like activity.
    c.arg("--no-optional-locks").args(args);
    match crate::util::run_command(c, timeout)? {
        (status, out) if status.success() => Some(out),
        _ => None,
    }
}

pub fn git(dir: &Path, args: &[&str], timeout: u64) -> Option<String> {
    git_bytes(dir, args, timeout).map(|out| String::from_utf8_lossy(&out).into_owned())
}

/// `-c` arguments that switch off the filters and merge drivers the repository defines
/// itself (its .git/config, config.worktree or a file they include). Global and system
/// config are the user's own and stay. A filter is kept when it is Git LFS or git-crypt
/// run from PATH, which their own setup writes into a repository. None when the config
/// cannot be read: then nothing that runs drivers should run either.
pub fn driver_overrides(dir: &Path) -> Option<Vec<String>> {
    let mut c = command(dir);
    c.args(["config", "--show-scope", "--includes", "-z", "--get-regexp", r"^(filter\..*\.(clean|smudge|process)|merge\..*\.driver)$"]);
    let (status, out) = crate::util::run_command(c, 10)?;
    match status.code() {
        Some(0) => overrides_for(&out),
        Some(1) => Some(vec![]), // no such keys
        _ => None,
    }
}

/// Parses `git config --show-scope -z --get-regexp` output ("scope\0key\nvalue\0") into overrides.
fn overrides_for(listing: &[u8]) -> Option<Vec<String>> {
    let mut out: Vec<String> = vec![];
    let mut fields = listing.split(|&b| b == 0);
    while let Some(scope) = fields.next() {
        if scope.is_empty() {
            continue;
        }
        let entry = String::from_utf8_lossy(fields.next()?).into_owned();
        let (key, value) = entry.split_once('\n').unwrap_or((entry.as_str(), ""));
        if matches!(scope, b"global" | b"system") {
            continue;
        }
        let (section, rest) = key.split_once('.')?;
        let (name, _) = rest.rsplit_once('.')?;
        if section == "filter" && trusted_filter(value) {
            continue;
        }
        // A name git could not take back in `-c name=value`: nothing to switch it off with.
        if name.contains('=') {
            return None;
        }
        // An empty command runs nothing: a filter passes content through, a merge driver
        // fails, which merge-tree reports as a conflict.
        let set: &[(&str, &str)] = if section == "filter" {
            &[("clean", ""), ("smudge", ""), ("process", ""), ("required", "false")]
        } else {
            &[("driver", "")]
        };
        for (v, val) in set {
            let arg = format!("{}.{}.{}={}", section, name, v, val);
            if !out.contains(&arg) {
                out.push("-c".into());
                out.push(arg);
            }
        }
    }
    Some(out)
}

/// Git LFS's and git-crypt's own filter commands, with the program found on PATH.
fn trusted_filter(value: &str) -> bool {
    trusted_filter_with(value, &|name| crate::util::which(name))
}

fn trusted_filter_with(value: &str, installed_at: &dyn Fn(&str) -> Option<std::path::PathBuf>) -> bool {
    let mut words = value.split_whitespace();
    let program = words.next().unwrap_or("").trim_matches('"');
    // By name from PATH, or by the full path of that same installed tool: git-crypt writes its
    // own absolute path into the repository's config ("/opt/homebrew/bin/git-crypt" clean).
    let name = Path::new(program).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    if program.contains('/') {
        let same = |p: &Path| std::fs::canonicalize(p).ok();
        let installed = installed_at(&name).and_then(|w| same(&w));
        if installed.is_none() || same(Path::new(program)) != installed {
            return false;
        }
    }
    let allowed: &[&str] = match name.as_str() {
        "git-lfs" => &["clean", "smudge", "filter-process", "--skip", "--", "%f"],
        "git-crypt" => &["clean", "smudge"],
        _ => return false,
    };
    words.all(|w| allowed.contains(&w) || (name == "git-crypt" && w.starts_with("--key-name=")))
}

/// `command(dir)` with the repository's own filters and merge drivers switched off as well.
pub fn command_without_drivers(dir: &Path) -> Option<std::process::Command> {
    let overrides = driver_overrides(dir)?;
    let mut c = command(dir);
    c.args(overrides);
    Some(c)
}

fn git_without_drivers(dir: &Path, args: &[impl AsRef<OsStr>], timeout: u64) -> Option<Vec<u8>> {
    let mut c = command_without_drivers(dir)?;
    c.arg("--no-optional-locks").args(args);
    match crate::util::run_command(c, timeout)? {
        (status, out) if status.success() => Some(out),
        _ => None,
    }
}

pub fn worktrees(repo: &Path) -> Vec<WorktreeInfo> {
    let Some(out) = git(repo, &["worktree", "list", "--porcelain"], 10) else { return vec![] };
    let mut list = vec![];
    let mut cur: Option<WorktreeInfo> = None;
    for line in out.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            if let Some(w) = cur.take() {
                list.push(w);
            }
            cur = Some(WorktreeInfo {
                path: PathBuf::from(p),
                head: None,
                branch: None,
                detached: false,
                locked: false,
                prunable: false,
                is_main: list.is_empty(),
            });
        } else if let Some(w) = cur.as_mut() {
            if let Some(h) = line.strip_prefix("HEAD ") {
                w.head = Some(h.to_string());
            } else if let Some(b) = line.strip_prefix("branch ") {
                w.branch = Some(b.trim_start_matches("refs/heads/").to_string());
            } else if line == "detached" {
                w.detached = true;
            } else if line.starts_with("locked") {
                w.locked = true;
            } else if line.starts_with("prunable") {
                w.prunable = true;
            }
        }
    }
    if let Some(w) = cur {
        list.push(w);
    }
    list
}

/// Resolves the git dir of a checkout: `.git` dir, or the target of a `.git` file.
pub fn git_dir(checkout: &Path) -> Option<PathBuf> {
    let dot = checkout.join(".git");
    let md = std::fs::symlink_metadata(&dot).ok()?;
    if md.is_dir() {
        return Some(dot);
    }
    let text = std::fs::read_to_string(&dot).ok()?;
    let p = text.trim().strip_prefix("gitdir:")?.trim();
    let p = PathBuf::from(p);
    Some(if p.is_absolute() { p } else { checkout.join(p) })
}

/// A lost registration can come back (for instance after remounting a disk).
/// Check the gitfile itself and every intervening folder without following links.
pub(crate) fn still_orphaned(root: &Path, path: &Path) -> bool {
    path.starts_with(root)
        && std::fs::symlink_metadata(root.join(".git")).is_ok_and(|m| m.is_file())
        && git_dir(root).is_some_and(|p| matches!(p.try_exists(), Ok(false)))
        && (path == root || path.ancestors().skip(1).take_while(|p| *p != root).all(|p| {
            matches!(std::fs::symlink_metadata(p.join(".git")), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
        }))
}

/// A clean checkout can still hold a paused operation. Its state is private to this
/// worktree, even when HEAD and all its files are identical to another checkout's.
pub fn check_no_operation(checkout: &Path) -> Result<(), String> {
    // No git folder of its own: nothing is paused here. Removal still checks that git lists
    // the worktree, and refuses one it does not.
    let Some(gd) = git_dir(checkout).filter(|d| d.is_dir()) else { return Ok(()) };
    for (marker, operation) in [
        ("BISECT_START", "bisect"),
        ("rebase-merge", "rebase"),
        ("rebase-apply/applying", "am"),
        ("rebase-apply", "rebase"),
        ("MERGE_HEAD", "merge"),
        ("CHERRY_PICK_HEAD", "cherry-pick"),
        ("REVERT_HEAD", "revert"),
        ("sequencer", "cherry-pick or revert"),
    ] {
        if gd.join(marker).try_exists().map_err(|e| format!("could not check git {}: {}", operation, e))? {
            let operation = if marker == "sequencer" { sequence_name(&gd).unwrap_or(operation) } else { operation };
            return Err(format!("git {} in progress; finish or abort it before removing this worktree", operation));
        }
    }
    // A single cherry-pick -n can stop without CHERRY_PICK_HEAD. MERGE_MSG
    // alone outlives conflict resolution, so also require unmerged index entries.
    if gd.join("MERGE_MSG").try_exists().map_err(|e| format!("could not check git merge message: {}", e))? {
        let conflicts = git(checkout, &["ls-files", "--unmerged"], 10).ok_or("could not check for unresolved git conflicts")?;
        if !conflicts.is_empty() {
            return Err("unresolved git conflicts (possibly a cherry-pick or revert); resolve them before removing this worktree".into());
        }
    }
    Ok(())
}

// Between commits in a sequence there may be no CHERRY_PICK_HEAD or REVERT_HEAD.
fn sequence_name(gd: &Path) -> Option<&'static str> {
    use std::io::Read;
    #[cfg(unix)]
    let mut todo = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::File::options().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW).open(gd.join("sequencer/todo")).ok()?
    };
    // Windows: never through a symlink or junction either.
    #[cfg(windows)]
    let mut todo = {
        let p = gd.join("sequencer/todo");
        if std::fs::symlink_metadata(&p).ok()?.file_type().is_symlink() {
            return None;
        }
        std::fs::File::open(p).ok()?
    };
    if !todo.metadata().ok()?.is_file() {
        return None;
    }
    let mut prefix = [0; 7];
    todo.read_exact(&mut prefix).ok()?;
    match &prefix {
        b"revert " => Some("revert"),
        _ if prefix.starts_with(b"pick ") => Some("cherry-pick"),
        _ => None,
    }
}

/// Resolve a commondir file's path relative to its Git directory.
pub fn resolve_common_dir(git_dir: &Path, text: &str) -> Option<PathBuf> {
    std::fs::canonicalize(git_dir.join(text.trim())).ok()
}

/// Where to run Git for a linked checkout's canonical common directory.
/// A bare store or separate Git directory can sit inside an unrelated repo.
/// Refuse to use that enclosing repo if Git walks up from a broken store.
pub(crate) fn repo_for_common(common: &Path) -> Option<PathBuf> {
    // The usual main checkout has its own index. Avoid spawning Git there
    // once for every linked worktree during a scan.
    if common.ends_with(".git") && common.join("index").is_file() && crate::hints::is_git_dir(common) {
        return common.parent().map(Path::to_path_buf);
    }
    let out = git(common, &["rev-parse", "--absolute-git-dir", "--is-bare-repository"], 5)?;
    let (dir, bare) = out.trim_end().rsplit_once('\n')?;
    if std::fs::canonicalize(dir.trim_end_matches('\r')).ok()? != common {
        return None;
    }
    match bare {
        "false" if common.ends_with(".git") => common.parent().map(Path::to_path_buf),
        "true" | "false" => Some(common.to_path_buf()),
        _ => None,
    }
}

/// Resolve linked worktrees to their shared object store.
pub fn common_dir(checkout: &Path) -> Option<PathBuf> {
    if std::fs::symlink_metadata(checkout.join(".git")).ok()?.file_type().is_symlink() { return None; }
    let dir = std::fs::canonicalize(git_dir(checkout)?).ok()?;
    match std::fs::read_to_string(dir.join("commondir")) {
        Ok(text) => resolve_common_dir(&dir, &text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(dir),
        Err(_) => None,
    }
}

#[derive(Debug)]
pub struct PackFile {
    pub path: PathBuf,
    pub bytes: u64,
    pub modified: i64,
}

/// Git's answer for one object store, kept while its objects and pack folders are unchanged:
/// asking `git count-objects` in every repository on every scan cost up to a second.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PackGarbageSeen {
    stamp: (i128, i128),
    /// Names in objects/pack. An answer git could not give is asked again next time.
    files: Vec<String>,
}

fn dir_stamp(dir: &Path) -> Option<i128> {
    let m = std::fs::symlink_metadata(dir).ok()?;
    let t = m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(t.as_nanos() as i128)
}

/// `pack_garbage`, answered from `seen` when the store's folders have not changed since (files
/// are measured again, so one still growing shows its size now). Returns what to remember.
pub fn pack_garbage_cached(common: &Path, seen: Option<&PackGarbageSeen>) -> (Option<Vec<PackFile>>, Option<PackGarbageSeen>) {
    let objects = common.join("objects");
    let pack = objects.join("pack");
    let Some(stamp) = dir_stamp(&objects).zip(dir_stamp(&pack)) else { return (None, None) };
    if let Some(old) = seen.filter(|s| s.stamp == stamp) {
        let again: Option<Vec<PackFile>> = old.files
            .iter()
            .map(|n| {
                let path = pack.join(n);
                let md = std::fs::symlink_metadata(&path).ok().filter(|m| m.file_type().is_file())?;
                Some(PackFile { modified: crate::fsutil::mtime(&path)?, bytes: md.len(), path })
            })
            .collect();
        if let Some(files) = again {
            return (Some(files), Some(old.clone()));
        }
    }
    let files = pack_garbage(common);
    let keep = files.as_ref().map(|f| PackGarbageSeen { stamp, files: f.iter().filter_map(|p| p.path.file_name().map(|n| n.to_string_lossy().into_owned())).collect() });
    (files, keep)
}

/// Only trust a complete, unambiguous account from Git, never a filename heuristic.
pub fn pack_garbage(common: &Path) -> Option<Vec<PackFile>> {
    let objects = common.join("objects");
    let pack = objects.join("pack");
    for dir in [&objects, &pack] {
        let md = std::fs::symlink_metadata(dir).ok()?;
        if !md.file_type().is_dir() { return None; }
    }
    // Alternates can refer to another store; skip rather than probing outside the scope.
    match std::fs::symlink_metadata(objects.join("info/alternates")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {},
        _ => return None,
    }
    // Through `command`: hooks, fsmonitor and the caller's GIT_* settings stay out.
    let mut c = command(common);
    c.arg(format!("--git-dir={}", common.to_str()?)).args(["--no-optional-locks", "count-objects", "-v"]).env("LC_ALL", "C");
    let (status, out, err) = crate::util::run_command_with_stderr(c, 10)?;
    if !status.success() {
        return None;
    }
    parse_pack_garbage(&pack, &out, &err)
}

fn parse_pack_garbage(pack: &Path, out: &[u8], err: &[u8]) -> Option<Vec<PackFile>> {
    let out = std::str::from_utf8(out).ok()?;
    let mut counts = out.lines().filter_map(|line| line.strip_prefix("garbage: "));
    let count: usize = counts.next()?.parse().ok()?;
    if counts.next().is_some() { return None; }
    let mut seen = std::collections::HashSet::new();
    let mut files = Vec::new();
    let stderr = std::str::from_utf8(err).ok()?;
    if stderr.chars().any(|c| c.is_control() && c != '\n') { return None; }
    for line in stderr.lines() {
        if line.is_empty() { return None; }
        let warning = line.strip_prefix("warning: ")?;
        let path = ["garbage found: ", "no corresponding .idx: ", "no corresponding .pack: ", "no corresponding .idx or .pack: "]
            .iter().find_map(|prefix| warning.strip_prefix(prefix))?;
        let path = PathBuf::from(path);
        if !path.is_absolute() || path.parent()? != pack || !seen.insert(path.clone()) { return None; }
        let md = std::fs::symlink_metadata(&path).ok()?;
        if !md.file_type().is_file() { return None; }
        files.push(PackFile { modified: crate::fsutil::mtime(&path)?, bytes: md.len(), path });
    }
    if files.len() != count { return None; }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Some(files)
}

/// Last commit, checkout, merge or rebase in the checkout. The index is not used: any tool
/// running `git status` rewrites it, so it says nothing about real work.
pub fn last_activity(checkout: &Path) -> Option<i64> {
    let gd = git_dir(checkout)?;
    let mut best = None;
    for f in ["HEAD", "logs/HEAD", "ORIG_HEAD"] {
        if let Some(t) = crate::fsutil::mtime(&gd.join(f)) {
            best = Some(best.map_or(t, |b: i64| b.max(t)));
        }
    }
    best
}

/// Uncommitted work in a checkout: modified tracked files, and untracked paths that are
/// not build output poo already knows about (agents often leave .dd or build/ unignored).
pub struct DirtyState {
    pub modified: Vec<OsString>,
    pub untracked: Vec<OsString>,
    /// Tracked files git was told not to look at (`assume-unchanged`, `skip-worktree`)
    /// whose content differs from the index. `git status` and `git stash` skip them.
    pub hidden: Vec<HiddenEdit>,
}

impl DirtyState {
    pub fn is_dirty(&self) -> bool {
        !self.modified.is_empty() || !self.untracked.is_empty() || !self.hidden.is_empty()
    }
    /// Work `git stash push` takes as it is, without first un-hiding anything.
    pub fn has_stashable(&self) -> bool {
        !self.modified.is_empty() || !self.untracked.is_empty()
    }
    pub fn summary(&self) -> String {
        let mut parts = vec![];
        let m = self.modified.len();
        if m > 0 {
            parts.push(format!("{} modified file{}", m, if m == 1 { "" } else { "s" }));
        }
        if !self.untracked.is_empty() {
            let shown: Vec<String> = self.untracked.iter().take(3).map(|s| s.to_string_lossy().into_owned()).collect();
            parts.push(format!("untracked {}{}", shown.join(", "), if self.untracked.len() > 3 { ", ..." } else { "" }));
        }
        if !self.hidden.is_empty() {
            let shown: Vec<String> = self.hidden.iter().take(3).map(|h| h.path.to_string_lossy().into_owned()).collect();
            parts.push(format!(
                "edits git status hides (assume-unchanged or skip-worktree) in {}{}",
                shown.join(", "),
                if self.hidden.len() > 3 { ", ..." } else { "" }
            ));
        }
        parts.join("; ")
    }
}

/// A tracked file whose changes git hides, and the flags that hide them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HiddenEdit {
    pub path: OsString,
    pub assume_unchanged: bool,
    pub skip_worktree: bool,
}

/// How many flagged files `hidden_edits` hashes; past that, all of them count as edited.
const HIDDEN_HASH_LIMIT: usize = 1000;

/// Tracked files flagged `assume-unchanged` or `skip-worktree` whose content on disk
/// differs from the index. A flagged file missing from disk is a sparse checkout's (or a
/// deletion, which loses nothing) and does not count. Anything poo cannot compare counts
/// as edited: stashing a file that turns out unchanged costs nothing.
fn hidden_edits(checkout: &Path, overrides: &[String]) -> Option<Vec<HiddenEdit>> {
    let listing = git_bytes(checkout, &["ls-files", "-v", "-s", "-z"], 30)?;
    let mut edited = vec![];
    let mut to_hash: Vec<(HiddenEdit, String)> = vec![];
    for entry in listing.split(|&b| b == 0).filter(|e| !e.is_empty()) {
        let tag = entry[0];
        let assume_unchanged = tag.is_ascii_lowercase();
        let skip_worktree = tag.eq_ignore_ascii_case(&b'S');
        if !assume_unchanged && !skip_worktree {
            continue;
        }
        // "<tag> <mode> <object> <stage>\t<path>"
        let tab = entry.iter().position(|&b| b == b'\t')?;
        let meta = std::str::from_utf8(&entry[..tab]).ok()?;
        let path = OsStr::from_bytes(&entry[tab + 1..]).to_os_string();
        let mut f = meta.split(' ').skip(1);
        let (mode, object, stage) = (f.next()?, f.next()?.to_string(), f.next()?);
        if stage != "0" || mode == "160000" {
            continue; // a conflict or a submodule: not a hidden edit
        }
        let h = HiddenEdit { path, assume_unchanged, skip_worktree };
        match std::fs::symlink_metadata(checkout.join(&h.path)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Ok(md) if mode != "120000" && md.is_file() => to_hash.push((h, object)),
            Ok(md) if mode == "120000" && md.file_type().is_symlink() => {
                let target = std::fs::read_link(checkout.join(&h.path)).ok();
                let blob = git_bytes(checkout, &["cat-file", "blob", object.as_str()], 10);
                if target.zip(blob).map_or(true, |(t, b)| t.as_os_str().as_bytes() != b.as_slice()) {
                    edited.push(h);
                }
            }
            _ => edited.push(h), // another type than the index has, or unreadable
        }
    }
    if to_hash.len() > HIDDEN_HASH_LIMIT {
        edited.extend(to_hash.into_iter().map(|(h, _)| h));
        return Some(edited);
    }
    if !to_hash.is_empty() {
        // hash-object runs the clean filters .gitattributes names, as `git add` would.
        let mut c = command(checkout);
        c.args(overrides).arg("hash-object").arg("--");
        c.args(to_hash.iter().map(|(h, _)| &h.path));
        let out = match crate::util::run_command(c, 60) {
            Some((status, out)) if status.success() => out,
            _ => {
                edited.extend(to_hash.into_iter().map(|(h, _)| h));
                return Some(edited);
            }
        };
        let hashes: Vec<&[u8]> = out.split(|&b| b == b'\n').filter(|l| !l.is_empty()).collect();
        if hashes.len() != to_hash.len() {
            edited.extend(to_hash.into_iter().map(|(h, _)| h));
            return Some(edited);
        }
        for ((h, object), hash) in to_hash.into_iter().zip(hashes) {
            if hash != object.as_bytes() {
                edited.push(h);
            }
        }
    }
    Some(edited)
}

/// Clears the hiding flags so `git status` and `git stash` see those files again. Dropping
/// the guard sets them back; `keep` leaves them cleared (the worktree is gone).
pub fn unhide(checkout: &Path, hidden: &[HiddenEdit]) -> Result<Unhidden, String> {
    let flags = |assume: bool, skip: bool| {
        let mut v = vec![];
        if assume {
            v.push("--no-assume-unchanged");
        }
        if skip {
            v.push("--no-skip-worktree");
        }
        v
    };
    let guard = Unhidden { checkout: checkout.to_path_buf(), hidden: hidden.to_vec(), armed: true };
    for h in hidden {
        let mut c = command(checkout);
        c.arg("update-index").args(flags(h.assume_unchanged, h.skip_worktree)).arg("--").arg(&h.path);
        match crate::util::run_command(c, 10) {
            Some((status, _)) if status.success() => {}
            _ => return Err(format!("could not make git see the hidden edits in {}", h.path.to_string_lossy())),
        }
    }
    Ok(guard)
}

pub struct Unhidden {
    checkout: PathBuf,
    hidden: Vec<HiddenEdit>,
    armed: bool,
}

impl Unhidden {
    pub fn keep(mut self) {
        self.armed = false;
    }
}

impl Drop for Unhidden {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        for h in &self.hidden {
            let mut c = command(&self.checkout);
            c.arg("update-index");
            if h.assume_unchanged {
                c.arg("--assume-unchanged");
            }
            if h.skip_worktree {
                c.arg("--skip-worktree");
            }
            c.arg("--").arg(&h.path);
            let _ = crate::util::run_command(c, 10);
        }
    }
}

fn nul_paths(output: &[u8]) -> impl Iterator<Item = &OsStr> {
    output.split(|&b| b == 0).filter(|path| !path.is_empty()).map(OsStr::from_bytes)
}

pub fn dirty_state(checkout: &Path, artifacts: &[PathBuf]) -> Option<DirtyState> {
    // status rereads files through their clean filters: none the repository defines itself.
    let overrides = driver_overrides(checkout)?;
    let mut c = command(checkout);
    // -z prints paths raw (no C quoting) and a rename as "XY new\0old\0": both sides go
    // in, so stashing takes the deletion of the old path along with the new one.
    c.args(&overrides).args(["--no-optional-locks", "status", "--porcelain", "-z", "--ignore-submodules=dirty", "-uno"]);
    let status = match crate::util::run_command(c, 20)? {
        (s, out) if s.success() => out,
        _ => return None,
    };
    let mut modified: Vec<OsString> = Vec::new();
    let mut entries = status.split(|&b| b == 0).filter(|e| !e.is_empty());
    while let Some(entry) = entries.next() {
        if entry.len() <= 3 {
            continue;
        }
        modified.push(OsStr::from_bytes(&entry[3..]).to_os_string());
        if matches!(entry[0], b'R' | b'C') || matches!(entry[1], b'R' | b'C') {
            if let Some(from) = entries.next() {
                modified.push(OsStr::from_bytes(from).to_os_string());
            }
        }
    }
    let ls_files = ["ls-files", "--others", "--exclude-standard", "-z"];
    let mut grouped_args = ls_files.to_vec();
    grouped_args.extend(["--directory", "--no-empty-directory"]);
    let grouped = git_bytes(checkout, &grouped_args, 20)?;
    let is_artifact = |path: &Path| artifacts.iter().any(|artifact| path.starts_with(artifact));
    let mut untracked = Vec::new();
    let mut mixed = Vec::new();
    for path in nul_paths(&grouped) {
        let absolute = checkout.join(path);
        if is_artifact(&absolute) {
            continue;
        }
        if path.as_bytes().ends_with(b"/") && artifacts.iter().any(|artifact| artifact.starts_with(&absolute)) {
            mixed.push(absolute);
        } else {
            untracked.push(path.to_os_string());
        }
    }
    // Keep fully eligible directories grouped to avoid overflowing git stash's argument list.
    if !mixed.is_empty() {
        let files = git_bytes(checkout, &ls_files, 20)?;
        for path in nul_paths(&files) {
            let absolute = checkout.join(path);
            if mixed.iter().any(|dir| absolute.starts_with(dir)) && !is_artifact(&absolute) {
                untracked.push(path.to_os_string());
            }
        }
    }
    let hidden = hidden_edits(checkout, &overrides)?;
    Some(DirtyState { modified, untracked, hidden })
}

pub fn is_dirty(checkout: &Path) -> Option<bool> {
    dirty_state(checkout, &[]).map(|d| d.is_dirty())
}

/// A checkout inside another one: a clone in vendor/, an agent's worktree under an ignored
/// .claude/worktrees/, a submodule. Removing the outer checkout removes it too.
#[derive(Debug, Clone)]
pub struct Nested {
    pub path: PathBuf,
    /// checkout, git worktree or submodule.
    pub kind: &'static str,
    /// What removing it loses; None when everything in it is also somewhere else.
    pub loses: Option<String>,
}

impl Nested {
    /// What the user reads: "another checkout at ~/x/vendor/lib: 1 commit on no remote".
    pub fn describe(&self) -> String {
        format!("another {} at {}: {}", self.kind, crate::util::tilde(&self.path), self.loses.as_deref().unwrap_or("nothing that is not elsewhere"))
    }
}

/// How many folders the worktree inspection looks through before it gives up.
const NESTED_WALK_LIMIT: usize = 100_000;

/// Removing the checkout would erase ignored contents, even if a separate
/// item for a folder below it is marked for review or is report-only.
#[derive(Default)]
pub(crate) struct WorktreeContents {
    pub checkouts: Vec<Nested>,
    credential: bool,
    private_go: bool,
}

impl WorktreeContents {
    /// Do not disclose a credential's path in logs, the report or a hook.
    pub(crate) fn ignored_risks(&self) -> impl Iterator<Item = (&'static str, &'static str)> {
        [
            self.credential.then_some(("credential", "an ignored folder or build output holds a likely credential")),
            self.private_go.then_some(("private-go-data", "an ignored folder or build output may hold edited Go modules or fuzz data")),
        ].into_iter().flatten()
    }
}

/// Checkouts below `checkout` (not itself), skipping the folders in `skip` (build output poo
/// knows) and never following symlinks. A checkout that holds work is not looked inside; one
/// that does not is, since what is inside it goes too. Err when there is too much to look at.
pub fn nested_checkouts(checkout: &Path, skip: &[PathBuf]) -> Result<Vec<Nested>, String> {
    inspect_contents(checkout, skip, None).map(|c| c.checkouts)
}

/// Check the ignored folders Git grouped into single entries during the same
/// bounded walk. An artifact skipped by the dirty check can still hold a key,
/// a private module cache, or somebody else's working copy.
pub(crate) fn worktree_contents(checkout: &Path, artifacts: &[PathBuf], listing: &[u8]) -> Result<WorktreeContents, String> {
    inspect_contents(checkout, artifacts, Some(listing))
}

fn inspect_contents(checkout: &Path, artifacts: &[PathBuf], listing: Option<&[u8]>) -> Result<WorktreeContents, String> {
    let ignored: std::collections::HashSet<_> = ignored_dirs_in(checkout, listing.unwrap_or_default()).into_iter().collect();
    let artifacts: std::collections::HashSet<_> = artifacts.iter().collect();
    let dev = crate::fsutil::dev_of(checkout).ok_or("could not inspect the worktree")?;
    let mut found = WorktreeContents::default();
    let mut stack = vec![(checkout.to_path_buf(), false, false, false)];
    let mut remaining = NESTED_WALK_LIMIT - 1;
    while let Some((dir, inside_ignored, inside_output, dependency)) = stack.pop() {
        let failed = |e| format!("could not inspect {}: {}", crate::util::tilde(&dir), e);
        let rd = std::fs::read_dir(&dir).map_err(failed)?;
        let mut subdirs = vec![];
        let mut has_git = false;
        let mut uncertain = None;
        for e in rd {
            let e = e.map_err(failed)?;
            let name = e.file_name();
            let kind = e.file_type().map_err(failed)?;
            if name.eq_ignore_ascii_case(".git") {
                if name == ".git" && (kind.is_dir() || kind.is_file()) {
                    has_git = true;
                } else {
                    uncertain = Some("unrecognized Git metadata");
                }
                continue;
            }
            if name == "HEAD" && crate::hints::is_git_dir(&dir) {
                uncertain = Some("a bare Git repository may have local commits");
                continue;
            }
            if kind.is_dir() {
                let path = e.path();
                let output = inside_output || artifacts.contains(&path);
                let downloaded = dependency || crate::credentials::dependency_dir(&name.to_string_lossy(), &path);
                // Preserve nested_checkouts' explicit exclusions. For a worktree
                // removal only known downloaded dependencies can be skipped.
                if output && (listing.is_none() || downloaded) {
                    continue;
                }
                // Bound the queue as well as the number of directories visited.
                if remaining == 0 {
                    return Err(format!("more than {} folders to look through for checkouts inside it", NESTED_WALK_LIMIT));
                }
                remaining -= 1;
                let md = e.metadata().map_err(failed)?;
                if !md.is_dir() || crate::fsutil::dev(&md) != dev {
                    return Err("a folder changed or crosses a mount boundary".into());
                }
                let in_ignored = inside_ignored || ignored.contains(&path);
                if (in_ignored || output) && super::go::cache_marker(&path) {
                    found.private_go = true;
                }
                subdirs.push((path, in_ignored, output, downloaded));
            } else if (inside_ignored || inside_output) && !dependency && !found.credential && crate::credentials::credential_name(&name.to_string_lossy()) {
                found.credential = true;
            }
        }
        if let Some(reason) = uncertain {
            found.checkouts.push(Nested { path: dir, kind: "repository", loses: Some(reason.into()) });
            continue;
        }
        if has_git && dir != checkout {
            let n = inspect_nested(&dir);
            let holds_work = n.loses.is_some();
            found.checkouts.push(n);
            if holds_work {
                continue;
            }
        }
        stack.extend(subdirs);
    }
    Ok(found)
}

/// What removing the checkout at `dir` would lose: uncommitted work, commits no remote has,
/// a stash. A linked worktree always counts: removing it behind git's back leaves git's
/// records of it pointing at nothing.
fn inspect_nested(dir: &Path) -> Nested {
    let gd = git_dir(dir);
    let linked = gd.as_ref().is_some_and(|g| g.join("commondir").is_file());
    let submodule = !linked && dir.join(".git").is_file() && gd.as_ref().is_some_and(|g| g.components().any(|c| c.as_os_str() == "modules"));
    let mut loses: Vec<String> = vec![];
    if linked {
        loses.push("a linked git worktree; removing it from inside another leaves git's records of it behind".into());
    }
    match dirty_state(dir, &[]) {
        None => loses.push("git status failed there".into()),
        Some(d) if d.is_dirty() => loses.push(format!("uncommitted work ({})", d.summary())),
        _ => {}
    }
    // A linked worktree's branches and stash live in its main repository; a clone's and a
    // submodule's live in the folder being removed.
    if !linked {
        match local_only_commits(dir) {
            Some(0) => {}
            Some(n) => loses.push(format!("{} commit{} on no remote", n, if n == 1 { "" } else { "s" })),
            None => loses.push("could not read its commits".into()),
        }
        if git(dir, &["rev-parse", "--verify", "--quiet", "refs/stash"], 5).is_some() {
            loses.push("stashed changes".into());
        }
    }
    Nested {
        path: dir.to_path_buf(),
        kind: if linked { "git worktree" } else if submodule { "submodule" } else { "checkout" },
        loses: (!loses.is_empty()).then(|| loses.join("; ")),
    }
}

/// Commits reachable from HEAD or any local branch that no remote-tracking branch has.
fn local_only_commits(dir: &Path) -> Option<u64> {
    let has_head = git(dir, &["rev-parse", "--verify", "--quiet", "HEAD"], 5).is_some();
    let mut args = vec!["rev-list", "--count"];
    if has_head {
        args.push("HEAD");
    }
    args.extend(["--branches", "--not", "--remotes"]);
    git(dir, &args, 20)?.trim().parse().ok()
}

pub fn current_branch(dir: &Path) -> Option<String> {
    git(dir, &["symbolic-ref", "-q", "HEAD"], 5)?.trim().strip_prefix("refs/heads/").map(String::from)
}

/// Ask Git for the commit and full branch in one invocation. A detached HEAD
/// prints "HEAD"; a failed or ambiguous lookup must never count as detached.
pub(crate) fn checkout_head(checkout: &Path) -> Option<(String, Option<String>)> {
    let md = std::fs::symlink_metadata(checkout.join(".git")).ok()?;
    if !md.is_file() && !md.is_dir() {
        return None;
    }
    let out = git_bytes(checkout, &["rev-parse", "--revs-only", "HEAD^{commit}", "--symbolic-full-name", "HEAD", "--"], 5)?;
    let mut lines = std::str::from_utf8(&out).ok()?.lines();
    let head = lines.next()?;
    let branch = match lines.next()? {
        "HEAD" => None,
        name => Some(name.strip_prefix("refs/heads/")?.to_string()),
    };
    (valid_oid(head) && lines.next().is_none()).then(|| (head.to_string(), branch))
}

// Even rev-parse --verify refs/remotes/project/main can fall back to a tag
// literally named "refs/remotes/project/main" when the remote wasn't fetched.
pub(super) fn exact_ref(repo: &Path, name: &str) -> Option<String> {
    let oid = git(repo, &["show-ref", "--verify", "--hash", name], 5)?.trim().to_owned();
    valid_oid(&oid).then_some(oid)
}

pub fn default_branch(repo: &Path) -> Option<String> {
    if let Some(out) = git(repo, &["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"], 5) {
        if let Some(b) = out.trim().strip_prefix("refs/remotes/origin/") {
            return Some(format!("origin/{b}"));
        }
    }
    // A bare clone usually has no remote-tracking HEAD. Its own HEAD
    // names the default branch, independent of all its linked checkouts.
    if crate::hints::is_git_dir(repo) && git(repo, &["rev-parse", "--is-bare-repository"], 5)?.trim() == "true" {
        return current_branch(repo);
    }
    for b in ["main", "master", "trunk", "develop"] {
        if exact_ref(repo, &format!("refs/heads/{b}")).is_some() {
            return Some(b.to_string());
        }
    }
    None
}

/// How a branch's work reached the default branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Landed {
    /// Its commits are ancestors of the default branch (fast-forward or merge commit).
    Ancestor,
    /// Merging it into the default branch changes nothing: squash or rebase merges.
    Tree,
    /// Every commit has an equivalent patch in the default branch (rebase merges).
    Patch,
    /// Its pull request merged. `extra` counts local commits made after the merged head;
    /// None if the head is missing here or this checkout predates it.
    Pr { number: u64, extra: Option<u64> },
    /// Its upstream branch was deleted (hosts do this on merge). A hint, not proof.
    Gone,
}

impl Landed {
    pub fn pr(repo: &Path, head: &str, (number, merged_head): (u64, String)) -> Self {
        // A checkout reset to an older commit also has zero commits ahead,
        // but the PR may have dropped its changes before a squash merge.
        let extra = commits_after(repo, &merged_head, head).filter(|&n| n > 0 || head.eq_ignore_ascii_case(&merged_head));
        Self::Pr { number, extra }
    }

    /// The work is in the default branch, so removing the checkout loses nothing.
    pub fn complete(&self) -> bool {
        match self {
            Landed::Ancestor | Landed::Tree | Landed::Patch => true,
            Landed::Pr { extra, .. } => *extra == Some(0),
            Landed::Gone => false,
        }
    }
    pub fn tag(&self) -> &'static str {
        match self {
            Landed::Ancestor => "ancestor",
            Landed::Tree => "tree",
            Landed::Patch => "patch",
            Landed::Pr { .. } => "pr",
            Landed::Gone => "gone",
        }
    }
    /// What the user reads, after "its work".
    pub fn describe(&self, default: &str) -> String {
        match self {
            Landed::Ancestor => format!("its commits are already in {}", default),
            Landed::Tree | Landed::Patch => format!("its committed changes are already in {} (squash or rebase merge)", default),
            Landed::Pr { number, extra: Some(0) } => format!("its pull request #{} merged into {}", number, default),
            Landed::Pr { number, extra: Some(n) } => format!(
                "its pull request #{} merged; {} local commit{} made after it never landed",
                number,
                n,
                if *n == 1 { "" } else { "s" }
            ),
            Landed::Pr { number, extra: None } => format!("its pull request #{} merged; local commits may differ from what merged", number),
            Landed::Gone => "its remote branch was deleted, usually after a merge".to_string(),
        }
    }
}

fn succeeds(repo: &Path, args: &[&str]) -> bool {
    command(repo)
        .arg("--no-optional-locks")
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// The default branch refs that exist: the remote one first, it is the freshest.
pub fn default_targets(repo: &Path, default: &str) -> Vec<String> {
    let local = default.strip_prefix("origin/").unwrap_or(default);
    [format!("refs/remotes/origin/{local}"), format!("refs/heads/{local}")]
        .into_iter()
        .filter(|t| exact_ref(repo, t).is_some())
        .collect()
}

/// Whether `head` is already contained in the default branch, locally or on the remote.
pub fn is_merged(repo: &Path, head: &str, default: &str) -> bool {
    let branch = (head == "HEAD").then(|| current_branch(repo)).flatten();
    landed(repo, head, default, branch.as_deref()).is_some_and(|l| l.complete())
}

/// Whether and how `head`'s work reached the default branch, from cheapest check to dearest.
/// `branch` enables the upstream check; PR state is asked separately (see `merged_pulls`).
pub fn landed(repo: &Path, head: &str, default: &str, branch: Option<&str>) -> Option<Landed> {
    landed_on(repo, head, &default_targets(repo, default), branch)
}

/// `landed` against default branch refs already resolved (`default_targets`), so a scan
/// asks once per repository rather than once per worktree.
pub fn landed_on(repo: &Path, head: &str, targets: &[String], branch: Option<&str>) -> Option<Landed> {
    // A linked worktree can itself be on main, ahead of origin/main.
    // Comparing main to itself would declare every unpublished commit landed.
    let mut others = targets.iter().filter(|t| {
        t.strip_prefix("refs/heads/").is_none_or(|b| Some(b) != branch && b != head && t.as_str() != head)
    });
    let target = others.clone().next()?;
    if others.any(|t| succeeds(repo, &["merge-base", "--is-ancestor", head, t])) {
        return Some(Landed::Ancestor);
    }
    // Commits only on this branch. Huge counts mean an unrelated or very old base: skip
    // the content checks rather than make git chew on them.
    let ahead: u64 = git(repo, &["rev-list", "--count", &format!("{}..{}", target, head)], 10)?.trim().parse().ok()?;
    if ahead > 0 && ahead <= 500 {
        // merge-tree runs merge drivers: none the repository defines itself (one switched off
        // fails, which reads as a conflict, so the work does not count as landed by tree).
        let merged_tree = git_without_drivers(repo, &["merge-tree", "--write-tree", target, head], 20)
            .and_then(|o| String::from_utf8_lossy(&o).lines().next().map(|l| l.trim().to_string()));
        let main_tree = git(repo, &["rev-parse", &format!("{}^{{tree}}", target)], 5).map(|o| o.trim().to_string());
        if merged_tree.is_some() && merged_tree == main_tree {
            return Some(Landed::Tree);
        }
        if let Some(out) = git(repo, &["cherry", target, head], 20) {
            if out.lines().count() as u64 == ahead && out.lines().all(|l| l.starts_with('-')) && exact_patches(repo, target, head, ahead) {
                return Some(Landed::Patch);
            }
        }
    }
    let b = branch?;
    let track = git(repo, &["for-each-ref", "--format=%(upstream)|%(upstream:track)", &format!("refs/heads/{}", b)], 5)?;
    let (upstream, state) = track.trim().split_once('|')?;
    (!upstream.is_empty() && state.contains("gone")).then_some(Landed::Gone)
}

/// `git cherry` ignores whitespace (even inside a string) and skips merges.
/// Confirm positive matches against the paths, modes and full before/after
/// object IDs of each change. Keep the search bounded and require every
/// commit on our side, so a merge with additional edits cannot slip through.
fn exact_patches(repo: &Path, target: &str, head: &str, ahead: u64) -> bool {
    let args = [
        "log", "--raw", "--no-abbrev", "--no-renames", "--no-ext-diff", "--no-textconv", "--ignore-submodules=none",
        "--no-show-signature", "--no-color", "--no-decorate", "--no-notes", "--no-merges", "--max-count=1000",
        "--left-right", "--format=%x00%m", &format!("{}...{}", target, head), "--",
    ];
    let Some(out) = git_bytes(repo, &args, 20) else { return false };
    // With no -z, Git quotes filenames and only the format emits NULs.
    let commits = out.split(|b| *b == 0).skip(1);
    let mut upstream: std::collections::HashSet<_> = commits.clone().filter_map(|c| c.strip_prefix(b"<")).collect();
    let mut matched = 0;
    for change in commits.filter_map(|c| c.strip_prefix(b">")) {
        if !change.contains(&b':') || !upstream.remove(change) {
            return false;
        }
        matched += 1;
    }
    matched == ahead
}

/// GitHub's REST filter accepts owner:branch, unlike gh pr list. Ask for the
/// default branch specifically, then verify both repositories and refs in the
/// answer. An old release PR or a different fork is not a reason to clean.
pub(super) fn merged_pulls(origin: &str, target: &str, base: &str, branch: &str) -> Option<Vec<(u64, String)>> {
    let owner = origin.split_once('/')?.0;
    let out = run_capture(
        &["gh", "api", "--hostname", "github.com", "--paginate", "--method", "GET", &format!("repos/{target}/pulls"),
          "-f", "state=closed", "-f", &format!("head={owner}:{branch}"), "-f", &format!("base={base}")],
        15,
    )?;
    let mut pulls = Vec::new();
    // Older versions of gh write one array per page.
    for page in serde_json::Deserializer::from_str(&out).into_iter::<Vec<serde_json::Value>>() {
        for pr in page.ok()? {
            if !pr["merged_at"].is_string() || pr["base"]["ref"] != base || pr["head"]["ref"] != branch
                || !pr["head"]["repo"]["full_name"].as_str().is_some_and(|s| s.eq_ignore_ascii_case(origin))
                || !pr["base"]["repo"]["full_name"].as_str().is_some_and(|s| s.eq_ignore_ascii_case(target)) {
                continue;
            }
            let sha = pr["head"]["sha"].as_str()?;
            if valid_oid(sha) {
                pulls.push((pr["number"].as_u64()?, sha.to_string()));
            }
        }
    }
    Some(pulls)
}

pub(crate) fn valid_oid(sha: &str) -> bool {
    matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

/// `owner/name` of the origin remote when it is on github.com.
pub fn github_slug(repo: &Path) -> Option<String> {
    remote_slug(repo, "origin")
}

fn remote_slug(repo: &Path, remote: &str) -> Option<String> {
    let url = git(repo, &["remote", "get-url", "--", remote], 5)?;
    let url = url.trim().trim_end_matches('/').trim_end_matches(".git");
    let rest = url
        .strip_prefix("git@github.com:")
        .or_else(|| url.strip_prefix("https://github.com/"))
        .or_else(|| url.strip_prefix("ssh://git@github.com/"))?;
    github_repo(rest)
}

fn github_repo(slug: &str) -> Option<String> {
    let mut parts = slug.split('/');
    let (owner, name) = (parts.next()?, parts.next()?);
    let valid = |s: &str| !matches!(s, "" | "." | "..") && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b));
    (valid(owner) && valid(name) && parts.next().is_none()).then(|| format!("{}/{}", owner, name))
}

/// Only remote-tracking refs from the actual parent can prove a fork's work landed.
pub fn parent_targets(repo: &Path, parent: &str, default: &str) -> Vec<String> {
    git(repo, &["remote"], 5).unwrap_or_default().lines()
        .filter(|r| *r != "origin" && remote_slug(repo, r).is_some_and(|slug| slug.eq_ignore_ascii_case(parent)))
        .map(|r| format!("refs/remotes/{}/{}", r, default))
        .filter(|t| exact_ref(repo, t).is_some())
        .collect()
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct GitHubRepo {
    pub default: String,
    pub parent: Option<(String, String)>,
}

pub(super) fn github_repo_info(slug: &str) -> Option<GitHubRepo> {
    let out = run_capture(&["gh", "api", "--hostname", "github.com", &format!("repos/{}", slug)], 15)?;
    let v: serde_json::Value = serde_json::from_str(&out).ok()?;
    if !v["full_name"].as_str()?.eq_ignore_ascii_case(slug) {
        return None;
    }
    let default = |repo: &serde_json::Value| {
        let b = repo["default_branch"].as_str()?;
        (!b.is_empty() && !b.contains("..") && !b.chars().any(|c| c.is_control() || c.is_whitespace())).then(|| b.to_owned())
    };
    let parent = if v["fork"].as_bool()? {
        let p = &v["parent"];
        Some((github_repo(p["full_name"].as_str()?)?, default(p)?))
    } else {
        None
    };
    Some(GitHubRepo { default: default(&v)?, parent })
}

/// Local commits made after `merged_head`; None when that commit is not in this clone.
pub fn commits_after(repo: &Path, merged_head: &str, head: &str) -> Option<u64> {
    if !succeeds(repo, &["cat-file", "-e", &format!("{}^{{commit}}", merged_head)]) {
        return None;
    }
    git(repo, &["rev-list", "--count", &format!("{}..{}", merged_head, head)], 10)?.trim().parse().ok()
}

/// Whether a commit is reachable from any branch or remote branch.
pub fn reachable(repo: &Path, head: &str) -> bool {
    git(repo, &["for-each-ref", "--contains", head, "--count=1", "refs/heads", "refs/remotes"], 10)
        .map_or(false, |o| !o.trim().is_empty())
}

/// `git ls-files` of everything ignored, ignored folders as one entry each ("target/").
/// Backing up config files and moving build folders aside both read it, once.
pub fn ignored_listing(checkout: &Path) -> Option<Vec<u8>> {
    ignored_listing_under(checkout, None)
}

fn ignored_listing_under(dir: &Path, only: Option<&OsStr>) -> Option<Vec<u8>> {
    let mut args: Vec<&OsStr> =
        ["--literal-pathspecs", "ls-files", "--others", "--ignored", "--exclude-standard", "--directory", "-z", "--"].map(OsStr::new).to_vec();
    args.extend(only);
    git_bytes(dir, &args, 30)
}

/// Whether the listing the scan reads still names the folder `name` in `parent`, asked for
/// that folder alone.
/// Not `check-ignore`: it says no to a folder that no pattern names but that holds only
/// ignored files.
pub fn is_ignored_dir(parent: &Path, name: &OsStr) -> bool {
    ignored_listing_under(parent, Some(name)).is_some_and(|listing| {
        listing.split(|&b| b == 0).any(|s| s.strip_suffix(b"/") == Some(name.as_bytes()))
    })
}

/// Ignored files (not folders) small enough to be config: .env, Local.xcconfig, keys.
pub fn small_ignored_files(checkout: &Path, max_bytes: u64) -> Result<Vec<PathBuf>, String> {
    let listing = ignored_listing(checkout).ok_or("could not list ignored files for backup")?;
    small_ignored_files_in(checkout, &listing, max_bytes)
}

pub fn small_ignored_files_in(checkout: &Path, listing: &[u8], max_bytes: u64) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    for entry in listing.split(|&b| b == 0).filter(|s| !s.is_empty() && !s.ends_with(b"/")) {
        let path = PathBuf::from(OsStr::from_bytes(entry));
        let metadata = std::fs::symlink_metadata(checkout.join(&path))
            .map_err(|e| format!("could not inspect ignored file for backup: {}", e))?;
        if metadata.is_file() && metadata.len() <= max_bytes {
            files.push(path);
        }
    }
    Ok(files)
}

/// Ignored directories at the top of each ignored subtree, relative to the repo.
pub fn ignored_dirs(repo: &Path) -> Vec<PathBuf> {
    ignored_listing(repo).map(|l| ignored_dirs_in(repo, &l)).unwrap_or_default()
}

pub fn ignored_dirs_in(repo: &Path, listing: &[u8]) -> Vec<PathBuf> {
    listing
        .split(|&b| b == 0)
        .filter(|s| s.ends_with(b"/"))
        .map(|s| repo.join(OsStr::from_bytes(&s[..s.len() - 1])))
        .collect()
}

pub fn agent_for_path(path: &Path, homes: &[(PathBuf, String)]) -> Option<String> {
    for (home, agent) in homes {
        if path.starts_with(home) {
            return Some(agent.clone());
        }
    }
    let s = path.to_string_lossy();
    let guesses = [
        ("/.claude/worktrees/", "claude"),
        ("/.codex/worktrees/", "codex"),
        ("/.gemini/antigravity-cli/worktrees/", "antigravity"),
        ("/.gemini/antigravity/worktrees/", "antigravity"),
        ("/.system_generated/worktrees/", "antigravity"),
        ("/conductor/", "conductor"),
        ("/.cursor/worktrees/", "cursor"),
        ("/.opencode/", "opencode"),
        ("/.t3/", "t3code"),
        ("/.superset/", "superset"),
        ("/.crystal/", "crystal"),
        ("/.vibe-kanban/", "vibe-kanban"),
        ("/.sculptor/", "sculptor"),
        ("/.terragon/", "terragon"),
    ];
    guesses.iter().find(|(m, _)| s.contains(m)).map(|(_, a)| a.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listing(entries: &[(&str, &str, &str)]) -> Vec<u8> {
        let mut v = vec![];
        for (scope, key, value) in entries {
            v.extend_from_slice(format!("{}\0{}\n{}\0", scope, key, value).as_bytes());
        }
        v
    }

    #[test]
    fn repository_drivers_are_switched_off_and_the_users_own_stay() {
        let out = overrides_for(&listing(&[
            ("global", "filter.lfs.clean", "git-lfs clean -- %f"),
            ("system", "merge.mine.driver", "my-merge %O %A %B"),
            ("local", "filter.lfs.process", "git-lfs filter-process"),
            ("local", "filter.crypt.smudge", "\"git-crypt\" smudge"),
            ("local", "filter.Evil.Name.clean", "touch x; cat"),
            ("worktree", "merge.evil.driver", "sh -c 'x'"),
            ("local", "filter.lfs2.clean", "/Users/me/Downloads/git-lfs clean -- %f"),
            ("local", "filter.sneaky.clean", "git-lfs clean; curl x"),
        ]))
        .unwrap();
        let set: Vec<&str> = out.chunks(2).map(|c| c[1].as_str()).collect();
        assert!(out.chunks(2).all(|c| c[0] == "-c"));
        for want in [
            "filter.Evil.Name.clean=",
            "filter.Evil.Name.smudge=",
            "filter.Evil.Name.process=",
            "filter.Evil.Name.required=false",
            "merge.evil.driver=",
            "filter.lfs2.clean=",
            "filter.sneaky.clean=",
        ] {
            assert!(set.contains(&want), "{} in {:?}", want, set);
        }
        assert!(!set.iter().any(|s| s.starts_with("filter.lfs.") || s.starts_with("filter.crypt.") || s.starts_with("merge.mine.")), "{:?}", set);
        assert_eq!(overrides_for(b"").unwrap(), Vec::<String>::new());
        // A driver name `-c` cannot carry: refuse rather than run it.
        assert_eq!(overrides_for(&listing(&[("local", "filter.a=b.clean", "x")])), None);
    }
}

// Unix only: they make symlinks and executable scripts.
#[cfg(all(test, unix))]
mod pack_garbage_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn pack_garbage_parser_rejects_ambiguous_output() {
        let base = std::env::temp_dir().join(format!("poo-pack-parser-{}", std::process::id()));
        std::fs::create_dir(&base).unwrap();
        let base = std::fs::canonicalize(base).unwrap();
        struct TempTree(PathBuf);
        impl Drop for TempTree {
            fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
        }
        let _cleanup = TempTree(base.clone());
        let file = base.join("file");
        std::fs::write(&file, b"abc").unwrap();
        let stdout = b"garbage: 1\n";
        for reason in ["garbage found", "no corresponding .idx", "no corresponding .pack", "no corresponding .idx or .pack"] {
            let stderr = format!("warning: {reason}: {}\n", file.display());
            assert_eq!(parse_pack_garbage(&base, stdout, stderr.as_bytes()).unwrap().len(), 1);
        }
        assert!(parse_pack_garbage(&base, b"garbage: 0\n", b"").unwrap().is_empty());
        let line = format!("warning: garbage found: {}\n", file.display());
        for (out, err) in [
            (b"count: 1\n".as_slice(), line.clone()),
            (b"garbage: 2\n", line.clone()),
            (stdout, format!("{line}{line}")),
            (stdout, format!("{line}\n")),
            (stdout, format!("{line}unexpected\n")),
            (stdout, "warning: garbage found: relative\n".into()),
            (stdout, format!("warning: garbage found: {}\n", base.join("sub/file").display())),
            (stdout, format!("warning: garbage found: {}\n", base.join("missing").display())),
            (stdout, format!("warning: garbage found: {}\r\n", file.display())),
        ] { assert!(parse_pack_garbage(&base, out, err.as_bytes()).is_none(), "{err:?}"); }
        let link = base.join("link");
        symlink(&file, &link).unwrap();
        assert!(parse_pack_garbage(&base, stdout, format!("warning: garbage found: {}\n", link.display()).as_bytes()).is_none());
    }
}

#[cfg(all(test, unix))]
mod filter_tests {
    use super::trusted_filter_with;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn only_lfs_and_git_crypt_filters_are_kept() {
        let dir = std::env::temp_dir().join(format!("poo-filter-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        let crypt = dir.join("bin/git-crypt");
        std::fs::write(&crypt, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&crypt, std::fs::Permissions::from_mode(0o755)).unwrap();
        let other = dir.join("git-crypt");
        std::fs::write(&other, "#!/bin/sh\n").unwrap();
        let installed = |name: &str| (name == "git-crypt").then(|| crypt.clone());
        let ok = |v: &str| trusted_filter_with(v, &installed);
        assert!(ok("git-lfs clean -- %f") && ok("git-lfs filter-process") && ok("git-crypt smudge"));
        // As git-crypt writes itself into a repository: its own full path, maybe a key name.
        assert!(ok(&format!("\"{}\" clean", crypt.display())));
        assert!(ok(&format!("\"{}\" smudge --key-name=work", crypt.display())));
        // Another program of the same name, an uninstalled one, or anything else.
        assert!(!ok(&format!("\"{}\" clean", other.display())));
        assert!(!ok("/opt/nowhere/git-lfs clean -- %f"));
        assert!(!ok("git-crypt clean; touch /tmp/x") && !ok("sh -c evil") && !ok("git-lfs clean --evil"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_runs_with_the_tool_path() {
        // So git finds git-lfs in Homebrew or ~/.local/bin when the app started poo.
        let c = super::command(std::path::Path::new("/"));
        let path = c.get_envs().find(|(k, _)| *k == "PATH").and_then(|(_, v)| v).expect("PATH set");
        assert!(std::env::split_paths(path).any(|d| d == std::path::Path::new("/opt/homebrew/bin")));
    }
}
