//! Agent stops check the linked worktree's own Git state and merged pull requests.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

fn run_git(home: &Path, repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(repo)
        .env("HOME", home)
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "init.defaultBranch=main"])
        .args(args)
        .output().unwrap();
    assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn run_poo(home: &Path, wt: &Path, args: &[&str], read_only: bool) {
    let out = Command::new(env!("CARGO_BIN_EXE_poo"))
        .env_clear()
        .env("HOME", home)
        .env("POO_HOME", home.join(".poo"))
        .env("POO_CLEAN_ONLY_UNDER", home)
        .env("PATH", format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", home.display()))
        .envs([("POO_ISOLATED", "1"), ("RAYON_NUM_THREADS", "2"), ("POO_NO_TELEMETRY", "1"), ("POO_NO_UPDATE_CHECK", "1")])
        .envs(read_only.then_some(("POO_READ_ONLY", "1")))
        .args(args)
        .arg(wt)
        .output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn bare_worktree_stops_wait_for_paused_git_operations() {
    let home = std::env::temp_dir().join(format!("poo-hook-bare-{}", std::process::id()));
    fs::create_dir_all(home.join(".poo/config")).unwrap();
    let home = home.canonicalize().unwrap();
    fs::write(home.join(".poo/config/config.toml"), "[hooks]\nnotify = false\n[scan]\npr_lookup = false\n").unwrap();
    let git = |args: &[&str]| run_git(&home, &home, args);
    git(&["init", "-q", "repo"]);
    git(&["-C", "repo", "commit", "-qm", "base", "--allow-empty"]);
    git(&["-C", "repo", "checkout", "-qb", "integration"]);
    fs::write(home.join("repo/work"), "landed only on the default branch").unwrap();
    git(&["-C", "repo", "add", "work"]);
    git(&["-C", "repo", "commit", "-qm", "integration work"]);
    git(&["clone", "-q", "--bare", "repo", "store.git"]);
    git(&["-C", "store.git", "worktree", "add", "-qb", "topic", "../trees/topic", "integration"]);
    let wt = home.join("trees/topic");
    let head = git(&["-C", "trees/topic", "rev-parse", "HEAD"]);
    let stop = |dir: &Path| run_poo(&home, dir, &["hook", "agent-done", "--agent", "codex", "--detached", "--cwd"], false);
    let pending = home.join(".poo/state/hook-worktrees");
    let entries = || fs::read_dir(&pending).unwrap().map(|e| e.unwrap().path()).collect::<Vec<_>>();

    run_poo(&home, &wt, &["scan", "--json", "--full", "--root"], false);
    let report: poo::model::Report = serde_json::from_slice(&fs::read(home.join(".poo/state/report.json")).unwrap()).unwrap();
    let item = report.items.iter().find(|i| Path::new(&i.path) == wt).unwrap();
    assert_eq!(item.repo.as_deref(), home.join("store.git").to_str());
    assert_eq!(item.meta["branch"], "topic");
    assert_eq!(item.meta["checkout_head"], head);
    assert_eq!(item.meta["default_branch"], "integration");
    assert_eq!(item.meta["merged"], true);

    // Nothing needs cleaning here. Only a paused operation should defer the stop.
    for detached in [false, true] {
        if detached {
            git(&["-C", "trees/topic", "checkout", "-q", "--detach", "HEAD"]);
        }
        git(&["-C", "trees/topic", "bisect", "start"]);
        stop(&wt);
        let files = entries();
        assert_eq!(files.len(), 1);
        let entry: serde_json::Value = serde_json::from_slice(&fs::read(&files[0]).unwrap()).unwrap();
        assert_eq!(entry["tree"]["head"], head);
        assert_eq!(entry["tree"]["branch"].as_str(), (!detached).then_some("topic"));
        assert_eq!(entry["tree"]["repo"].as_str(), home.join("store.git").to_str());
        git(&["-C", "trees/topic", "bisect", "reset"]);
        if detached {
            stop(&wt);
        } else {
            // Same commit, different branch. Drop the pending stop even when
            // the checkout is too hot to retry a cleanup.
            git(&["-C", "trees/topic", "checkout", "-qb", "next"]);
            stop(&home.join("repo"));
        }
        assert!(entries().is_empty());
    }
    // An unreadable HEAD must not queue a cleanup for another checkout.
    git(&["-C", "trees/topic", "symbolic-ref", "HEAD", "refs/heads/missing"]);
    stop(&wt);
    assert!(entries().is_empty());
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn read_only_hook_reports_a_preview() {
    check_hook("read-only", true, false);
}

#[test]
fn hook_recognizes_a_merged_pull_request() {
    // A squash merge followed by a conflicting edit is only visible through the PR.
    check_hook("merged", true, false);
    check_hook("open", false, false);
    check_hook("after", true, true);
    check_hook("parent", true, false);
    check_hook("no-default", true, false);
    check_hook("wrong-fork", true, false);
    check_hook("wrong-base", true, false);
    check_hook("wrong-target", true, false);
    check_hook("disabled", true, false);
}

fn check_hook(name: &str, merged: bool, after: bool) {
    let home = std::env::temp_dir().join(format!("poo-hook-{name}-{}", std::process::id()));
    fs::create_dir_all(home.join(".poo/config")).unwrap();
    let home = home.canonicalize().unwrap();
    let repo = home.join("repo");
    let wt = home.join("feat");
    fs::create_dir(&repo).unwrap();
    let git = |args: &[&str]| run_git(&home, &repo, args);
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
    fs::write(home.join(".poo/config/config.toml"), "[hooks]\nnotify = false\n").unwrap();
    let gh = home.join("gh");
    let fork = matches!(name, "parent" | "no-default" | "wrong-fork" | "wrong-base" | "wrong-target");
    if name == "no-default" {
        git(&["branch", "-m", "main", "integration"]);
    }
    let target = if fork { "org/upstream" } else { "me/proj" };
    let base = if fork { "stable" } else { "main" };
    let origin = if name == "wrong-fork" { "other/proj" } else { "me/proj" };
    let got_base = if name == "wrong-base" { "release" } else { base };
    if name == "disabled" {
        fs::write(home.join(".poo/config/config.toml"), "[hooks]\nnotify = false\n[scan]\npr_lookup = false\n").unwrap();
    }
    let metadata = serde_json::json!({"full_name":"me/proj", "default_branch":"main", "fork":fork,
        "parent":{"full_name":target, "default_branch":base}});
    let got_target = if name == "wrong-target" { "wrong/upstream" } else { target };
    let answer = if merged { serde_json::json!([{
        "number":7, "merged_at":"2026-01-01T00:00:00Z",
        "base":{"ref":got_base, "repo":{"full_name":got_target}},
        "head":{"ref":"feat", "repo":{"full_name":origin}, "sha":head}
    }]) } else { serde_json::json!([]) };
    fs::write(&gh, format!(r#"#!/bin/sh
echo "$*" >> "$HOME/gh.log"
case "$*" in
    "api --hostname github.com repos/me/proj") echo '{metadata}' ;;
    *"--paginate --method GET repos/{target}/pulls -f state=closed -f head=me:feat -f base={base}") echo '[]'; echo '{answer}' ;;
    *) echo '[]' ;;
esac
"#)).unwrap();
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
    let read_only = name == "read-only";
    let run = |args: &[&str]| run_poo(&home, &wt, args, read_only);
    let hook = || run(&["hook", "agent-done", "--agent", "codex", "--detached", "--cwd"]);
    if name == "parent" {
        run(&["scan", "--json", "--full", "--root"]);
        let report: poo::model::Report = serde_json::from_slice(&fs::read(home.join(".poo/state/report.json")).unwrap()).unwrap();
        let tree = report.items.iter().find(|i| i.path == wt.to_str().unwrap()).unwrap();
        assert_eq!(tree.meta["landed_in"], target);
        assert_eq!(tree.meta["default_branch"], "main");
        assert_eq!(tree.meta["merged"], true);
        assert_eq!(tree.meta["pr"], 7);
        // Disabling lookups also disables positive answers already cached by a scan.
        fs::write(home.join(".poo/config/config.toml"), "[hooks]\nnotify = false\n[scan]\npr_lookup = false\n").unwrap();
        hook();
        assert!(modules.exists());
        fs::write(home.join(".poo/config/config.toml"), "[hooks]\nnotify = false\n").unwrap();
    }
    let report_path = home.join(".poo/state/report.json");
    let before = read_only.then(|| {
        run(&["scan", "--json", "--full", "--root"]);
        fs::read(&report_path).unwrap()
    });
    hook();
    assert_eq!(modules.exists(), read_only || !merged || after || name.starts_with("wrong-") || name == "disabled", "{name}");
    if let Some(before) = before {
        let log = fs::read_to_string(home.join(".poo/state/hooks.log")).unwrap();
        assert!(log.contains("dry run would free") && log.contains("1 eligible"), "{log}");
        assert!(!log.contains("freed") && !log.contains("cleaned"), "{log}");
        assert!(fs::read(report_path).unwrap() == before, "a read-only hook changed the saved report");
        assert!(!home.join(".poo/state/hook-worktrees").exists());
    }
    if name == "disabled" {
        assert!(!home.join("gh.log").exists());
    }
    if name == "parent" {
        // A later commit on the same branch invalidates a cached positive answer.
        fs::write(wt.join("a"), "different change").unwrap();
        git(&["-C", "../feat", "commit", "-qam", "reused"]);
        fs::create_dir(&modules).unwrap();
        fs::write(modules.join("dep"), vec![0; 3 << 20]).unwrap();
        hook();
        assert!(modules.exists());
        // The first commit's contents were replaced before the squash.
        // This older checkout is zero commits ahead, but it never landed.
        git(&["-C", "../feat", "checkout", "-q", "-B", "feat", "HEAD~2"]);
        assert_eq!(fs::read_to_string(wt.join("a")).unwrap(), "one");
        hook();
        assert!(modules.exists());
        assert_eq!(fs::read_to_string(home.join("gh.log")).unwrap().matches("org/upstream/pulls").count(), 1);
    }
    if !merged {
        let calls = fs::read_to_string(home.join("gh.log")).unwrap();
        assert_eq!(calls.matches("/pulls").count(), 1);
        hook();
        assert!(modules.exists());
        assert_eq!(fs::read_to_string(home.join("gh.log")).unwrap(), calls);
    }
    fs::remove_dir_all(home).unwrap();
}
