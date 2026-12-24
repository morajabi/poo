//! Agent stops in linked worktrees under throwaway homes.
#![cfg(unix)]

use poo::schedule::RunLock;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "init.defaultBranch=main", "-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {:?}: {}", args, String::from_utf8_lossy(&out.stderr));
}

fn setup(name: &str) -> (PathBuf, PathBuf) {
    let home = std::env::temp_dir().canonicalize().unwrap().join(format!("poo-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let repo = home.join("dev/app");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(home.join(".poo/config")).unwrap();
    std::fs::write(home.join(".poo/config/config.toml"), "[hooks]\nnotify = false\n").unwrap();
    std::fs::write(repo.join("package.json"), "{\"name\":\"app\"}\n").unwrap();
    std::fs::write(repo.join(".gitignore"), "node_modules/\n").unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "base"]);
    (home, repo)
}

#[test]
fn hook_waits_for_a_running_clean() {
    let (home, repo) = setup("hook");
    let wt = home.join("dev/app-wt");
    // A worktree whose work landed (nothing past main), with build output in it.
    git(&repo, &["worktree", "add", "-q", "-b", "feat", wt.to_str().unwrap()]);
    let deps = wt.join("node_modules/left-pad");
    std::fs::create_dir_all(&deps).unwrap();
    std::fs::write(deps.join("index.js"), vec![b'x'; 1 << 20]).unwrap();

    std::env::set_var("POO_HOME", home.join(".poo"));
    let log_path = home.join(".poo/state/hooks.log");

    // Another clean holds the run lock and finishes a moment after the hook starts.
    let out = hook_behind_a_clean(&home, &wt, || {});
    let log = std::fs::read_to_string(&log_path).unwrap_or_default();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    // A slow start adds "(running for 6s)" before "to finish".
    assert!(log.contains("app-wt: waiting for the scheduled clean `guard`"), "the hook did not wait for the clean ahead of it: {}", log);
    assert!(log.contains("(1 cleaned, 0 skipped)"), "{}", log);
    assert!(!wt.join("node_modules").exists(), "the worktree's build output is still there: {}", log);

    // Work that lands on the branch while the hook waits is not landed: the hook decides
    // again once it has the lock and leaves the worktree alone.
    let wt2 = home.join("dev/app-wt2");
    git(&repo, &["worktree", "add", "-q", "-b", "feat2", wt2.to_str().unwrap()]);
    let deps = wt2.join("node_modules/left-pad");
    std::fs::create_dir_all(&deps).unwrap();
    std::fs::write(deps.join("index.js"), vec![b'x'; 1 << 20]).unwrap();
    let during = wt2.clone();
    let out = hook_behind_a_clean(&home, &wt2, move || {
        std::fs::write(during.join("feature.txt"), "new work\n").unwrap();
        git(&during, &["add", "feature.txt"]);
        git(&during, &["commit", "-q", "-m", "new work"]);
    });
    let log = std::fs::read_to_string(&log_path).unwrap_or_default();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(log.contains("new work arrived while waiting; left alone"), "{}", log);
    assert!(wt2.join("node_modules").exists(), "the hook cleaned a worktree whose work has not landed: {}", log);
    let _ = std::fs::remove_dir_all(&home);
}

fn hook(home: &Path, agent: &str, wt: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_poo"));
    cmd
        .args(["hook", "agent-done", "--agent", agent, "--cwd", wt.to_str().unwrap(), "--detached"])
        .env("HOME", home)
        .env("POO_HOME", home.join(".poo"))
        .env("POO_NO_UPDATE_CHECK", "1")
        .env("POO_NO_TELEMETRY", "1");
    cmd
}

/// Runs the hook for `wt` while another clean holds the run lock. Once the hook says it is
/// waiting, the holder runs `during` and lets go.
fn hook_behind_a_clean(home: &Path, wt: &Path, during: impl FnOnce() + Send + 'static) -> std::process::Output {
    let held = RunLock::try_acquire("schedule:guard").expect("lock");
    let log_path = home.join(".poo/state/hooks.log");
    let mark = format!("{}: waiting for", wt.file_name().unwrap().to_string_lossy());
    let releaser = std::thread::spawn(move || {
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(60) && !std::fs::read_to_string(&log_path).unwrap_or_default().contains(&mark) {
            std::thread::sleep(Duration::from_millis(50));
        }
        during();
        drop(held);
    });
    let out = hook(home, "claude", wt).output().unwrap();
    releaser.join().unwrap();
    out
}

#[test]
fn hook_rechecks_worktrees_left_alone() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    let (home, repo) = setup("recheck");
    let config = home.join(".poo/config/config.toml");
    let list = home.join(".poo/state/hook-worktrees");
    let log = home.join(".poo/state/hooks.log");
    let build = |wt: &Path| {
        fs::create_dir_all(wt.join("node_modules")).unwrap();
        fs::write(wt.join("node_modules/x"), vec![b'x'; 1 << 20]).unwrap();
    };
    let add = |name: &str| {
        let wt = home.join("dev/trees").join(name);
        git(&repo, &["worktree", "add", "-qb", name, wt.to_str().unwrap()]);
        fs::write(wt.join(name), "work").unwrap();
        git(&wt, &["add", name]);
        git(&wt, &["commit", "-qm", name]);
        build(&wt);
        wt
    };
    let age = |wt: &Path| {
        let old = std::time::SystemTime::now() - Duration::from_secs(7200);
        for path in ["node_modules/x", "node_modules"] {
            fs::File::open(wt.join(path)).unwrap().set_modified(old).unwrap();
        }
    };
    let stop = |agent: &str, wt: &Path| {
        let out = hook(&home, agent, wt).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    };
    fs::write(&config, "disabled_rules = [\"git.worktrees\"]\n[hooks]\nnotify = false\n").unwrap();
    let a = add("a");
    let out = hook(&home, "codex", &a).env("POO_READ_ONLY", "1").output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!list.exists());
    let b = add("b");
    for wt in [&a, &b] {
        age(wt);
        stop("codex", wt);
    }
    git(&repo, &["merge", "--ff-only", "a"]);
    fs::write(a.join("a"), "editing").unwrap();
    stop("codex", &b);
    assert!(a.join("node_modules").exists());
    git(&a, &["restore", "a"]);
    stop("codex", &repo);
    stop("codex", &repo);
    assert!(!a.join("node_modules").exists());
    assert!(b.join("node_modules").exists());

    assert_eq!(fs::read_dir(&list).unwrap().count(), 1);
    fs::write(a.join("a"), "more work").unwrap();
    git(&a, &["commit", "-qam", "more"]);
    build(&a);
    stop("codex", &a);
    fs::write(&config, "[hooks]\nnotify = false\non_agent_done = \"always\"\n").unwrap();
    stop("claude", &repo);
    stop("claude", &repo);
    assert!(b.join("node_modules").exists());
    git(&repo, &["merge", "--ff-only", "a"]);
    stop("codex", &b);
    assert!(a.join("node_modules").exists());
    assert!(fs::read_to_string(&log).unwrap().ends_with("work not landed yet; left alone\n"));
    age(&a);
    let chmod = |path: &Path, mode| fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    chmod(&a, 0);
    stop("codex", &b);
    chmod(&a, 0o755);
    chmod(&list, 0o555);
    stop("codex", &b);
    chmod(&list, 0o755);
    assert!(!a.join("node_modules").exists());
    fs::remove_dir_all(home.join("dev/trees")).unwrap();
    git(&repo, &["init", "-q", "--separate-git-dir=../metadata", b.to_str().unwrap()]);
    stop("codex", &b);
    stop("codex", &repo);
    assert!(!fs::read_dir(&list).unwrap().any(|e| fs::read_to_string(e.unwrap().path()).unwrap() == b.to_string_lossy()));
    assert_eq!(fs::read_dir(&list).unwrap().count(), 0);

    let trees = ["one", "two", "three"].map(add);
    for wt in &trees {
        age(wt);
        stop("codex", wt);
    }
    git(&repo, &["merge", "--no-edit", "one", "two", "three"]);
    let newest = || fs::read_dir(&list).unwrap().map(|e| e.unwrap().metadata().unwrap().modified().unwrap()).max().unwrap();
    let before = newest();
    let out = hook(&home, "codex", &repo).env("POO_READ_ONLY", "1").output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(fs::read_dir(&list).unwrap().count(), 3);
    assert_eq!(newest(), before);
    fs::write(&config, "[hooks]\nnotify = false\nremove_landed_worktrees = true\n[scan]\nhot_minutes = 0\nlanded_idle_hours = 0\n").unwrap();
    fs::write(trees[0].join("untracked"), "keep").unwrap();
    for n in 1..=3 {
        stop("codex", &repo);
        assert!(trees.iter().filter(|wt| !wt.exists()).count() <= n);
    }
    assert!(trees[0].join("untracked").exists());
    assert!(trees[0].join("node_modules").exists());
    assert!(!trees[1].exists() && !trees[2].exists());
    fs::remove_dir_all(home).unwrap();
}
