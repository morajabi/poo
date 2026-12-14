//! Live file descriptors must keep a worktree, including its separate Git directory.
#![cfg(unix)]

use poo::{catalog, clean::{self, CleanOptions}, config::Config, model::*};
use std::{path::Path, process::{Child, Command, Stdio}, time::{Duration, Instant}};

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git").args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "init.defaultBranch=main", "-c", "commit.gpgsign=false"]).args(args).current_dir(dir).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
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
        assert_eq!(clean::clean(&[entry.clone()], &cat, &preview).results[0].status, "would-clean");
        let cwd = base.join(format!("cwd{i}"));
        std::fs::create_dir(&cwd).unwrap();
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
    }
    let wt = home.join("dev/broken");
    git(&repo, &["worktree", "add", "-q", "--detach", &wt.to_string_lossy()]);
    std::fs::write(wt.join(".git"), "gitdir: /missing-gitdir-for-poo-test\n").unwrap();
    for mode in [RiskLevel::Standard, RiskLevel::Force] {
        let result = clean::clean(&[item(&wt, &repo)], &cat, &CleanOptions { mode, ..standard.clone() });
        assert_eq!(result.results[0].status, "skipped", "{:?}", result.results[0]);
        assert!(result.results[0].reason.as_deref().unwrap_or("").contains("could not tell"), "{:?}", result.results[0]);
    }
    std::fs::remove_dir_all(base).unwrap();
}
