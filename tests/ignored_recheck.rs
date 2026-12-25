//! A rule with `ignored = true` asks git the same question in the scan and in the clean: a
//! folder no pattern names, holding only ignored files, is offered and then cleaned (#93).
//! Throwaway HOME and POO_HOME. One test: env vars are process-wide.
#![cfg(unix)]

use poo::{catalog, clean::{self, CleanOptions}, config::Config, model::RiskLevel, ops, scan::{self, ScanOptions}};
use std::path::Path;

fn git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {:?}: {}", args, String::from_utf8_lossy(&out.stderr));
}

#[test]
fn a_folder_the_scan_calls_ignored_is_cleaned_unless_that_changed() {
    let base = std::env::temp_dir().join(format!("poo-ignored-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("home/dev")).unwrap();
    let base = std::fs::canonicalize(base).unwrap();
    let root = base.join("home/dev");
    std::env::set_var("HOME", base.join("home"));
    std::env::set_var("POO_HOME", base.join("poo"));
    std::env::set_var("POO_ISOLATED", "1");
    std::env::set_var("POO_CLEAN_ONLY_UNDER", &base);
    std::env::set_var("POO_NO_TELEMETRY", "1");

    // .gitignore names a folder inside .cache, not .cache itself. The package sits below the
    // checkout's root, so the clean asks about it from there.
    let caches = ["nested", "changed", "tracked"].map(|name| {
        let repo = root.join(name);
        let cache = repo.join("web/.cache");
        std::fs::create_dir_all(cache.join("lint")).unwrap();
        std::fs::write(cache.join("lint/a"), vec![1; 100_000]).unwrap();
        std::fs::write(repo.join("web/package.json"), "{}").unwrap();
        std::fs::write(repo.join(".gitignore"), "/web/.cache/lint/\n").unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "a"]);
        cache
    });

    let mut cfg = Config::default();
    cfg.scan.min_item_bytes = 1;
    let cat = catalog::load(&cfg);
    let opts = ScanOptions { roots: Some(vec![root.clone()]), roots_only: true, no_providers: true, full: true, ..Default::default() };
    let report = scan::scan(&cfg, &cat, &opts);
    let ids = caches.each_ref().map(|c| {
        let item = report.items.iter().find(|i| Path::new(&i.path) == c);
        item.unwrap_or_else(|| panic!("{} not offered", c.display())).id.clone()
    });

    // After the scan: a file git does not ignore appears in one, another's file is committed.
    let [nested, changed, tracked] = &caches;
    std::fs::write(changed.join("notes.txt"), "mine").unwrap();
    git(tracked, &["add", "-f", "lint/a"]);

    // Force: the folders were written a moment ago.
    let force = CleanOptions { mode: RiskLevel::Force, ..Default::default() };
    let res = clean::clean(&ops::resolve_ids(&report, &ids).unwrap(), &cat, &force);
    let outcome = |c: &Path| {
        let r = res.results.iter().find(|r| Path::new(&r.path) == c).unwrap();
        (r.status.as_str(), r.reason.as_deref())
    };
    assert_eq!(outcome(nested), ("cleaned", None));
    assert!(!nested.exists());
    for kept in [changed, tracked] {
        assert_eq!(outcome(kept), ("skipped", Some("git no longer ignores it")));
        assert!(kept.join("lint/a").exists());
    }

    let _ = std::fs::remove_dir_all(&base);
}
