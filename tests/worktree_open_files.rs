//! Live file descriptors must keep a worktree, including its separate Git directory.
#![cfg(unix)]

use poo::{catalog, clean::{self, CleanOptions}, config::Config, model::*};
use std::{path::Path, process::{Child, Command, Stdio}, time::{Duration, Instant}};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git").args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "init.defaultBranch=main", "-c", "commit.gpgsign=false"]).args(args).current_dir(dir).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}
fn item(wt: &Path, repo: &Path) -> Item {
    serde_json::from_value(serde_json::json!({
        "id": poo::util::short_hash(&wt.to_string_lossy()), "path": wt, "name": "feature",
        "rule": "git.worktrees", "bucket": "worktrees", "group": "G", "bytes": 1, "total_bytes": 1, "files": 1,
        "tier": "cold", "cost": "rebuild", "reasons": [], "action": {"kind": "worktree-remove"}, "repo": repo,
    })).unwrap()
}
struct Holder(Child);
impl Drop for Holder { fn drop(&mut self) { let _ = self.0.kill(); let _ = self.0.wait(); } }
fn holder(file: &Path, cwd: &Path) -> Holder {
    Holder(Command::new("sleep").arg("60").current_dir(cwd).stdin(Stdio::from(std::fs::File::open(file).unwrap())).spawn().unwrap())
}
fn wait_for(root: &Path, pid: u32) {
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        let found = poo::procs::open_inside(&[root.to_path_buf()], Duration::from_secs(10)).unwrap();
        if found.is_some_and(|f| f.pid == pid as i32) { break; }
        assert!(Instant::now() < until, "holder never appeared");
        std::thread::yield_now();
    }
}
#[test]
fn live_descriptors_block_all_clean_modes() {
    let base = std::env::temp_dir().join(format!("poo-open-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let home = base.join("home");
    let repo = home.join("dev/repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(base.join("poo/config")).unwrap();
    let base = std::fs::canonicalize(base).unwrap();
    let home = std::fs::canonicalize(home).unwrap();
    let repo = std::fs::canonicalize(repo).unwrap();
    std::env::set_var("HOME", &home);
    std::env::set_var("POO_HOME", base.join("poo"));
    std::env::set_var("POO_CLEAN_ONLY_UNDER", &home);
    std::env::set_var("POO_NO_TELEMETRY", "1");
    std::env::remove_var("POO_STATE_DIR");
    std::env::remove_var("POO_READ_ONLY");
    let cat = catalog::load(&Config::load().unwrap());
    git(&repo, &["init", "-q"]);
    std::fs::write(repo.join("a.txt"), "a").unwrap();
    git(&repo, &["add", "a.txt"]);
    git(&repo, &["commit", "-qm", "a"]);
    let standard = CleanOptions { hot_minutes: 0, ..Default::default() };
    for (i, git_file) in [false, true, false].into_iter().enumerate() {
        let wt = home.join(format!("dev/tree{i}"));
        git(&repo, &["worktree", "add", "-q", "--detach", &wt.to_string_lossy()]);
        let gitdir = std::fs::canonicalize(poo::providers::git::git_dir(&wt).unwrap()).unwrap();
        let target = if git_file { gitdir.join("HEAD") } else { wt.join("a.txt") };
        let entry = item(&wt, &repo);
        let preview = CleanOptions { dry_run: true, ..standard.clone() };
        let cwd = base.join(format!("cwd{i}"));
        std::fs::create_dir(&cwd).unwrap();
        // An open root directory alone is not a file inside it.
        let root_holder = holder(if git_file { &gitdir } else { &wt }, &cwd);
        assert_eq!(clean::clean(&[entry.clone()], &cat, &preview).results[0].status, "would-clean");
        let h = holder(&target, &cwd);
        if i == 2 { std::fs::remove_dir(&cwd).unwrap(); }
        wait_for(if git_file { &gitdir } else { &wt }, h.0.id());
        let options = [preview, standard.clone(), CleanOptions { mode: RiskLevel::Force, ..standard.clone() }, CleanOptions { mode: RiskLevel::Danger, unattended: true, actor: "hook:test".into(), ..standard.clone() }];
        let backup_count = || std::fs::read(base.join("poo/state/backups/index.jsonl")).unwrap_or_default();
        let before = backup_count();
        for opts in options {
            let result = clean::clean(&[entry.clone()], &cat, &opts);
            let r = &result.results[0];
            let reason = r.reason.as_deref().unwrap_or("");
            assert_eq!(r.status, "skipped", "{r:?}");
            assert!(reason.contains("sleep") && reason.contains(&h.0.id().to_string()) && reason.contains(target.file_name().unwrap().to_str().unwrap()), "{r:?}");
            assert!(wt.join("a.txt").exists());
            assert!(r.warnings.iter().all(|w| !w.contains("open-file")));
            assert_eq!(backup_count(), before);
        }
        drop(h);
        let result = clean::clean(&[entry], &cat, &standard);
        assert_eq!(result.results[0].status, "cleaned", "{:?}", result.results[0]);
        assert!(!wt.exists());
        drop(root_holder);
    }
    // Start a holder after admission, while git checks dirty work during removal.
    // The wrapper waits for the fixture's child, making the late recheck deterministic.
    let wt = home.join("dev/late");
    git(&repo, &["worktree", "add", "-q", "--detach", &wt.to_string_lossy()]);
    std::fs::write(wt.join("a.txt"), "USER EDIT").unwrap();
    let stash_before = git(&repo, &["stash", "list"]);
    let branches_before = git(&repo, &["for-each-ref", "refs/heads/poo/"]);
    let force = CleanOptions { mode: RiskLevel::Force, ..standard.clone() };
    let bin = base.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let real_git = Command::new("which").arg("git").output().unwrap();
    assert!(real_git.status.success());
    let real_git = String::from_utf8(real_git.stdout).unwrap().trim().to_string();
    let wrapper = bin.join("git");
    std::fs::write(&wrapper, r#"#!/bin/sh
"$POO_TEST_GIT" "$@"
status=$?
case "$*" in
  *"status --porcelain -z"*)
    : > "$POO_TEST_SIGNAL"
    n=0
    while [ ! -f "$POO_TEST_READY" ] && [ "$n" -lt 100 ]; do /bin/sleep 0.05; n=$((n + 1)); done
    ;;
esac
exit "$status"
"#).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let signal = base.join("signal");
    let ready = base.join("ready");
    let old_path = std::env::var_os("PATH").unwrap();
    std::env::set_var("PATH", std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&old_path))).unwrap());
    std::env::set_var("POO_TEST_GIT", real_git);
    std::env::set_var("POO_TEST_SIGNAL", &signal);
    std::env::set_var("POO_TEST_READY", &ready);
    let target = wt.join("a.txt");
    let thread_base = base.clone();
    let thread = std::thread::spawn(move || {
        let until = Instant::now() + Duration::from_secs(10);
        while !signal.exists() {
            assert!(Instant::now() < until, "git wrapper was not reached");
            std::thread::sleep(Duration::from_millis(10));
        }
        let h = holder(&target, &thread_base);
        std::fs::write(ready, "ready").unwrap();
        h
    });
    let result = clean::clean(&[item(&wt, &repo)], &cat, &force);
    let h = thread.join().unwrap();
    std::env::set_var("PATH", old_path);
    let r = &result.results[0];
    assert_eq!(r.status, "skipped", "{r:?}");
    assert!(r.reason.as_deref().unwrap_or("").contains(&h.0.id().to_string()), "{r:?}");
    assert_eq!(std::fs::read_to_string(wt.join("a.txt")).unwrap(), "USER EDIT");
    assert_eq!(git(&repo, &["stash", "list"]), stash_before);
    assert_eq!(git(&repo, &["for-each-ref", "refs/heads/poo/"]), branches_before);
    drop(h);
    let result = clean::clean(&[item(&wt, &repo)], &cat, &force);
    assert_eq!(result.results[0].status, "cleaned", "{:?}", result.results[0]);

    let wt = home.join("dev/broken");
    git(&repo, &["worktree", "add", "-q", "--detach", &wt.to_string_lossy()]);
    std::fs::write(wt.join(".git"), "gitdir: /missing-gitdir-for-poo-test\n").unwrap();
    for mode in [RiskLevel::Standard, RiskLevel::Force, RiskLevel::Danger] {
        let result = clean::clean(&[item(&wt, &repo)], &cat, &CleanOptions { mode, ..standard.clone() });
        assert_eq!(result.results[0].status, "skipped", "{:?}", result.results[0]);
        assert!(result.results[0].reason.as_deref().unwrap_or("").contains("could not tell"), "{:?}", result.results[0]);
    }
    std::fs::remove_dir_all(base).unwrap();
}
