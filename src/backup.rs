//! Everything poo saves before cleaning: copies of small ignored files, stashes of
//! uncommitted work and rescue branches. Each is recorded so people can list, restore
//! and prune them later.

use crate::config::state_dir;
use crate::util::{now, short_hash, tilde};
use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Backup {
    pub id: String,
    pub at: i64,
    /// files | stash | branch
    pub kind: String,
    pub label: String,
    /// The folder the backup came from.
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
    /// Where copied files live (files kind).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Repository holding the stash or branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// Branch name, or the stash message used to find the stash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub r#ref: Option<String>,
    #[serde(default)]
    pub files: u64,
    #[serde(default)]
    pub bytes: u64,
    /// Filled in when listing.
    #[serde(default)]
    pub exists: bool,
    /// The commit the worktree had checked out when poo removed it. Every backup from one
    /// removal carries it and shares `at`, `item` and `source`: `recover` finds the set by them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// The branch it had checked out; none when detached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// The stash commit itself (stash kind), which stays valid as other stashes come and go.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stash_oid: Option<String>,
}

pub fn dir() -> PathBuf {
    state_dir().join("backups")
}

/// Creates a new, empty dated folder for one backup: backups/2026-11-15/194407-label.
/// Two worktrees with the same name cleaned in the same second get -2, -3... so one
/// backup never lands in (or fails on) another's folder.
pub fn new_folder(label: &str) -> std::io::Result<PathBuf> {
    let stamp = crate::util::iso8601(now());
    let (date, time) = stamp.split_once('T').unwrap_or((&stamp, ""));
    let time: String = time.chars().filter(|c| c.is_ascii_digit()).collect();
    let safe: String = label.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '-' }).collect();
    let parent = dir().join(date);
    std::fs::create_dir_all(&parent)?;
    // Backups hold copies of .env and other secrets: only the user may look inside.
    // (Windows never backs up: it never cleans.)
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir(), std::fs::Permissions::from_mode(0o700))?;
    }
    let base = format!("{}-{}", time, safe);
    for n in 1u32.. {
        let path = if n == 1 { parent.join(&base) } else { parent.join(format!("{}-{}", base, n)) };
        match std::fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 100 => continue,
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

/// Applies the age limit and the size budget from config. Stashes and branches are only
/// pruned by age, and only when `auto_prune_git` is on.
pub fn enforce(cfg: &crate::config::BackupConfig, actor: &str) -> PruneResult {
    enforce_keeping(cfg, i64::MAX, actor)
}

/// `enforce`, but the size budget never drops a file backup made at or after `since` (the
/// ones the clean that just ran made: it reported them as kept).
pub fn enforce_keeping(cfg: &crate::config::BackupConfig, since: i64, actor: &str) -> PruneResult {
    let mut res = PruneResult { pruned: vec![], failed: vec![], freed_bytes: 0, dry_run: false };
    if cfg.auto_prune_days > 0 {
        let r = prune(&[], Some(cfg.auto_prune_days), !cfg.auto_prune_git, false, actor, &format!("backup older than backup.auto_prune_days ({})", cfg.auto_prune_days));
        res.pruned.extend(r.pruned);
        res.failed.extend(r.failed);
        res.freed_bytes += r.freed_bytes;
    }
    if cfg.max_backup_bytes > 0 {
        let mut files: Vec<Backup> = read_all().into_iter().filter(|b| b.kind == "files").collect();
        files.sort_by_key(|b| b.at);
        let mut total: u64 = files.iter().map(|b| b.bytes).sum();
        let mut drop = vec![];
        for b in &files {
            if total <= cfg.max_backup_bytes || b.at >= since {
                break;
            }
            total -= b.bytes;
            drop.push(b.id.clone());
        }
        if !drop.is_empty() {
            let why = format!("oldest backup, over backup.max_backup_bytes ({})", crate::util::bytes(cfg.max_backup_bytes));
            let r = prune(&drop, None, true, false, actor, &why);
            res.pruned.extend(r.pruned);
            res.failed.extend(r.failed);
            res.freed_bytes += r.freed_bytes;
        }
    }
    res
}

pub fn total_bytes(list: &[Backup]) -> u64 {
    list.iter().map(|b| b.bytes).sum()
}

fn index_path() -> PathBuf {
    dir().join("index.jsonl")
}

pub fn record(mut b: Backup) -> Result<Backup> {
    if b.id.is_empty() {
        // The folder too: two backups of one worktree in the same second differ only there.
        b.id = short_hash(&format!("{}|{}|{}|{:?}|{:?}", b.kind, b.source, b.at, b.r#ref, b.path));
    }
    std::fs::create_dir_all(dir())?;
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(index_path())?;
    let mut line = serde_json::to_vec(&b)?;
    line.push(b'\n');
    f.write_all(&line)?;
    Ok(b)
}

fn read_all() -> Vec<Backup> {
    std::fs::read_to_string(index_path())
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

fn write_all(list: &[Backup]) -> Result<()> {
    std::fs::create_dir_all(dir())?;
    let mut text = String::new();
    for b in list {
        text.push_str(&serde_json::to_string(b)?);
        text.push('\n');
    }
    crate::util::replace_file(&index_path(), text)?;
    Ok(())
}

fn git(dir: &str, args: &[&str]) -> Option<String> {
    let out = crate::providers::git::command(Path::new(dir)).args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).to_string())
}

/// `stash@{n}` currently holding the stash with this message.
fn find_stash(repo: &str, message: &str) -> Option<String> {
    let out = git(repo, &["stash", "list", "--format=%gd%x00%gs"])?;
    out.lines().find_map(|l| {
        let (r, subject) = l.split_once('\0')?;
        subject.ends_with(message).then(|| r.to_string())
    })
}

fn exists(b: &Backup) -> bool {
    match b.kind.as_str() {
        "files" => b.path.as_deref().map_or(false, |p| Path::new(p).exists()),
        "stash" => match (&b.repo, &b.r#ref) {
            (Some(repo), Some(msg)) => find_stash(repo, msg).is_some(),
            _ => false,
        },
        "branch" => match (&b.repo, &b.r#ref) {
            (Some(repo), Some(br)) => git(repo, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{}", br)]).is_some(),
            _ => false,
        },
        _ => false,
    }
}

/// All recorded backups that still exist, newest first.
pub fn list() -> Vec<Backup> {
    let mut v: Vec<Backup> = read_all()
        .into_iter()
        .map(|mut b| {
            b.exists = exists(&b);
            b
        })
        .filter(|b| b.exists)
        .collect();
    v.sort_by(|a, b| b.at.cmp(&a.at));
    v
}

fn remove(b: &Backup) -> Result<()> {
    match b.kind.as_str() {
        "files" => {
            let p = b.path.as_deref().ok_or_else(|| anyhow!("backup has no path"))?;
            let p = Path::new(p);
            if !p.starts_with(dir()) {
                bail!("refusing to delete {} outside poo's backups folder", tilde(p));
            }
            std::fs::remove_dir_all(p)?;
            if let Some(parent) = p.parent() {
                let _ = std::fs::remove_dir(parent); // empty date folder
            }
        }
        "stash" => {
            let (repo, msg) = (b.repo.as_deref().unwrap_or(""), b.r#ref.as_deref().unwrap_or(""));
            let r = find_stash(repo, msg).ok_or_else(|| anyhow!("stash not found"))?;
            git(repo, &["stash", "drop", &r]).ok_or_else(|| anyhow!("git stash drop {} failed", r))?;
        }
        "branch" => {
            let (repo, br) = (b.repo.as_deref().unwrap_or(""), b.r#ref.as_deref().unwrap_or(""));
            if !br.starts_with("poo/") {
                bail!("refusing to delete branch {} not created by poo", br);
            }
            git(repo, &["branch", "-D", br]).ok_or_else(|| anyhow!("git branch -D {} failed", br))?;
        }
        k => bail!("unknown backup kind {}", k),
    }
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct PruneResult {
    pub pruned: Vec<String>,
    pub failed: Vec<(String, String)>,
    pub freed_bytes: u64,
    pub dry_run: bool,
}

/// Prunes backups by id, or every backup older than `older_than_days` (files kind only when
/// `files_only`, which automatic pruning uses so stashes and branches stay until a person acts).
/// The history keeps who pruned each one, why, and its record: a dropped stash's commit can
/// still be applied until git collects it.
pub fn prune(ids: &[String], older_than_days: Option<u32>, files_only: bool, dry_run: bool, actor: &str, why: &str) -> PruneResult {
    let dry_run = dry_run || crate::clean::read_only();
    let all = read_all();
    let cutoff = older_than_days.map(|d| now() - d as i64 * 86400);
    let selected = |b: &Backup| {
        (ids.contains(&b.id) || cutoff.map_or(false, |c| b.at < c)) && (!files_only || b.kind == "files")
    };
    let mut res = PruneResult { pruned: vec![], failed: vec![], freed_bytes: 0, dry_run };
    let mut keep = vec![];
    for b in all {
        if !selected(&b) {
            keep.push(b);
            continue;
        }
        if dry_run {
            res.pruned.push(b.id.clone());
            res.freed_bytes += b.bytes;
            keep.push(b);
            continue;
        }
        match remove(&b) {
            Ok(()) => {
                let _ = crate::clean::append_history(&serde_json::json!({
                    "at": now(), "version": crate::VERSION, "actor": actor, "status": "pruned", "reason": why,
                    "id": b.id, "path": b.source, "name": b.label, "bytes": 0, "backup": b,
                }));
                res.pruned.push(b.id.clone());
                res.freed_bytes += b.bytes;
            }
            Err(e) if !exists(&b) => {
                // Already gone: drop the record.
                let _ = e;
                res.pruned.push(b.id.clone());
            }
            Err(e) => {
                res.failed.push((b.id.clone(), e.to_string()));
                keep.push(b);
            }
        }
    }
    if !dry_run {
        let _ = write_all(&keep);
    }
    res
}

/// Copies a files backup back into its source folder, or into `to` (an existing folder, such
/// as the worktree recreated elsewhere), without overwriting anything.
pub fn restore(id: &str, to: Option<&Path>) -> Result<(String, u64)> {
    let b = read_all().into_iter().find(|b| b.id == id).ok_or_else(|| anyhow!("no backup `{}`", id))?;
    if to.is_some() && b.kind != "files" {
        bail!("--to only applies to file backups; backup `{}` is a {}", id, b.kind);
    }
    match b.kind.as_str() {
        "files" => {
            let from = PathBuf::from(b.path.clone().ok_or_else(|| anyhow!("backup has no path"))?);
            let to = match to {
                Some(t) if !t.is_dir() => bail!("{} is not a folder; create it (git worktree add) first", tilde(t)),
                Some(t) => t.to_path_buf(),
                None => PathBuf::from(&b.source),
            };
            if !to.is_dir() {
                bail!(
                    "{} no longer exists; the files are in {}. Recreate the worktree (git worktree add) and run poo backups restore {} --to <its folder>, or copy them from there",
                    tilde(&to),
                    tilde(&from),
                    id
                );
            }
            let mut n = 0;
            let mut through_links = vec![];
            for f in walk(&from) {
                let rel = f.strip_prefix(&from)?;
                let dest = to.join(rel);
                // Never write through a link (even a dangling one) out of the folder.
                let mut at = to.clone();
                let linked = rel.components().any(|c| {
                    at.push(c);
                    std::fs::symlink_metadata(&at).is_ok_and(|m| m.file_type().is_symlink())
                });
                if linked {
                    through_links.push(rel.to_path_buf());
                    continue;
                }
                if std::fs::symlink_metadata(&dest).is_ok() {
                    continue;
                }
                std::fs::create_dir_all(dest.parent().unwrap())?;
                std::fs::copy(&f, &dest)?;
                n += 1;
            }
            let mut msg = format!("restored {} into {}", crate::util::plural(n, "file"), tilde(&to));
            if !through_links.is_empty() {
                msg.push_str(&format!(
                    "; skipped {} whose place there is a symbolic link (copy them from {})",
                    crate::util::plural(through_links.len() as u64, "file"),
                    tilde(&from)
                ));
            }
            Ok((msg, n))
        }
        "stash" => Ok((
            format!(
                "recreate the worktree, then in it run: git stash apply \"{}\" (find it with git stash list in {})",
                find_stash(b.repo.as_deref().unwrap_or(""), b.r#ref.as_deref().unwrap_or("")).unwrap_or_default(),
                tilde(Path::new(b.repo.as_deref().unwrap_or("")))
            ),
            0,
        )),
        "branch" => Ok((
            format!("the commits are on branch {}: git worktree add <path> {}", b.r#ref.clone().unwrap_or_default(), b.r#ref.clone().unwrap_or_default()),
            0,
        )),
        _ => bail!("unknown backup kind"),
    }
}

/// The commit of the stash with this message, while it is in the stash list.
pub fn stash_oid(repo: &str, message: &str) -> Option<String> {
    if message.is_empty() {
        return None; // would match any stash
    }
    let out = git(repo, &["stash", "list", "--format=%H%x00%gs"])?;
    out.lines().find_map(|l| {
        let (oid, subject) = l.split_once('\0')?;
        subject.ends_with(message).then(|| oid.to_string())
    })
}

/// A recorded backup by id, whether or not what it saved is still there.
pub fn get(id: &str) -> Option<Backup> {
    read_all().into_iter().find(|b| b.id == id)
}

/// What `recover` did, or would do on a dry run.
#[derive(Debug, Serialize)]
pub struct Recovery {
    pub dry_run: bool,
    /// The worktree's folder.
    pub path: String,
    pub repo: String,
    /// The commit checked out there.
    pub head: String,
    /// The branch checked out; none when detached.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// The stash commit applied in it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stash: Option<String>,
    /// Files copied back from the file backup.
    pub files: u64,
    /// Every backup from that removal. Recovering leaves them all in place.
    pub backups: Vec<String>,
    /// What was done, in order (what would be, on a dry run).
    pub steps: Vec<String>,
    /// Pieces the removal saved that are gone now.
    pub missing: Vec<String>,
}

fn short(oid: &str) -> &str {
    &oid[..oid.len().min(12)]
}

/// Puts a worktree poo removed back in one step, from any backup of that removal: `git
/// worktree add` at its branch (or its commit, when the branch has moved or is checked out
/// elsewhere), the stash applied on top, then the file backup copied in without overwriting.
/// It goes into the old folder, or `to`, which must not exist yet or be an empty folder.
/// git runs as everywhere in poo: no hooks, no fsmonitor, none of the repository's own
/// filters. The backups stay.
pub fn recover(id: &str, to: Option<&Path>, dry_run: bool) -> Result<Recovery> {
    use crate::providers::git::{command_without_drivers, worktrees};
    let dry_run = dry_run || crate::clean::read_only();
    let all = read_all();
    let b = all.iter().find(|b| b.id == id).ok_or_else(|| anyhow!("no backup `{}`", id))?;
    // One removal: every backup it made shares its time, its item and its folder.
    let set: Vec<&Backup> = all.iter().filter(|x| x.at == b.at && x.source == b.source && x.item == b.item).collect();
    // The last one written asked git last.
    let Some(latest) = set.iter().rev().find(|x| x.head.is_some()) else {
        bail!(
            "backup `{}` has no recorded commit (it predates `poo backups recover`); recreate the worktree with git worktree add, then run poo backups restore <its file backup> --to <its folder>",
            id
        );
    };
    let head = latest.head.clone().unwrap_or_default();
    let repo = b.repo.clone().ok_or_else(|| anyhow!("backup `{}` has no repository", id))?;
    if !Path::new(&repo).is_dir() {
        bail!("its repository {} is gone", tilde(Path::new(&repo)));
    }
    if git(&repo, &["rev-parse", "--verify", "-q", &format!("{}^{{commit}}", head)]).is_none() {
        bail!("commit {} is no longer in {}", short(&head), tilde(Path::new(&repo)));
    }

    let target = match to {
        Some(t) => {
            let t = if t.is_absolute() { t.to_path_buf() } else { std::env::current_dir()?.join(t) };
            // `--to ../x`: the folder it names, as the system resolves it.
            match (t.parent().and_then(|p| std::fs::canonicalize(p).ok()), t.file_name()) {
                (Some(p), Some(n)) => p.join(n),
                _ => t,
            }
        }
        None => PathBuf::from(&b.source),
    };
    let elsewhere = "pass --to <a new or empty folder>";
    match std::fs::symlink_metadata(&target) {
        Ok(m) if m.file_type().is_symlink() => bail!("{} is a symbolic link; {}", tilde(&target), elsewhere),
        Ok(m) if !m.is_dir() => bail!("{} exists and is not a folder; {}", tilde(&target), elsewhere),
        Ok(_) if std::fs::read_dir(&target)?.next().is_some() => bail!("{} exists and is not empty; {}", tilde(&target), elsewhere),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => bail!("cannot check {}: {}", tilde(&target), e),
    }

    let mut steps = vec![];
    let mut missing = vec![];
    // Where to check out: its branch while that still points at the commit it had.
    let would = |done: &str, todo: &str| if dry_run { todo.to_string() } else { done.to_string() };
    let at = tilde(&target);
    let (args, branch): (Vec<String>, Option<String>) = match latest.branch.clone() {
        None => {
            steps.push(format!("{} the worktree at {}, detached at {}", would("recreated", "recreate"), at, short(&head)));
            (vec!["--detach".into(), target.to_string_lossy().into(), head.clone()], None)
        }
        Some(br) => {
            let tip = git(&repo, &["rev-parse", "--verify", "-q", &format!("refs/heads/{}", br)]).map(|s| s.trim().to_string());
            let used = worktrees(Path::new(&repo)).into_iter().find(|w| w.branch.as_deref() == Some(br.as_str()));
            match (tip, used) {
                (None, _) => {
                    steps.push(format!("{} the worktree at {} on branch {}, made again at {} (it was deleted)", would("recreated", "recreate"), at, br, short(&head)));
                    (vec!["-b".into(), br.clone(), target.to_string_lossy().into(), head.clone()], Some(br))
                }
                (Some(_), Some(w)) => {
                    steps.push(format!(
                        "{} the worktree at {}, detached at {}: branch {} is checked out in {}",
                        would("recreated", "recreate"),
                        at,
                        short(&head),
                        br,
                        tilde(&w.path)
                    ));
                    (vec!["--detach".into(), target.to_string_lossy().into(), head.clone()], None)
                }
                (Some(tip), None) if tip == head => {
                    steps.push(format!("{} the worktree at {} on branch {} ({})", would("recreated", "recreate"), at, br, short(&head)));
                    (vec![target.to_string_lossy().into(), br.clone()], Some(br))
                }
                (Some(tip), None) => {
                    steps.push(format!(
                        "{} the worktree at {}, detached at {}: branch {} has moved to {} since; git switch {} there when you want it",
                        would("recreated", "recreate"),
                        at,
                        short(&head),
                        br,
                        short(&tip),
                        br
                    ));
                    (vec!["--detach".into(), target.to_string_lossy().into(), head.clone()], None)
                }
            }
        }
    };

    // The stash, by its commit: still there even when other stashes came and went.
    let stash_backup = set.iter().find(|x| x.kind == "stash");
    let stash = stash_backup.and_then(|s| {
        let oid = s.stash_oid.clone().or_else(|| stash_oid(&repo, s.r#ref.as_deref().unwrap_or_default()))?;
        git(&repo, &["rev-parse", "--verify", "-q", &format!("{}^{{commit}}", oid)]).map(|_| oid)
    });
    match (stash_backup, &stash) {
        (Some(s), None) => missing.push(format!("stash \"{}\" (backup {})", s.r#ref.as_deref().unwrap_or_default(), s.id)),
        (Some(s), Some(oid)) => steps.push(format!("{} stash {} (backup {})", would("applied", "apply"), short(oid), s.id)),
        _ => {}
    }
    let files = set.iter().find(|x| x.kind == "files");
    let files_dir = files.and_then(|f| f.path.as_deref()).map(Path::new).filter(|p| p.is_dir());
    match (files, files_dir) {
        (Some(f), None) => missing.push(format!("file backup {} ({})", f.id, f.path.as_deref().map(|p| tilde(Path::new(p))).unwrap_or_default())),
        (Some(f), Some(_)) if dry_run => steps.push(format!("restore {} from backup {}", crate::util::plural(f.files, "file"), f.id)),
        _ => {}
    }
    let mut r = Recovery {
        dry_run,
        path: target.to_string_lossy().into(),
        repo: repo.clone(),
        head: head.clone(),
        branch,
        stash: stash.clone(),
        files: 0,
        backups: set.iter().map(|x| x.id.clone()).collect(),
        steps,
        missing,
    };
    if dry_run {
        return Ok(r);
    }

    // Checking out rereads every file through the repository's filters: none of its own.
    let mut add = command_without_drivers(Path::new(&repo)).ok_or_else(|| anyhow!("could not read the repository's git config"))?;
    add.args(["worktree", "add"]).args(&args);
    let out = add.output()?;
    if !out.status.success() {
        bail!("git worktree add failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let mut failed = None;
    if let Some(oid) = &stash {
        let mut apply = command_without_drivers(&target).ok_or_else(|| anyhow!("could not read the repository's git config"))?;
        apply.args(["stash", "apply", "--index", oid]);
        let out = apply.output()?;
        if !out.status.success() {
            let said = String::from_utf8_lossy(&out.stderr);
            let said = if said.trim().is_empty() { String::from_utf8_lossy(&out.stdout) } else { said };
            r.steps.retain(|s| !s.starts_with("applied stash"));
            failed = Some(format!(
                "git stash apply failed: {}. The stash is unchanged; finish it in {} with git stash apply --index {}",
                said.trim(),
                at,
                oid
            ));
        }
    }
    if let (Some(f), Some(_)) = (files, files_dir) {
        let (msg, n) = restore(&f.id, Some(&target))?;
        r.steps.push(msg);
        r.files = n;
    }
    if let Some(e) = failed {
        bail!("{}; {}", r.steps.join("; "), e);
    }
    Ok(r)
}

fn walk(d: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    if let Ok(rd) = std::fs::read_dir(d) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(walk(&p));
            } else {
                out.push(p);
            }
        }
    }
    out
}
