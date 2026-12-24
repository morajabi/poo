//! A squash merge followed by a conflicting edit is only visible through the PR.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

#[test]
fn hook_recognizes_a_merged_pull_request() {
    check_hook("merged", true, false);
}

#[test]
fn hook_reuses_an_unmerged_answer() {
    check_hook("open", false, false);
}

#[test]
fn hook_leaves_commits_after_a_merge_alone() {
    check_hook("after", true, true);
}

fn check_hook(name: &str, merged: bool, after: bool) {
    let home = std::env::temp_dir().join(format!("poo-hook-{name}-{}", std::process::id()));
    fs::create_dir(&home).unwrap();
    let home = home.canonicalize().unwrap();
    let repo = home.join("repo");
    let wt = home.join("feat");
    fs::create_dir(&repo).unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(&repo)
            .env("HOME", &home)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "init.defaultBranch=main"])
            .args(args)
            .output().unwrap();
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    git(&["init", "-q"]);
    git(&["remote", "add", "origin", "https://github.com/me/proj.git"]);
    fs::write(repo.join(".gitignore"), "node_modules/\n").unwrap();
    fs::write(repo.join("package.json"), "{}").unwrap();
    fs::write(repo.join("a"), "base\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    git(&["worktree", "add", "-qb", "feat", "../feat"]);
    for text in ["one", "two"] {
        fs::write(wt.join("a"), text).unwrap();
        git(&["-C", "../feat", "commit", "-qam", text]);
    }
    let head = git(&["rev-parse", "feat"]);
    if merged {
        git(&["merge", "--squash", "feat"]);
        git(&["commit", "-qm", "feat (#7)"]);
        fs::write(repo.join("a"), "later\n").unwrap();
        git(&["commit", "-qam", "later"]);
    }
    if after {
        fs::write(wt.join("a"), "new work").unwrap();
        git(&["-C", "../feat", "commit", "-qam", "after"]);
    }

    let modules = wt.join("node_modules");
    fs::create_dir(&modules).unwrap();
    fs::write(modules.join("dep"), vec![0; 3 << 20]).unwrap();
    fs::create_dir_all(home.join(".poo/config")).unwrap();
    fs::write(home.join(".poo/config/config.toml"), "[hooks]\nnotify = false\n").unwrap();
    let gh = home.join("gh");
    let answer = if merged { format!(r#"[{{"number":7,"headRefOid":"{head}"}}]"#) } else { "[]".into() };
    fs::write(&gh, format!(r#"#!/bin/sh
echo "$*" >> "$HOME/gh.log"
echo '{answer}'
"#)).unwrap();
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
    let hook = || {
        let out = Command::new(env!("CARGO_BIN_EXE_poo"))
            .env_clear()
            .env("HOME", &home)
            .env("POO_HOME", home.join(".poo"))
            .env("PATH", format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", home.display()))
            .env("POO_ISOLATED", "1")
            .env("RAYON_NUM_THREADS", "2")
            .env("POO_NO_TELEMETRY", "1")
            .env("POO_NO_UPDATE_CHECK", "1")
            .args(["hook", "agent-done", "--agent", "codex", "--detached", "--cwd"])
            .arg(&wt)
            .output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    };
    hook();
    assert_eq!(modules.exists(), !merged || after);
    if !merged {
        let calls = fs::read_to_string(home.join("gh.log")).unwrap();
        assert_eq!(calls.matches("pr list").count(), 1);
        hook();
        assert!(modules.exists());
        assert_eq!(fs::read_to_string(home.join("gh.log")).unwrap(), calls);
    }
    fs::remove_dir_all(home).unwrap();
}
