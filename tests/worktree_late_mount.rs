#![cfg(target_os = "macos")]

use poo::catalog;
use poo::clean::{self, CleanOptions};
use poo::config::Config;
use poo::model::*;
use poo::scan::{self, ScanOptions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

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

struct Mounted(PathBuf);
impl Drop for Mounted {
    fn drop(&mut self) {
        assert!(Command::new("hdiutil").args(["detach", "-quiet", "-force"]).arg(&self.0).status().unwrap().success());
    }
}

#[test]
fn a_volume_attached_mid_batch_keeps_the_worktree_even_in_danger_mode() {
    let base = std::env::temp_dir().join(format!("poo-wt-late-mount-{}", std::process::id()));
    std::fs::create_dir(&base).unwrap();
    let base = std::fs::canonicalize(&base).unwrap();
    let home = base.join("home");
    let dev = home.join("dev");
    std::fs::create_dir_all(&dev).unwrap();
    std::fs::create_dir_all(base.join("poo/config")).unwrap();
    std::fs::write(base.join("poo/config/config.toml"), "[scan]\nmin_item_bytes = 1\n").unwrap();
    std::env::set_var("HOME", &home);
    std::env::set_var("POO_HOME", base.join("poo"));
    std::env::set_var("POO_CLEAN_ONLY_UNDER", &home);
    std::env::set_var("POO_NO_TELEMETRY", "1");
    std::env::remove_var("POO_STATE_DIR");
    std::env::remove_var("POO_READ_ONLY");
    let cfg = Config::load().unwrap();
    let cat = catalog::load(&cfg);

    let repo = dev.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join(".gitignore"), "cache/\nnode_modules/\n").unwrap();
    std::fs::write(repo.join("a.txt"), "one\n").unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "init"]);
    let wt = dev.join("wt");
    git(&repo, &["worktree", "add", "-q", "-b", "feat", &wt.to_string_lossy()]);

    git(&repo, &["config", "user.name", "t"]);
    git(&repo, &["config", "user.email", "t@t"]);
    std::fs::write(wt.join("a.txt"), "edited\n").unwrap();
    std::fs::create_dir(wt.join("node_modules")).unwrap();
    std::fs::write(wt.join("node_modules/file"), "ignored").unwrap();
    let first = dev.join("first");
    git(&repo, &["worktree", "add", "-q", "-b", "first", &first.to_string_lossy()]);

    git(&repo, &["worktree", "lock", "--reason", "keep me", &wt.to_string_lossy()]);
    let opts = ScanOptions { roots: Some(vec![dev]), roots_only: true, no_providers: true, ..Default::default() };
    let report = scan::scan(&cfg, &cat, &opts);
    let item = |path: &Path| report.items.iter().find(|i| Path::new(&i.path) == path).unwrap().clone();
    let items = [item(&first), item(&wt)];
    let img = base.join("v.dmg");
    let created = Command::new("hdiutil").args(["create", "-quiet", "-size", "10m", "-fs", "APFS", "-volname", "PooTest"])
        .arg(&img).status().is_ok_and(|s| s.success());
    if !created {
        eprintln!("could not create test image; skipping");
        std::fs::remove_dir_all(&base).unwrap();
        return;
    }
    // Refuse removal so a missed check cannot erase the image, and exercise Git failure too.
    let shim = base.join("git");
    std::fs::write(&shim, r#"#!/bin/sh
set -e
case " $* " in
    *" worktree remove "*"$WT"*) echo "refused by test" >&2; exit 1 ;;
    *" ls-files --others --exclude-standard "*) [ "$MOUNT" = "$WT/data" ] || exec "$REAL_GIT" "$@" ;;
    *" stash push "*) [ "$MOUNT" != "$WT/data" ] || exec "$REAL_GIT" "$@" ;;
    *" ls-files --unmerged "*) [ ! -d "$WT/node_modules" ] || exec "$REAL_GIT" "$@" ;;
    *) exec "$REAL_GIT" "$@" ;;
esac
if [ -n "$MOUNT" ] && [ ! -d "$MOUNT" ]; then
    mkdir "$MOUNT"
    hdiutil attach -quiet -nobrowse -mountpoint "$MOUNT" "$IMAGE"
    printf precious > "$MOUNT/data.txt"
fi
exec "$REAL_GIT" "$@"
"#).unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var_os("PATH").unwrap();
    std::env::set_var("REAL_GIT", poo::util::which("git").unwrap());
    std::env::set_var("WT", &wt);
    std::env::set_var("IMAGE", &img);
    std::env::set_var("PATH", std::env::join_paths(std::iter::once(base.clone()).chain(std::env::split_paths(&path))).unwrap());
    let danger = CleanOptions { mode: RiskLevel::Danger, ..Default::default() };
    let assert_locked = || assert!(git(&repo, &["worktree", "list", "--porcelain"]).contains("locked keep me"));
    for relative in ["data", "node_modules/vol", "cache"] {
        let batch = if relative == "data" {
            // Mount before Git lists untracked files so the stash would take data.txt.
            &items[1..]
        } else if relative == "cache" {
            // The edit is stashed. Trigger the conflict check after staging moves node_modules.
            let gd = PathBuf::from(git(&wt, &["rev-parse", "--absolute-git-dir"]));
            std::fs::write(gd.join("MERGE_MSG"), "merge").unwrap();
            &items[1..]
        } else {
            &items[..]
        };
        let mount = wt.join(relative);
        std::env::set_var("MOUNT", &mount);
        let res = clean::clean(batch, &cat, &danger);
        std::env::remove_var("MOUNT");
        let mounted = Mounted(mount.clone());
        if batch.len() == 2 {
            assert_eq!(res.results[0].status, "cleaned", "{:?}", res.results[0]);
        }
        let reason = format!("another volume is mounted at {relative}/");
        let r = res.results.last().unwrap();
        assert_eq!(r.status, "failed", "{:?}", r);
        assert!(r.reason.as_deref().unwrap().contains(&reason), "{:?}", r);
        assert_locked();
        assert_eq!(std::fs::read_to_string(mount.join("data.txt")).unwrap(), "precious");
        assert!(wt.join("a.txt").exists());
        assert!(wt.join("node_modules/file").exists());

        let dry = clean::clean(&items[1..], &cat, &CleanOptions { dry_run: true, ..danger.clone() });
        let r = &dry.results[0];
        assert_eq!(r.status, "skipped", "{:?}", r);
        assert!(r.reason.as_deref().unwrap().contains(&reason), "{:?}", r);
        drop(mounted);
    }
    let refused = clean::clean(&items[1..], &cat, &danger);
    std::env::set_var("PATH", path);
    let r = &refused.results[0];
    assert!(r.reason.as_deref().unwrap().contains("refused by test"), "{:?}", r);
    assert_locked();
    let res = clean::clean(&items[1..], &cat, &danger);
    assert_eq!(res.results[0].status, "cleaned", "{:?}", res.results[0]);
    std::fs::remove_dir_all(&base).unwrap();
}
