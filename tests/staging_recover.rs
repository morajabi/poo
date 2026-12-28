//! A clean that dies after moving a worktree's ignored folders aside (before git removed the
//! worktree, or before the staging folder was handed to the reaper) must not hide them
//! forever: the next clean or `poo gc` puts back what still has a place, buries removed trees, and
//! `poo doctor` lists what it could not handle. Everything runs in a throwaway HOME and
//! POO_HOME. One test: env vars are process-wide.
#![cfg(unix)]

use poo::clean;
use poo::delete::{self, Staging};
use std::path::{Path, PathBuf};

fn staging_dirs() -> Vec<PathBuf> {
    std::fs::read_dir(delete::graveyard())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".staging-"))
        .map(|e| e.path())
        .collect()
}

/// A pid that no longer runs: a child that already exited.
fn dead_pid() -> u32 {
    let mut c = std::process::Command::new("/usr/bin/true").spawn().unwrap();
    let pid = c.id();
    c.wait().unwrap();
    pid
}

fn fill(dir: &Path) {
    std::fs::create_dir_all(dir.join("pkg")).unwrap();
    std::fs::write(dir.join("pkg/index.js"), "1").unwrap();
}

#[test]
fn an_interrupted_clean_gives_staged_folders_back() {
    let base = std::env::temp_dir().join(format!("poo-staging-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let base = std::fs::canonicalize(&base).unwrap();
    let home = base.join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::env::set_var("HOME", &home);
    std::env::set_var("POO_HOME", base.join("poo"));
    std::env::set_var("POO_CLEAN_ONLY_UNDER", &home);
    std::env::set_var("POO_NO_TELEMETRY", "1");
    std::env::set_var("POO_NO_UPDATE_CHECK", "1");
    std::env::set_var("POO_ISOLATED", "1");
    std::env::remove_var("POO_STATE_DIR");
    std::env::remove_var("POO_READ_ONLY");

    // A worktree that is still there, and one git already removed.
    let kept = home.join("dev/wt/node_modules");
    let gone = home.join("dev/removed/node_modules");
    let conflict = home.join("dev/wt/runs");
    fill(&kept);
    fill(&gone);
    fill(&conflict);
    let mut s = Staging::new(&home.join("dev/wt")).unwrap();
    s.take(&kept).unwrap();
    s.take(&gone).unwrap();
    s.take(&conflict).unwrap();
    std::fs::create_dir(&conflict).unwrap();
    std::fs::write(conflict.join("new"), "keep both").unwrap();
    assert!(!kept.exists() && !gone.exists());
    // The clean dies here: nothing commits or undoes the staging folder.
    std::mem::forget(s);
    std::fs::remove_dir_all(home.join("dev/removed")).unwrap();

    // While its clean runs, nothing touches it, and doctor does not call it a leftover.
    let dirs = staging_dirs();
    assert_eq!(dirs.len(), 1);
    assert_eq!(delete::recover_staging().restored, 0);
    assert!(delete::staging_leftovers().is_empty());
    assert!(!kept.exists());

    // Once that process is gone, `poo gc` puts the worktree's folder back and erases the one
    // whose worktree is gone.
    let manifest = dirs[0].join("poo-staging.json");
    let mut m: serde_json::Value = serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
    m["pid"] = dead_pid().into();
    std::fs::write(&manifest, serde_json::to_vec(&m).unwrap()).unwrap();
    assert_eq!(delete::staging_leftovers(), dirs, "doctor lists it until something handles it");
    clean::empty_graveyard();
    assert_eq!(std::fs::read_to_string(kept.join("pkg/index.js")).unwrap(), "1", "put back");
    assert!(!home.join("dev/removed").exists(), "not recreated");
    let trace = clean::history_of(&gone.to_string_lossy(), 10);
    assert_eq!(trace.len(), 1, "the interrupted clean never logged it: {trace:?}");
    assert_eq!(trace[0]["status"], "leftover");
    assert!(clean::history_of(&kept.to_string_lossy(), 10).is_empty(), "put back, not deleted");
    assert_eq!(std::fs::read_to_string(conflict.join("new")).unwrap(), "keep both");
    assert_eq!(delete::staging_leftovers(), dirs);
    // A name collision is not proof the old files are disposable. A later
    // run can put them back once the replacement has been moved aside.
    std::fs::rename(&conflict, conflict.with_file_name("new-runs")).unwrap();
    clean::empty_graveyard();
    assert_eq!(std::fs::read_to_string(conflict.join("pkg/index.js")).unwrap(), "1");
    assert!(staging_dirs().is_empty() && delete::pending().is_empty(), "buried and erased");
    assert!(delete::staging_leftovers().is_empty());

    // A staging folder poo cannot read is left for the user, and doctor says so.
    let odd = delete::graveyard().join(".staging-odd");
    std::fs::create_dir_all(odd.join("0")).unwrap();
    clean::empty_graveyard();
    assert!(odd.join("0").exists());
    assert_eq!(delete::staging_leftovers(), vec![odd]);

    failed_undo_keeps_the_original_and_its_backup(&home);

    let _ = std::fs::remove_dir_all(&base);
}

fn failed_undo_keeps_the_original_and_its_backup(home: &Path) {
    use poo::{catalog, config::Config, model::RiskLevel, ops, providers::git, scan};
    use std::os::unix::fs::PermissionsExt;

    let dev = home.join("example");
    let repo = dev.join("repo");
    let wt = dev.join("wt");
    std::fs::create_dir_all(&repo).unwrap();
    let run = |args: &[&str]| assert!(git::git(&repo, args, 10).is_some(), "{args:?}");
    run(&["init", "-q", "-b", "main"]);
    std::fs::write(repo.join(".gitignore"), "runs/\n").unwrap();
    run(&["add", "."]);
    run(&["-c", "user.name=test", "-c", "user.email=t@t", "commit", "-qm", "init"]);
    run(&["worktree", "add", "-q", "-b", "test", "../wt"]);
    fill(&wt.join("runs"));
    std::fs::write(git::git_dir(&wt).unwrap().join("MERGE_MSG"), "check conflicts").unwrap();

    let mut cfg = Config::default();
    cfg.backup.ignored_data = true;
    cfg.scan.min_item_bytes = 1;
    cfg.scan.hot_minutes = 0;
    cfg.scan.landed_idle_hours = 0;
    cfg.scan.pr_lookup = false;
    let cat = catalog::load(&cfg);
    let opts = scan::ScanOptions { roots: Some(vec![dev]), roots_only: true, no_providers: true, ..Default::default() };
    let report = scan::scan(&cfg, &cat, &opts);
    let id = &report.items.iter().find(|i| Path::new(&i.path) == wt).unwrap().id;
    let items = ops::resolve_ids(&report, std::slice::from_ref(id)).unwrap();

    // Another process recreates the ignored folder after staging, just before
    // a final Git check aborts removal. Rollback must not replace its files.
    let shim = home.join("git");
    std::fs::write(&shim, r#"#!/bin/sh
set -e
case " $* " in
    *" ls-files --unmerged "*)
        if [ ! -e "$WT/runs" ]; then
            mkdir "$WT/runs"
            echo replacement > "$WT/runs/new"
            echo conflict
            exit 0
        fi ;;
    *" worktree remove "*) exit 1 ;;
esac
exec "$REAL_GIT" "$@"
"#).unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var_os("PATH").unwrap();
    std::env::set_var("REAL_GIT", poo::util::which("git").unwrap());
    std::env::set_var("WT", &wt);
    std::env::set_var("PATH", std::env::join_paths(std::iter::once(home.to_path_buf()).chain(std::env::split_paths(&path))).unwrap());
    let result = clean::clean(&items, &cat, &clean::CleanOptions::from_config(&cfg, RiskLevel::Standard, false, "cli"));
    std::env::set_var("PATH", path);
    let item = &result.results[0];
    assert_eq!(item.status, "failed", "{item:?}");
    assert_eq!(std::fs::read_to_string(wt.join("runs/new")).unwrap(), "replacement\n");
    let backup = poo::backup::list().into_iter().find(|b| Path::new(&b.source) == wt).unwrap();
    assert!(item.reason.as_ref().unwrap().contains(&backup.id));
    let staged = delete::staging_leftovers().into_iter().find(|p| p.join("poo-restore.json").is_file()).unwrap();
    // Even if the worktree later disappears, its rollback data is not garbage.
    std::fs::rename(&wt, wt.with_file_name("relocated")).unwrap();
    clean::empty_graveyard();
    assert_eq!(std::fs::read_to_string(staged.join("0/pkg/index.js")).unwrap(), "1");
    assert_eq!(std::fs::read_to_string(Path::new(backup.path.as_ref().unwrap()).join("runs/pkg/index.js")).unwrap(), "1");
}
