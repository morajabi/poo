//! `poo backups recover`: a worktree poo removed comes back in one step from any of its
//! backups, at its branch, with its stash applied and its ignored files copied back. git runs
//! with the repository's hooks off. Everything runs in a throwaway HOME and POO_HOME.
#![cfg(unix)]

use poo::catalog;
use poo::clean::{self, CleanOptions};
use poo::config::Config;
use poo::model::*;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Mutex;

// HOME and POO_HOME are process-wide: one sandbox at a time.
static ENV: Mutex<()> = Mutex::new(());

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "init.defaultBranch=main", "-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {:?}: {}", args, String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn item(wt: &Path, repo: &Path) -> Item {
    serde_json::from_value(serde_json::json!({
        "id": poo::util::short_hash(&wt.to_string_lossy()), "path": wt, "name": wt.file_name().unwrap().to_string_lossy(),
        "rule": "git.worktrees", "bucket": "worktrees", "group": "G", "bytes": 1, "total_bytes": 1, "total_frees": 1, "files": 1,
        "tier": "cold", "cost": "rebuild", "reasons": [], "action": {"kind": "worktree-remove"}, "repo": repo,
    }))
    .unwrap()
}

struct Sandbox {
    base: PathBuf,
    home: PathBuf,
    repo: PathBuf,
    wt: PathBuf,
}

impl Sandbox {
    fn poo(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_poo"))
            .args(args)
            .current_dir(&self.home)
            .env("HOME", &self.home)
            .env("POO_HOME", self.base.join("poo"))
            .env("POO_NO_TELEMETRY", "1")
            .env("POO_NO_UPDATE_CHECK", "1")
            .env("POO_ISOLATED", "1")
            .env_remove("POO_CONFIG_DIR")
            .env_remove("POO_STATE_DIR")
            .env_remove("POO_READ_ONLY")
            .output()
            .unwrap()
    }

    fn recover(&self, args: &[&str]) -> serde_json::Value {
        let out = self.poo(&[&["backups", "recover"][..], args, &["--json"][..]].concat());
        assert!(out.status.success(), "recover {:?}: {}{}", args, String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

/// A repo whose worktree `feat` (on branch feat, or detached with `detached`, one commit past
/// main) holds a .env, an unstaged edit, a staged new file and an untracked file, removed by
/// poo in in-use mode. `hook` is installed as the repository's post-checkout hook before poo
/// touches it.
fn removed_worktree(name: &str, hook: Option<&Path>, detached: bool) -> (Sandbox, String) {
    let base = std::env::temp_dir().join(format!("poo-recover-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let base = std::fs::canonicalize(&base).unwrap();
    let home = base.join("home");
    let repo = home.join("dev/repo");
    for d in [&repo, &base.join("poo/config")] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::env::set_var("HOME", &home);
    std::env::set_var("POO_HOME", base.join("poo"));
    std::env::set_var("POO_CLEAN_ONLY_UNDER", &home);
    std::env::set_var("POO_NO_TELEMETRY", "1");
    std::env::remove_var("POO_STATE_DIR");
    std::env::remove_var("POO_READ_ONLY");
    let cat = catalog::load(&Config::load().unwrap());

    git(&repo, &["init", "-q"]);
    std::fs::write(repo.join(".gitignore"), ".env\n").unwrap();
    std::fs::write(repo.join("a.txt"), "a\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "init"]);
    let wt = home.join("dev/repo-feat");
    if detached {
        git(&repo, &["worktree", "add", "-q", "--detach", &wt.to_string_lossy()]);
    } else {
        git(&repo, &["worktree", "add", "-q", "-b", "feat", &wt.to_string_lossy()]);
    }
    std::fs::write(wt.join("feat.txt"), "feat\n").unwrap();
    git(&wt, &["add", "feat.txt"]);
    git(&wt, &["commit", "-qm", "feat"]);
    let head = git(&wt, &["rev-parse", "HEAD"]);
    std::fs::write(wt.join(".env"), "SECRET=1\n").unwrap();
    std::fs::write(wt.join("a.txt"), "a\nchanged\n").unwrap();
    std::fs::write(wt.join("staged.txt"), "staged\n").unwrap();
    git(&wt, &["add", "staged.txt"]);
    std::fs::write(wt.join("draft.txt"), "draft\n").unwrap();

    if let Some(marker) = hook {
        let hooks = repo.join(".git/hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let script = hooks.join("post-checkout");
        std::fs::write(&script, format!("#!/bin/sh\necho ran >> '{}'\n", marker.display())).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let force = CleanOptions { mode: RiskLevel::Force, ..Default::default() };
    let res = clean::clean(&[item(&wt, &repo)], &cat, &force);
    assert_eq!(res.results[0].status, "cleaned", "{:?}", res.results[0]);
    assert!(!wt.exists());
    (Sandbox { base, home, repo, wt }, head)
}

#[test]
fn recover_brings_back_the_branch_the_stash_and_the_files() {
    let _env = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let (sb, head) = removed_worktree("all", None, false);

    // One removal, recorded as a set: a file backup and a stash, both with the commit and branch.
    let saved: Vec<_> = poo::backup::list().into_iter().filter(|b| b.source == sb.wt.to_string_lossy()).collect();
    let files = saved.iter().find(|b| b.kind == "files").expect("file backup");
    let stash = saved.iter().find(|b| b.kind == "stash").expect("stash backup");
    for b in [files, stash] {
        assert_eq!(b.head.as_deref(), Some(head.as_str()), "{:?}", b);
        assert_eq!(b.branch.as_deref(), Some("feat"), "{:?}", b);
    }
    assert_eq!(files.at, stash.at);
    let oid = stash.stash_oid.clone().expect("stash commit recorded");
    assert_eq!(git(&sb.repo, &["rev-parse", "stash@{0}"]), oid);

    // A dry run says what it would do and writes nothing.
    let preview = sb.recover(&[files.id.as_str(), "--dry-run"]);
    assert_eq!(preview["dry_run"], true);
    assert_eq!(preview["steps"].as_array().unwrap().len(), 3, "{preview}");
    assert!(!sb.wt.exists());

    // Without --yes and no terminal: refused.
    let out = sb.poo(&["backups", "recover", stash.id.as_str()]);
    assert!(!out.status.success());
    assert!(!sb.wt.exists());

    // From the stash's id, the whole removal comes back.
    let r = sb.recover(&[stash.id.as_str(), "--yes"]);
    assert_eq!(r["branch"], "feat", "{r}");
    assert_eq!(r["files"], 1, "{r}");
    assert!(r["missing"].as_array().unwrap().is_empty(), "{r}");
    assert_eq!(git(&sb.wt, &["symbolic-ref", "HEAD"]), "refs/heads/feat");
    assert_eq!(git(&sb.wt, &["rev-parse", "HEAD"]), head);
    assert_eq!(std::fs::read_to_string(sb.wt.join(".env")).unwrap(), "SECRET=1\n");
    assert_eq!(std::fs::read_to_string(sb.wt.join("a.txt")).unwrap(), "a\nchanged\n");
    assert_eq!(std::fs::read_to_string(sb.wt.join("draft.txt")).unwrap(), "draft\n");
    assert_eq!(git(&sb.wt, &["diff", "--cached", "--name-only"]), "staged.txt", "the staged file is staged again");
    assert_eq!(git(&sb.wt, &["diff", "--name-only"]), "a.txt");
    // The backups stay: the stash is still in the list, the file backup still on disk.
    assert_eq!(git(&sb.repo, &["rev-parse", "stash@{0}"]), oid);
    let ids: Vec<String> = poo::backup::list().into_iter().map(|b| b.id).collect();
    assert!(ids.contains(&files.id) && ids.contains(&stash.id));

    // The folder is taken now: a second recover there is refused and changes nothing.
    let out = sb.poo(&["backups", "recover", files.id.as_str(), "--yes"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("not empty"), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(std::fs::read_to_string(sb.wt.join("a.txt")).unwrap(), "a\nchanged\n");

    // Never into a symbolic link, even one to an empty folder.
    let empty = sb.home.join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    let link = sb.home.join("dev/link");
    std::os::unix::fs::symlink(&empty, &link).unwrap();
    let out = sb.poo(&["backups", "recover", files.id.as_str(), "--yes", "--to", &link.to_string_lossy()]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("symbolic link"), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(std::fs::read_dir(&empty).unwrap().count(), 0);

    // Elsewhere (a relative --to) while feat is checked out in the first copy: detached at
    // the same commit, with the same work and files.
    let r = sb.recover(&[files.id.as_str(), "--yes", "--to", "dev/again"]);
    let again = sb.home.join("dev/again");
    assert_eq!(r["path"], again.to_string_lossy().as_ref(), "{r}");
    assert!(r.get("branch").is_none(), "{r}");
    assert!(r["steps"][0].as_str().unwrap().contains("checked out in"), "{r}");
    assert_eq!(git(&again, &["rev-parse", "HEAD"]), head);
    assert_eq!(std::fs::read_to_string(again.join(".env")).unwrap(), "SECRET=1\n");
    assert_eq!(std::fs::read_to_string(again.join("a.txt")).unwrap(), "a\nchanged\n");
}

#[test]
fn recover_runs_none_of_the_repositorys_hooks() {
    let _env = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let marker = std::env::temp_dir().join(format!("poo-recover-hook-ran-{}", std::process::id()));
    let _ = std::fs::remove_file(&marker);
    let (sb, head) = removed_worktree("hook", Some(&marker), false);
    let id = poo::backup::list().into_iter().find(|b| b.source == sb.wt.to_string_lossy()).expect("a backup").id;

    let r = sb.recover(&[id.as_str(), "--yes"]);
    assert_eq!(r["branch"], "feat", "{r}");
    assert_eq!(git(&sb.wt, &["rev-parse", "HEAD"]), head);
    assert_eq!(std::fs::read_to_string(sb.wt.join(".env")).unwrap(), "SECRET=1\n");
    assert!(!marker.exists(), "neither the removal nor the recovery ran post-checkout");

    // The hook is real: git's own checkout runs it.
    git(&sb.repo, &["checkout", "-q", "-b", "probe"]);
    assert!(marker.exists(), "the hook runs for a plain git checkout");
    let _ = std::fs::remove_file(&marker);
}

#[test]
fn recover_puts_a_detached_worktree_back_at_its_rescued_commit() {
    let _env = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let (sb, head) = removed_worktree("detached", None, true);
    let saved: Vec<_> = poo::backup::list().into_iter().filter(|b| b.source == sb.wt.to_string_lossy()).collect();
    let rescue = saved.iter().find(|b| b.kind == "branch").expect("rescue branch");
    assert_eq!(rescue.head.as_deref(), Some(head.as_str()));
    assert!(saved.iter().all(|b| b.branch.is_none() && b.at == rescue.at), "{:?}", saved);

    let r = sb.recover(&[rescue.id.as_str(), "--yes"]);
    assert!(r.get("branch").is_none(), "{r}");
    assert_eq!(git(&sb.wt, &["rev-parse", "--abbrev-ref", "HEAD"]), "HEAD", "detached");
    assert_eq!(git(&sb.wt, &["rev-parse", "HEAD"]), head);
    assert_eq!(std::fs::read_to_string(sb.wt.join(".env")).unwrap(), "SECRET=1\n");
    assert_eq!(std::fs::read_to_string(sb.wt.join("a.txt")).unwrap(), "a\nchanged\n");
    assert_eq!(git(&sb.wt, &["diff", "--cached", "--name-only"]), "staged.txt");
    // The rescue branch stays a backup: recover checks out the commit, not the poo/ branch.
    assert!(git(&sb.repo, &["branch", "--list", "poo/*"]).contains("poo/"));
}
