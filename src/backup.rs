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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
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
    let mut res = PruneResult { pruned: vec![], failed: vec![], freed_bytes: 0, dry_run: false, retained_secrets: vec![] };
    if cfg.auto_prune_days > 0 {
        let r = prune_selected(&[], Some(cfg.auto_prune_days), !cfg.auto_prune_git, false);
        res.pruned.extend(r.pruned);
        res.failed.extend(r.failed);
        res.freed_bytes += r.freed_bytes;
        res.retained_secrets.extend(r.retained_secrets);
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
        let base = format!("{}|{}|{}|{:?}|{:?}|{:?}", b.kind, b.source, b.at, b.r#ref, b.path, b.file);
        let existing = read_all();
        let mut n = 0u64;
        loop {
            b.id = short_hash(&format!("{}|{}", base, n));
            if !existing.iter().any(|old| old.id == b.id) { break; }
            n += 1;
        }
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

fn secret_parts(b: &Backup) -> Result<(crate::secrets::Reference, &str)> {
    let file = b.file.as_deref().ok_or_else(|| anyhow!("secret backup has no file"))?;
    let reference = crate::secrets::Reference::parse(b.r#ref.as_deref().ok_or_else(|| anyhow!("secret backup has no reference"))?)?;
    let rel = Path::new(file);
    if file.is_empty() || !rel.components().all(|c| matches!(c, std::path::Component::Normal(_))) || file.split('/').any(|c| c.is_empty() || c == "." || c == "..") { bail!("invalid secret file path"); }
    Ok((reference, file))
}

fn exists(b: &Backup) -> bool {
    match b.kind.as_str() {
        "secret" => secret_parts(b).ok().and_then(|(r, _)| crate::secrets::Store::present(&crate::secrets::Keychain, &r).ok()).unwrap_or(false),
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
        .filter(|b| b.exists || b.kind == "secret")
        .collect();
    v.sort_by(|a, b| b.at.cmp(&a.at));
    v
}

fn remove(b: &Backup) -> Result<()> {
    match b.kind.as_str() {
        "secret" => {},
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
    pub retained_secrets: Vec<String>,
}

/// Prunes backups by id, or every backup older than `older_than_days` (files kind only when
/// `files_only`, which automatic pruning uses so stashes and branches stay until a person acts).
pub fn prune(ids: &[String], older_than_days: Option<u32>, files_only: bool, dry_run: bool) -> PruneResult {
    prune_selected(ids, older_than_days, files_only, dry_run)
}

fn selected(b: &Backup, ids: &[String], cutoff: Option<i64>, all_ages: bool, files_only: bool) -> bool {
    (ids.contains(&b.id) || cutoff.is_some_and(|c| all_ages || b.at < c)) && (!files_only || b.kind == "files" || b.kind == "secret")
}

fn prune_selected(ids: &[String], older_than_days: Option<u32>, files_only: bool, dry_run: bool) -> PruneResult {
    let dry_run = dry_run || crate::clean::read_only();
    let all = read_all();
    let cutoff = older_than_days.map(|d| now() - d as i64 * 86400);
    let mut res = PruneResult { pruned: vec![], failed: vec![], freed_bytes: 0, dry_run, retained_secrets: vec![] };
    let mut keep = vec![];
    for b in all {
        if !selected(&b, ids, cutoff, older_than_days == Some(0), files_only) {
            keep.push(b);
            continue;
        }
        if b.kind == "secret" {
            if let Some(reference) = &b.r#ref { res.retained_secrets.push(reference.clone()); }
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
    res
}

/// Looks up one manifest entry without checking unrelated backups.
pub fn kind(id: &str) -> Option<String> {
    read_all().into_iter().find(|b| b.id == id).map(|b| b.kind)
}

/// Restores a backup without overwriting files.
pub fn restore(id: &str, to: Option<&Path>) -> Result<(String, u64)> {
    restore_with(id, to, &crate::secrets::Keychain)
}

fn restore_with(id: &str, to: Option<&Path>, store: &dyn crate::secrets::Store) -> Result<(String, u64)> {
    let b = read_all().into_iter().find(|b| b.id == id).ok_or_else(|| anyhow!("no backup `{}`", id))?;
    if to.is_some() && b.kind != "files" && b.kind != "secret" {
        bail!("--to only applies to file backups; backup `{}` is a {}", id, b.kind);
    }
    match b.kind.as_str() {
        "secret" => {
            use std::os::unix::fs::OpenOptionsExt;
            let to = to.ok_or_else(|| anyhow!("secrets restore only with --to <folder>"))?;
            if !to.is_dir() || std::fs::symlink_metadata(to).is_ok_and(|m| m.file_type().is_symlink()) { bail!("destination is not a folder or is a symbolic link"); }
            let (reference, file) = secret_parts(&b)?;
            let rel = Path::new(file);
            if file.is_empty() || !rel.components().all(|c| matches!(c, std::path::Component::Normal(_))) { bail!("invalid secret file path"); }
            let mut at = to.to_path_buf();
            for c in rel.components() {
                at.push(c);
                if std::fs::symlink_metadata(&at).is_ok_and(|m| m.file_type().is_symlink()) { bail!("refusing to restore through a symbolic link"); }
            }
            if std::fs::symlink_metadata(&at).is_ok() { bail!("destination already exists"); }
            let value = store.get(&reference).map_err(|e| anyhow!("{}: {}", reference.as_string(), e))?.ok_or_else(|| anyhow!("{}: item missing", reference.as_string()))?;
            std::fs::create_dir_all(at.parent().ok_or_else(|| anyhow!("invalid destination"))?)?;
            let mut dest = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&at)?;
            if let Err(e) = dest.write_all(&value) {
                drop(dest);
                if let Err(cleanup) = std::fs::remove_file(&at) {
                    bail!("restore failed: {}; could not remove partial file {}: {}", e, tilde(&at), cleanup);
                }
                return Err(e.into());
            }
            Ok((format!("restored current value of {} to {} in {}", reference.as_string(), file, tilde(to)), 1))
        }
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


#[cfg(test)]
mod secret_backup_tests {
    use super::*;
    use crate::secrets::{Reference, Store, testsupport::Fake};
    #[test]
    fn secret_restore_and_prune() {
        if crate::isolated_secret_test("backup::secret_backup_tests::secret_restore_and_prune") { return; }
        use std::os::unix::fs::{symlink, PermissionsExt};
        let store = Fake::default(); let reference = Reference::parse("keychain:fixture").unwrap();
        store.set(&reference, b"fixture secret").unwrap();
        let b = Backup { id: String::new(), at: 1, kind: "secret".into(), label: "fixture".into(), source: "fixture".into(), item: None, file: Some("private/.env".into()), path: None, repo: None, r#ref: Some(reference.as_string()), files: 1, bytes: 0, exists: false };
        let first = record(b.clone()).unwrap(); let second = record(b).unwrap(); assert_ne!(first.id, second.id);
        assert!(restore_with(&first.id, None, &store).is_err());
        let dest = crate::config::state_dir().join("destination"); std::fs::create_dir_all(&dest).unwrap();
        symlink("missing", dest.join("private")).unwrap(); assert!(restore_with(&first.id, Some(&dest), &store).is_err()); std::fs::remove_file(dest.join("private")).unwrap();
        let (message, _) = restore_with(&first.id, Some(&dest), &store).unwrap();
        assert!(message.contains("current value") && message.contains("keychain:fixture"));
        assert_eq!(std::fs::read(dest.join("private/.env")).unwrap(), b"fixture secret");
        assert_eq!(std::fs::metadata(dest.join("private/.env")).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(restore_with(&first.id, Some(&dest), &store).is_err());
        std::fs::remove_file(dest.join("private/.env")).unwrap();
        store.items.borrow_mut().insert("fixture".into(), b"current value".to_vec());
        restore_with(&first.id, Some(&dest), &store).unwrap();
        assert_eq!(std::fs::read(dest.join("private/.env")).unwrap(), b"current value");
        std::fs::remove_file(dest.join("private/.env")).unwrap(); store.items.borrow_mut().clear();
        assert!(restore_with(&first.id, Some(&dest), &store).unwrap_err().to_string().contains("keychain:fixture"));
        assert!(!dest.join("private/.env").exists());
        store.set(&reference, b"fixture secret").unwrap();
        let mut forged = first.clone(); forged.r#ref = Some("keychain:external#id".into()); assert!(secret_parts(&forged).is_err());
        let old = serde_json::json!({"id":"old", "at":0, "kind":"files", "label":"old", "source":"fixture"}); assert!(serde_json::from_value::<Backup>(old).is_ok());
        let cfg = crate::config::BackupConfig { auto_prune_days: 1, ..Default::default() };
        assert_eq!(enforce(&cfg).pruned.len(), 2);
        assert_eq!(store.get(&reference).unwrap().unwrap(), b"fixture secret");
    }
}
