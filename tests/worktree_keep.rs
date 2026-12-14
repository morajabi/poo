//! A checkout-local keep file applies even with hints off and a stale report.
#![cfg(unix)]

use poo::clean::{self, CleanOptions};
use poo::config::Config;
use poo::model::{Item, RiskLevel, Tier};
use poo::providers::git::git;
use poo::scan::{self, ScanOptions};
use std::{env, fs};

#[test]
fn keep_file_protects_one_checkout_and_its_output_until_removed() {
    let base = env::temp_dir().join(format!("poo-wt-keep-{}", std::process::id()));
    fs::create_dir(&base).unwrap();
    let base = base.canonicalize().unwrap();
    let home = base.join("home");
    let dev = home.join("dev");
    let repo = dev.join("repo");
    let wt = dev.join("demo");
    let output = wt.join("web/node_modules");
    let nested = wt.join("nested");
    let nested_output = nested.join("node_modules");
    let sibling = repo.join("web/node_modules");
    let marker = wt.join("DISK_SPACE_KEEP");
    for dir in [&repo, &base.join("poo/config"), &base.join("tmp")] {
        fs::create_dir_all(dir).unwrap();
    }
    env::set_var("HOME", &home);
    env::set_var("POO_HOME", base.join("poo"));
    env::set_var("TMPDIR", base.join("tmp"));
    env::set_var("POO_CLEAN_ONLY_UNDER", &dev);
    env::set_var("POO_NO_TELEMETRY", "1");
    env::remove_var("POO_STATE_DIR");
    env::remove_var("POO_READ_ONLY");

    let run = |args: &[&str]| assert!(git(&repo, args, 20).is_some(), "git {:?}", args);
    run(&["init", "-q", "-b", "main"]);
    fs::create_dir(repo.join("web")).unwrap();
    fs::write(repo.join("web/package.json"), "{}").unwrap();
    fs::write(repo.join(".gitignore"), "node_modules/\nDISK_SPACE_KEEP\n").unwrap();
    run(&["add", "."]);
    run(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "init"]);
    run(&["worktree", "add", "-q", "-b", "demo", "../demo"]);
    // A second .git on the way to a build folder must not hide the outer marker.
    run(&["init", "-q", "-b", "main", "../demo/nested"]);
    fs::write(nested.join("package.json"), "{}").unwrap();
    for d in [&output, &nested_output, &sibling] {
        fs::create_dir(d).unwrap();
        fs::write(d.join("file"), vec![1; 300_000]).unwrap();
    }
    // A marker outside the checkout root is unrelated.
    fs::write(dev.join("DISK_SPACE_KEEP"), "").unwrap();
    fs::write(wt.join("web/DISK_SPACE_KEEP"), "").unwrap();
    let mut cfg = Config::load().unwrap();
    cfg.scan.min_item_bytes = 1;
    cfg.hints.enabled = false;
    let cat = poo::catalog::load(&cfg);
    let opts = ScanOptions { roots: Some(vec![dev.clone()]), no_providers: true, ..Default::default() };
    let scan = || {
        let report = scan::scan(&cfg, &cat, &opts);
        [&wt, &output, &nested_output, &sibling].map(|p| report.items.iter().find(|i| i.path == p.to_string_lossy()).unwrap().clone())
    };
    let danger = CleanOptions { mode: RiskLevel::Danger, ..Default::default() };
    let eligible = |i: &Item| clean::admit(i, &cat, &danger, &[]).unwrap();
    let [tree, build, inner, _] = scan();
    eligible(&tree);
    eligible(&build);
    eligible(&inner);

    // A marker discovered inside another checkout vetoes removal of the outer worktree.
    let nested_marker = nested.join("DISK_SPACE_KEEP");
    fs::write(&nested_marker, "").unwrap();
    let why = clean::admit(&tree, &cat, &danger, &[]).unwrap_err();
    assert!(why.contains(nested_marker.to_string_lossy().as_ref()), "{why}");
    fs::remove_file(&nested_marker).unwrap();

    fs::create_dir(&marker).unwrap();
    let why = clean::admit(&build, &cat, &danger, &[]).unwrap_err();
    assert!(why.contains(marker.to_string_lossy().as_ref()), "{why}");
    fs::remove_dir(&marker).unwrap();

    fs::write(&marker, "").unwrap();
    let reason = marker.to_string_lossy();
    for item in [&tree, &build, &inner] {
        let why = clean::admit(item, &cat, &CleanOptions::default(), &[]).unwrap_err();
        assert!(why.contains(reason.as_ref()), "{why}");
    }
    let result = clean::clean(&[tree, build, inner], &cat, &danger);
    assert_eq!(result.results.len(), 3);
    for r in result.results {
        assert_eq!(r.status, "skipped", "{r:?}");
        assert!(r.reason.unwrap().contains(reason.as_ref()));
    }
    assert!(output.join("file").exists());
    assert!(nested_output.join("file").exists());
    assert!(marker.exists());

    let [tree, build, inner, other] = scan();
    for item in [tree, build, inner] {
        assert!(!item.report_only);
        assert!(item.risks.iter().any(|r| r.tag == "checkout-keep" && r.level == RiskLevel::Danger && r.message.contains(reason.as_ref())));
        assert_eq!(item.tier, Tier::Protected);
        assert!(item.reasons[0].contains(reason.as_ref()));
        assert!(clean::admit_static(&item, &cat, RiskLevel::Danger, None, &[]).is_err());
    }
    eligible(&other);

    fs::remove_file(&marker).unwrap();
    // A dangling symlink still counts, without following its target.
    std::os::unix::fs::symlink("missing", &marker).unwrap();
    assert!(scan()[2].reasons[0].contains(reason.as_ref()));
    fs::remove_file(&marker).unwrap();
    let [tree, build, inner, _] = scan();
    eligible(&tree);
    eligible(&build);
    eligible(&inner);
    fs::remove_dir_all(base).unwrap();
}
