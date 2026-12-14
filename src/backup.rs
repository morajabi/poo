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
pub fn enforce(cfg: &crate::config::BackupConfig) -> PruneResult {
    enforce_keeping(cfg, i64::MAX)
}

/// `enforce`, but the size budget never drops a file backup made at or after `since` (the
/// ones the clean that just ran made: it reported them as kept).
pub fn enforce_keeping(cfg: &crate::config::BackupConfig, since: i64) -> PruneResult {
    let mut res = PruneResult { pruned: vec![], failed: vec![], freed_bytes: 0, dry_run: false };
    if cfg.auto_prune_days > 0 {
        let r = prune(&[], Some(cfg.auto_prune_days), !cfg.auto_prune_git, false);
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
            let r = prune(&drop, None, true, false);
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
    let tmp = index_path().with_extension(format!("jsonl.tmp-{}", std::process::id()));
    let mut text = String::new();
    for b in list {
        text.push_str(&serde_json::to_string(b)?);
        text.push('\n');
    }
    std::fs::write(&tmp, text)?;
    std::fs::rename(tmp, index_path())?;
    Ok(())
}

fn git(dir: &str, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git").arg("-C").arg(dir).args(args).output().ok()?;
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
pub fn prune(ids: &[String], older_than_days: Option<u32>, files_only: bool, dry_run: bool) -> PruneResult {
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
    prune_recoveries(ids, cutoff, &res.pruned.clone(), &mut res);
    res
}

// Only delete a manifest when it was selected, its last indexed part was pruned,
// or it is old and has no indexed parts. Never use an ID from JSON as a path.
fn prune_recoveries(ids: &[String], cutoff: Option<i64>, pruned: &[String], res: &mut PruneResult) {
    let folder = dir().join("recoveries");
    let entries = match std::fs::read_dir(&folder) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => { res.failed.push(("recoveries".into(), e.to_string())); return; }
    };
    let remaining = read_all();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => { res.failed.push(("recoveries".into(), e.to_string())); continue; }
        };
        let name = entry.file_name();
        let Some(id) = name.to_str().and_then(|name| name.strip_suffix(".json")) else { continue };
        if id.len() != 12 || !id.bytes().all(|b| b.is_ascii_hexdigit()) { continue; }
        let Ok(data) = std::fs::read(entry.path()) else { continue };
        let Ok(record) = parse_recovery(&data) else { continue };
        if record.id != id { continue; }
        let has_remaining = record.parts.iter().any(|part| remaining.iter().any(|b|
            b.id == part.backup_id && !(res.dry_run && pruned.contains(&b.id))));
        let removed_part = record.parts.iter().any(|part| pruned.contains(&part.backup_id));
        let old = cutoff.is_some_and(|c| record.at < c);
        if !ids.iter().any(|selected| selected == id) && (has_remaining || !(removed_part || old)) { continue; }
        if !res.dry_run {
            if let Err(e) = std::fs::remove_file(entry.path()) {
                res.failed.push((id.into(), e.to_string()));
                continue;
            }
        }
        res.pruned.push(id.into());
    }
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
/// A snapshot of the pieces saved by one worktree removal.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveryPart {
    pub backup_id: String,
    pub kind: String,
    pub r#ref: Option<String>,
    pub stash_oid: Option<String>,
    #[serde(default)]
    pub files_digest: Option<String>,
    #[serde(default)]
    pub available: bool,
}

impl RecoveryPart {
    pub fn from_backup(b: &Backup, stash_oid: Option<String>) -> Self {
        Self {
            backup_id: b.id.clone(),
            kind: b.kind.clone(),
            r#ref: b.r#ref.clone().or_else(|| b.path.clone()),
            stash_oid,
            files_digest: if b.kind == "files" { b.path.as_deref().and_then(|p| file_digest(Path::new(p)).ok()) } else { None },
            available: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Recovery {
    #[serde(default = "recovery_version")]
    pub version: u32,
    pub id: String,
    pub at: i64,
    pub label: String,
    pub source: String,
    pub repo: String,
    pub head: String,
    pub branch: Option<String>,
    pub parts: Vec<RecoveryPart>,
    pub omitted: Vec<String>,
}

fn recovery_version() -> u32 { 1 }

pub fn record_recovery(mut recovery: Recovery) -> Result<Recovery> {
    if recovery.id.is_empty() {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        recovery.id = short_hash(&format!("{}|{}|{}|{}", recovery.source, std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    }
    let folder = dir().join("recoveries");
    std::fs::create_dir_all(&folder)?;
    let path = folder.join(format!("{}.json", recovery.id));
    static TEMP_NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let temp = folder.join(format!(".{}.tmp-{}-{}", recovery.id, std::process::id(),
        TEMP_NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&temp)?;
    let result = (|| -> Result<()> {
        serde_json::to_writer(&mut f, &recovery)?;
        f.sync_all()?;
        std::fs::hard_link(&temp, &path)?;
        Ok(())
    })();
    let _ = std::fs::remove_file(&temp);
    result?;
    Ok(recovery)
}

pub fn remove_recovery(id: &str) -> Result<()> {
    std::fs::remove_file(dir().join("recoveries").join(format!("{}.json", id)))?;
    Ok(())
}

fn parse_recovery(data: &[u8]) -> Result<Recovery> {
    let value: serde_json::Value = serde_json::from_slice(data)?;
    let version = value.get("version").map_or(Some(1), |v| v.as_u64());
    if version != Some(u64::from(recovery_version())) { bail!("unsupported recovery version {:?}", version); }
    Ok(serde_json::from_value(value)?)
}

fn recovery_records() -> Result<Vec<Recovery>> {
    let folder = dir().join("recoveries");
    let entries = match std::fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut records = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.path().extension().is_some_and(|ext| ext == "json") {
            let path = entry.path();
            match std::fs::read(&path).map_err(anyhow::Error::from).and_then(|data| parse_recovery(&data)) {
                Ok(record) => records.push(record),
                Err(e) => eprintln!("poo: skipping unreadable recovery {}: {e}", path.display()),
            }
        }
    }
    records.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(records)
}

// Hash sorted relative path bytes and sizes without following links.
fn file_digest(path: &Path) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    use std::os::unix::ffi::OsStrExt;
    fn collect(root: &Path, path: &Path, files: &mut Vec<(Vec<u8>, u64)>) -> std::io::Result<()> {
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                collect(root, &entry.path(), files)?;
            } else if kind.is_file() {
                files.push((entry.path().strip_prefix(root).unwrap().as_os_str().as_bytes().to_vec(), entry.metadata()?.len()));
            } else {
                return Err(std::io::Error::other("unexpected backup entry"));
            }
        }
        Ok(())
    }
    if !std::fs::symlink_metadata(path)?.file_type().is_dir() {
        return Err(std::io::Error::other("backup root is not a directory"));
    }
    let mut files = Vec::new();
    collect(path, path, &mut files)?;
    files.sort();
    let mut hash = Sha256::new();
    for (name, size) in files {
        hash.update((name.len() as u64).to_be_bytes());
        hash.update(name);
        hash.update(size.to_be_bytes());
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn check_recovery(r: &mut Recovery, backups: &[Backup]) {
    for part in &mut r.parts {
        part.available = backups.iter().find(|b| b.id == part.backup_id)
            .is_some_and(|b| match part.kind.as_str() {
                "stash" => part.stash_oid.as_deref().is_some_and(|oid| {
                    git(&r.repo, &["stash", "list", "--format=%H"])
                        .is_some_and(|list| list.lines().any(|line| line == oid))
                }),
                "files" => b.path.as_deref().is_some_and(|p| {
                    part.files_digest.as_ref().is_some_and(|digest| file_digest(Path::new(p)).is_ok_and(|actual| &actual == digest))
                }),
                _ => exists(b),
            });
    }
}

pub fn recoveries() -> Result<Vec<Recovery>> {
    let backups = read_all();
    let mut records = recovery_records()?;
    for r in &mut records { check_recovery(r, &backups); }
    records.sort_by(|a, b| b.at.cmp(&a.at));
    Ok(records)
}

pub fn recovery(id: &str) -> Result<Option<Recovery>> {
    if id.len() != 12 || !id.bytes().all(|b| b.is_ascii_hexdigit()) { return Ok(None); }
    let data = match std::fs::read(dir().join("recoveries").join(format!("{}.json", id))) {
        Ok(data) => data,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let mut r = parse_recovery(&data)?;
    if r.id != id { bail!("recovery ID does not match its manifest"); }
    check_recovery(&mut r, &read_all());
    Ok(Some(r))
}

#[derive(Debug, Serialize)]
pub struct RecoveryPlan {
    pub recovery: Recovery,
    pub to: PathBuf,
    pub missing: Vec<String>,
    pub skipped_files: Vec<String>,
    pub ok: bool,
    pub message: String,
}

pub fn preview_recovery(recovery: Recovery, to: &Path, skip_missing_files: bool) -> Result<RecoveryPlan> {
    let to = if to.is_absolute() { to.to_path_buf() } else { std::env::current_dir()?.join(to) };
    let to = to.as_path();
    let mut missing = Vec::new();
    let mut skipped_files = Vec::new();
    if std::fs::symlink_metadata(to).is_ok() {
        missing.push(format!("destination {} already exists", to.display()));
    }
    if !to.parent().is_some_and(|p| p.is_dir()) {
        missing.push(format!("destination parent for {} is unavailable", to.display()));
    }
    if git(&recovery.repo, &["rev-parse", "--git-dir"]).is_none() {
        missing.push("repository is unavailable".into());
    }
    if git(
        &recovery.repo,
        &["cat-file", "-e", &format!("{}^{{commit}}", recovery.head)],
    )
    .is_none()
    {
        missing.push("saved HEAD is unavailable".into());
    }
    for p in &recovery.parts {
        if !p.available {
            let entirely_missing = p.kind == "files" && p.r#ref.as_deref().is_some_and(|path|
                std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound));
            if skip_missing_files && entirely_missing {
                skipped_files.push(format!("files backup {} is missing and will be skipped", p.backup_id));
            } else {
                missing.push(format!("{} backup {} is missing", p.kind, p.backup_id));
            }
        }
    }
    Ok(RecoveryPlan {
        recovery,
        to: to.to_path_buf(),
        ok: missing.is_empty(),
        missing,
        skipped_files,
        message: "checkout will be detached at the saved HEAD".into(),
    })
}

pub fn execute_recovery(mut plan: RecoveryPlan, skip_missing_files: bool) -> Result<RecoveryPlan> {
    if crate::clean::read_only() { return Ok(plan); }
    let expected_skipped = plan.skipped_files.clone();
    check_recovery(&mut plan.recovery, &read_all());
    plan = preview_recovery(plan.recovery, &plan.to, skip_missing_files)?;
    if plan.skipped_files != expected_skipped {
        plan.missing.push("file backup availability changed; preview again".into());
        plan.ok = false;
    }
    if !plan.ok { return Ok(plan); }
    let to = plan.to.clone();
    let to = to.as_path();
    std::fs::create_dir(to)?;
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(&plan.recovery.repo)
        .args(["worktree", "add", "--detach", "--"])
        .arg(to)
        .arg(&plan.recovery.head)
        .output();
    match output {
        Ok(o) if o.status.success() => {}
        other => {
            let _ = std::fs::remove_dir(to);
            bail!("could not create checkout: {:?}", other);
        }
    }
    for p in &plan.recovery.parts {
        if p.kind == "files" && p.available {
            let (_, copied) = restore(&p.backup_id, Some(to)).map_err(|e| {
                anyhow!(
                    "checkout kept at {}; restore failed: {}; backups are unchanged; resolve the problem or remove the checkout with git worktree remove --force",
                    to.display(),
                    e
                )
            })?;
            let expected = read_all().into_iter().find(|b| b.id == p.backup_id).map(|b| b.files);
            if Some(copied) != expected {
                bail!("checkout kept at {}; some backup files could not be restored without overwriting or following links; backups are unchanged; resolve the problem or remove the checkout with git worktree remove --force", to.display());
            }
        }
    }
    for p in &plan.recovery.parts {
        if p.kind == "stash" {
            let oid = p
                .stash_oid
                .as_deref()
                .ok_or_else(|| anyhow!("stash identity missing"))?;
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(to)
                .args(["stash", "apply", "--index", oid])
                .output()?;
            if !output.status.success() {
                bail!("checkout kept at {}; stash apply failed: {} {}; stash and backups are unchanged; resolve the conflict in the checkout or remove it with git worktree remove --force", to.display(), String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
            }
        }
    }
    plan.message = format!(
        "recovered detached checkout at {}; backups are unchanged",
        to.display()
    );
    Ok(plan)
}
