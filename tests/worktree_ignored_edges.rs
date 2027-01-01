//! Edge cases of backing up a worktree's ignored data (backup.ignored_data) before removing
//! it, each one a way data could go with no backup: small files with the config backup off,
//! folders poo cannot read, what a checkout inside an ignored folder ignores. Also what the
//! messages name, what the option off does, and restoring once the worktree is gone.
//! Everything runs in a throwaway HOME and POO_HOME. One test: env vars are process-wide.
#![cfg(unix)]

use poo::catalog;
use poo::clean::{self, CleanOptions};
use poo::config::Config;
use poo::model::*;
use poo::scan::{self, ScanOptions};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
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

fn item_at(report: &Report, p: &Path) -> Item {
    let p = p.to_string_lossy();
    report.items.iter().find(|i| i.path == p).unwrap_or_else(|| panic!("no item for {}", p)).clone()
}

fn write(p: &Path, bytes: usize) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, vec![7u8; bytes]).unwrap();
}

fn worktree(repo: &Path, at: &Path, branch: &str) {
    git(repo, &["worktree", "add", "-q", "-b", branch, &at.to_string_lossy()]);
}

#[test]
fn ignored_data_edges_keep_or_back_up_the_data() {
    let base = std::env::temp_dir().join(format!("poo-ignored-edges-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let base = std::fs::canonicalize(&base).unwrap();
    let home = base.join("home");
    let dev = home.join("dev");
    for d in [&dev, &base.join("poo/config")] {
        std::fs::create_dir_all(d).unwrap();
    }
    // A 200 KB budget; git.ignored reports folders over 100 KB.
    std::fs::write(
        base.join("poo/config/config.toml"),
        "[scan]\nmin_item_bytes = 1\n\n[backup]\nmax_total_bytes = 200000\n\n[rule_overrides.\"git.ignored\".params]\nmin_bytes = 100000\n",
    )
    .unwrap();
    std::env::set_var("HOME", &home);
    std::env::set_var("POO_HOME", base.join("poo"));
    std::env::set_var("POO_CLEAN_ONLY_UNDER", &home);
    std::env::set_var("POO_NO_TELEMETRY", "1");
    std::env::set_var("POO_NO_UPDATE_CHECK", "1");
    std::env::set_var("POO_ISOLATED", "1");
    std::env::remove_var("POO_STATE_DIR");
    std::env::remove_var("POO_READ_ONLY");
    let cfg = Config::load().unwrap();
    let cat = catalog::load(&cfg);
    assert!(cat.errors.is_empty(), "{:?}", cat.errors);
    // On, with the config backup off; and both off.
    let mut on = cfg.clone();
    on.backup.config_files = false;
    on.backup.ignored_data = true;
    let mut off = cfg.clone();
    off.backup.config_files = false;
    off.backup.ignored_data = false;
    let root = unsafe { libc::geteuid() } == 0;

    let repo = dev.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    std::fs::write(repo.join(".gitignore"), "*.sav\nruns/\nlocked/\nvendor/\nbig/\nnotes/\nscratch/\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "init"]);

    // Small: a 100 KB save, under max_file_bytes. With the config backup off, nothing else
    // saves it.
    let small = dev.join("wt-small");
    worktree(&repo, &small, "small");
    write(&small.join("game.sav"), 100_000);
    // Locked: a folder poo cannot read.
    let locked = dev.join("wt-locked");
    worktree(&repo, &locked, "locked");
    write(&locked.join("runs/ok/r.bin"), 1000);
    write(&locked.join("locked/inner/secret.bin"), 2000);
    std::fs::set_permissions(locked.join("locked/inner"), std::fs::Permissions::from_mode(0o300)).unwrap();
    // Nested: a clone with no work in an ignored vendor/, holding data its own git ignores.
    let nested = dev.join("wt-nested");
    worktree(&repo, &nested, "nested");
    std::fs::create_dir_all(nested.join("vendor")).unwrap();
    git(&nested.join("vendor"), &["clone", "-q", &repo.to_string_lossy(), "lib"]);
    let lib = nested.join("vendor/lib");
    std::fs::write(lib.join(".git/info/exclude"), "experiment/\n").unwrap();
    write(&lib.join("experiment/run.dat"), 3000);
    // Over: more than the budget in big/, and notes/ after it.
    let over = dev.join("wt-over");
    worktree(&repo, &over, "over");
    write(&over.join("big/a.bin"), 300_000);
    std::fs::create_dir_all(over.join("notes")).unwrap();
    std::fs::write(over.join("notes/plan.md"), "important\n").unwrap();
    // Off: a note and a 300 KB scratch folder git.ignored reports.
    let plain = dev.join("wt-off");
    worktree(&repo, &plain, "off");
    std::fs::create_dir_all(plain.join("notes")).unwrap();
    std::fs::write(plain.join("notes/plan.md"), "important\n").unwrap();
    write(&plain.join("scratch/state.db"), 300_000);

    let opts = ScanOptions { roots: Some(vec![dev.clone()]), roots_only: true, no_providers: true, ..Default::default() };
    let report = scan::scan(&on, &cat, &opts);
    let force = CleanOptions { mode: RiskLevel::Force, backup: on.backup.clone(), ..Default::default() };

    // 1. Config backup off: the small save is data, named by the scan and backed up.
    let is = item_at(&report, &small);
    let roots = is.meta.get("ignored_data").map(|d| d["roots"].to_string()).unwrap_or_default();
    assert!(roots.contains("game.sav"), "{:?}", is.meta);
    let res = clean::clean(&[is], &cat, &force);
    assert_eq!(res.results[0].status, "cleaned", "{:?}", res.results[0]);
    assert!(!small.exists());
    let backup = poo::backup::list().into_iter().find(|b| b.source == small.to_string_lossy()).expect("a backup of wt-small");
    let saved = Path::new(backup.path.as_deref().unwrap());
    assert_eq!(std::fs::metadata(saved.join("game.sav")).unwrap().len(), 100_000);

    // Restore once the worktree is gone: the plain restore says where the files are and how
    // to put them back; --to puts them into the recreated checkout.
    let err = poo::backup::restore(&backup.id, None).unwrap_err().to_string();
    assert!(err.contains("--to") && err.contains(&backup.id), "{}", err);
    let again = dev.join("wt-small-again");
    worktree(&repo, &again, "small-again");
    let (msg, n) = poo::backup::restore(&backup.id, Some(&again)).unwrap();
    assert_eq!(n, 1, "{}", msg);
    assert_eq!(std::fs::metadata(again.join("game.sav")).unwrap().len(), 100_000);
    assert!(poo::backup::restore(&backup.id, Some(&dev.join("missing"))).is_err());

    // 2. A folder poo cannot read cannot be backed up: the worktree stays.
    if !root {
        let il = item_at(&report, &locked);
        let risk = il.risks.iter().find(|r| r.tag == "ignored-data").unwrap_or_else(|| panic!("{:?}", il.risks));
        assert!(risk.message.contains("cannot read") && risk.message.contains("locked/"), "{}", risk.message);
        let mut stale = il.clone();
        stale.risks.retain(|r| r.tag != "ignored-data");
        stale.tier = Tier::Cold;
        let res = clean::clean(&[stale], &cat, &force);
        assert_eq!(res.results[0].status, "skipped", "{:?}", res.results[0]);
        let why = res.results[0].reason.clone().unwrap();
        assert!(why.contains("locked/") && why.contains("--dangerously-include-protected"), "{}", why);
    }
    std::fs::set_permissions(locked.join("locked/inner"), std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(locked.join("locked/inner/secret.bin").is_file());

    // 3. What a checkout inside an ignored folder ignores is backed up with the rest.
    let inn = item_at(&report, &nested);
    assert!(!inn.risks.iter().any(|r| r.tag == "ignored-data" || r.tag == "nested-checkout"), "{:?}", inn.risks);
    let res = clean::clean(&[inn], &cat, &force);
    assert_eq!(res.results[0].status, "cleaned", "{:?}", res.results[0]);
    assert!(!nested.exists());
    let backup = poo::backup::list().into_iter().find(|b| b.source == nested.to_string_lossy()).expect("a backup of wt-nested");
    assert!(Path::new(backup.path.as_deref().unwrap()).join("vendor/lib/experiment/run.dat").is_file());

    // 4. Over the budget: the messages name every folder that goes, not only the first.
    let io = item_at(&report, &over);
    let risk = io.risks.iter().find(|r| r.tag == "ignored-data").unwrap_or_else(|| panic!("{:?}", io.risks));
    assert!(risk.message.contains("big/") && risk.message.contains("notes/"), "{}", risk.message);
    let mut stale = io.clone();
    stale.risks.retain(|r| r.tag != "ignored-data");
    stale.tier = Tier::Cold;
    let res = clean::clean(&[stale], &cat, &force);
    assert_eq!(res.results[0].status, "skipped", "{:?}", res.results[0]);
    let why = res.results[0].reason.clone().unwrap();
    assert!(why.contains("big/") && why.contains("notes/"), "{}", why);
    assert!(over.join("notes/plan.md").is_file());
    // On, a git.ignored folder is not build output: checkouts inside it are looked for.
    let ip = item_at(&report, &plain);
    let arts = |i: &Item| -> Vec<String> { i.meta.get("artifacts").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default() };
    assert!(!arts(&ip).iter().any(|p| p.ends_with("scratch")), "{:?}", arts(&ip));

    // 5. Both off: an unexplained folder is still checked for nested repositories.
    // Plain scratch data goes with the worktree and both the scan and the clean say so.
    let report = scan::scan(&off, &cat, &opts);
    let ip = item_at(&report, &plain);
    assert!(!arts(&ip).iter().any(|p| p.ends_with("scratch")), "{:?}", arts(&ip));
    assert!(!ip.risks.iter().any(|r| r.tag == "ignored-data"), "{:?}", ip.risks);
    let shown = ip.safeguards.iter().find(|s| s.starts_with("Erases")).unwrap_or_else(|| panic!("{:?}", ip.safeguards));
    assert!(shown.contains("notes/") && shown.contains("scratch/"), "{}", shown);
    let before = poo::backup::list().len();
    let res = clean::clean(&[ip], &cat, &CleanOptions { mode: RiskLevel::Force, backup: off.backup.clone(), ..Default::default() });
    assert_eq!(res.results[0].status, "cleaned", "{:?}", res.results[0]);
    let note = res.results[0].notes.iter().find(|n| n.starts_with("erased")).unwrap_or_else(|| panic!("{:?}", res.results[0].notes));
    assert!(note.contains("notes/") && note.contains("backup.ignored_data"), "{}", note);
    assert_eq!(poo::backup::list().len(), before);
    assert!(!plain.exists());

    // 6. The outer Git can report a whole ignored subtree containing a different
    // repository. Older reports put both the unexplained and the .cache folder
    // among the artifacts, skipping them even at clean time.
    std::fs::write(repo.join(".gitignore"), "scratch/\n.cache/lint/\n").unwrap();
    std::fs::write(repo.join("package.json"), "{}").unwrap();
    std::fs::write(repo.join("fixture.key"), "checked in").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "ignored build outputs"]);
    let [unknown, bare, unusual, credential, modules, ordinary] = ["unknown", "bare", "unusual", "credential", "modules", "ordinary"].map(|name| {
        let wt = dev.join(format!("wt-{name}"));
        worktree(&repo, &wt, name);
        write(&wt.join(".cache/lint/index"), 1000);
        wt
    });
    write(&unknown.join("scratch/state"), 300_000);
    write(&ordinary.join(".cache/lint/.env.example"), 100);
    write(&ordinary.join(".cache/lint/node_modules/lib/test.key"), 100);
    let old = scan::scan(&off, &cat, &opts);
    assert_eq!(item_at(&old, &unknown.join("scratch")).rule, "git.ignored");
    assert!(!item_at(&old, &ordinary).risks.iter().any(|r| r.tag == "credential"));
    git(&unknown, &["init", "-q", "scratch/inner"]);
    write(&unknown.join("scratch/inner/work"), 100);
    git(&bare, &["init", "-q", "--bare", ".cache/lint/archive"]);
    write(&unusual.join(".cache/lint/checkout/.GIT/HEAD"), 100);
    write(&credential.join(".cache/lint/signing.key"), 100);
    std::fs::create_dir_all(modules.join(".cache/lint/go/cache/download")).unwrap();
    write(&modules.join(".cache/lint/go/example.com/pkg@v1.0.0/local.go"), 100);
    let fresh = scan::scan(&off, &cat, &opts);
    for (wt, folder, tag) in [
        (&unknown, "scratch", "nested-checkout"),
        (&bare, ".cache", "nested-checkout"),
        (&unusual, ".cache", "nested-checkout"),
        (&credential, ".cache", "credential"),
        (&modules, ".cache", "private-go-data"),
    ] {
        let current = item_at(&fresh, wt);
        assert!(current.tier.rank() >= Tier::Review.rank(), "{:?}", current);
        assert!(current.risks.iter().any(|r| r.tag == tag), "{:?}", current.risks);
        assert!(!arts(&current).iter().any(|p| p.ends_with(folder)));
        let mut stale = item_at(&old, wt);
        stale.meta.insert("artifacts".into(), serde_json::json!([wt.join(folder)]));
        let why = clean::admit(&stale, &cat, &force, &[]).expect_err("old report must not bypass a nested guard");
        assert!(why.contains(if tag == "nested-checkout" { "another" } else { "rescan before cleaning" }), "{why}");
        let hook = CleanOptions { actor: "hook:claude".into(), ..force.clone() };
        assert!(clean::admit(&current, &cat, &hook, &[]).is_err());
    }

    // An ignored build rule must not hide either file from an opted-in backup.
    let backup = scan::scan(&on, &cat, &opts);
    for wt in [&credential, &modules] {
        let backed_up = item_at(&backup, wt);
        assert!(backed_up.meta["ignored_data"]["bytes"].as_u64().unwrap() >= 1100);
        assert!(!serde_json::to_string(&backed_up).unwrap().contains("signing.key"));
    }

    // A build rule need not require Git to ignore its output. Neither the
    // artifact nor its enclosing worktree may erase the same files by mistake.
    std::fs::write(repo.join(".gitignore"), "target/\n.next/\nnode_modules/\n").unwrap();
    std::fs::write(repo.join("Cargo.toml"), "").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "ignore normal build folders"]);
    let builds = dev.join("builds");
    std::fs::create_dir(&builds).unwrap();
    // The initial outputs predate checkout activity. If setup crosses a
    // second boundary, a freshly written nested file could otherwise trip
    // the recent-use guard before we add the data this test is about.
    let existing = |path: &Path, bytes| {
        write(path, bytes);
        let earlier = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::open(path).unwrap().set_modified(earlier).unwrap();
    };
    let [rust, next, checkout, clean_output] = ["rust", "next", "checkout", "output"].map(|name| {
        let wt = builds.join(format!("wt-{name}"));
        worktree(&repo, &wt, name);
        existing(&wt.join("target/debug/bin"), 1000);
        existing(&wt.join(".next/build"), 1000);
        existing(&wt.join("node_modules/dep/test.key"), 100);
        wt
    });
    existing(&clean_output.join("target/debug/Pods/dep/test.key"), 100);
    on.scan.hot_minutes = 0;
    on.scan.landed_idle_hours = 0;
    let opts = ScanOptions { roots: Some(vec![builds]), ..opts };
    let before = scan::scan(&on, &cat, &opts);
    let safe = CleanOptions::from_config(&on, RiskLevel::Standard, true, "hook:test");
    for wt in [&rust, &next, &checkout, &clean_output] {
        let item = item_at(&before, wt);
        assert!(arts(&item).iter().any(|a| a.ends_with("target")));
        assert!(arts(&item).iter().any(|a| a.ends_with(".next")));
        if let Err(why) = clean::admit(&item, &cat, &safe, &[]) {
            panic!("{}: {why}, risks {:?}, last used {:?}", wt.display(), item.risks, item.last_used);
        }
    }
    write(&rust.join("target/debug/signing.key"), 100);
    std::fs::create_dir_all(next.join(".next/modules/cache/download")).unwrap();
    write(&next.join(".next/modules/example.com/pkg@v1.0.0/local.go"), 100);
    git(&checkout, &["init", "-q", "target/debug/copy"]);
    write(&checkout.join("target/debug/copy/work"), 100);
    let after = scan::scan(&on, &cat, &opts);
    let danger = CleanOptions { mode: RiskLevel::Danger, ..force.clone() };
    for (wt, folder, tag) in [
        (&rust, "target", "credential"),
        (&next, ".next", "private-go-data"),
        (&checkout, "target", "nested-checkout"),
    ] {
        for path in [wt.clone(), wt.join(folder)] {
            let stale = item_at(&before, &path);
            assert!(clean::admit(&stale, &cat, &safe, &[]).is_err(), "{path:?}");
            assert!(clean::admit(&stale, &cat, &force, &[]).is_err(), "{path:?}");
            let current = item_at(&after, &path);
            assert!(current.tier.rank() >= Tier::Review.rank(), "{current:?}");
            assert!(clean::admit(&current, &cat, &safe, &[]).is_err(), "{path:?}");
            if &path != wt && tag != "credential" {
                assert!(clean::admit(&stale, &cat, &danger, &[]).is_err(), "{path:?}");
                assert!(clean::admit(&current, &cat, &danger, &[]).is_err(), "{path:?}");
            }
        }
        let item = item_at(&after, wt);
        assert!(item.risks.iter().any(|r| r.tag == tag), "{:?}", item.risks);
    }
    assert!(clean::admit(&item_at(&after, &clean_output), &cat, &safe, &[]).is_ok());
    for (wt, file) in [(&rust, "target/debug/signing.key"), (&next, ".next/modules/example.com/pkg@v1.0.0/local.go")] {
        let item = item_at(&after, wt);
        assert_eq!(item.meta["ignored_data"]["bytes"], 1100);
        assert!(!serde_json::to_string(&item).unwrap().contains("signing.key"));
        let selected = poo::ops::resolve_ids(&after, &[item.id]).unwrap();
        let result = clean::clean(&selected, &cat, &force);
        assert_eq!(result.cleaned, 1, "{:?}", result.results);
        let backup = poo::backup::list().into_iter().find(|b| b.source == wt.to_string_lossy()).unwrap();
        let dest = Path::new(backup.path.as_deref().unwrap());
        assert_eq!(std::fs::read(dest.join(file)).unwrap(), vec![7; 100]);
        assert!(!dest.join("node_modules").exists());
        poo::backup::recover(&backup.id, None, false).unwrap();
        assert_eq!(std::fs::read(wt.join(file)).unwrap(), vec![7; 100]);
    }

    let _ = std::fs::remove_dir_all(&base);
}
