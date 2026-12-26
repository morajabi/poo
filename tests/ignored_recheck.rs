//! A rule with `ignored = true` asks git the same question in the scan and in the clean: a
//! folder no pattern names, holding only ignored files, is offered and then cleaned (#93).
//! Throwaway HOME and POO_HOME. One test: env vars are process-wide.
#![cfg(unix)]

use poo::{catalog, clean::{self, CleanOptions}, config::Config, model::RiskLevel, ops, scan::{self, ScanOptions}};
use std::path::Path;

fn git(dir: &Path, args: &[&str]) {
    let out = poo::providers::git::command(dir).args(args).output().unwrap();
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
    std::env::remove_var("POO_STATE_DIR");
    std::env::set_var("POO_ISOLATED", "1");
    std::env::set_var("POO_CLEAN_ONLY_UNDER", &base);
    std::env::set_var("POO_NO_TELEMETRY", "1");

    // .gitignore names a folder inside .cache, not .cache itself. The package sits below the
    // checkout's root, so the clean asks about it from there.
    let caches = ["nested", "changed", "tracked", "checkout", "overlap"].map(|name| {
        let repo = root.join(name);
        let cache = repo.join("web/.cache");
        std::fs::create_dir_all(cache.join("lint")).unwrap();
        std::fs::write(cache.join("lint/a"), vec![1; 100_000]).unwrap();
        std::fs::write(repo.join("web/package.json"), "{}").unwrap();
        std::fs::write(repo.join(".gitignore"), "/web/.cache/lint/\n").unwrap();
        git(&repo, &["init", "-q"]);
        cache
    });

    let mut cfg = Config::default();
    cfg.scan.min_item_bytes = 1;
    let ctx = ops::Ctx { cat: catalog::load(&cfg), cfg, allowed_roots: vec![] };
    let opts = ScanOptions { roots: Some(vec![root.clone()]), roots_only: true, no_providers: true, full: true, ..Default::default() };
    let report = scan::scan(&ctx.cfg, &ctx.cat, &opts);
    let ids = caches.each_ref().map(|c| {
        let item = report.items.iter().find(|i| Path::new(&i.path) == c);
        item.unwrap_or_else(|| panic!("{} not offered", c.display())).id.clone()
    });

    // After the scan: a file git does not ignore appears in one, another's file is staged.
    let [nested, changed, tracked, checkout, overlap] = &caches;
    let explained = |p: &Path| ops::explain(&ctx, Some(&report), p.to_str().unwrap())["git_ignored"].as_bool().unwrap();
    assert!(explained(nested));
    std::fs::write(changed.join("notes.txt"), "mine").unwrap();
    git(tracked, &["add", "-f", "lint/a"]);
    assert!(!explained(changed));
    assert!(!explained(tracked));
    git(checkout, &["init", "-q", "lint/repo"]);
    std::fs::write(checkout.join("lint/repo/work"), "mine").unwrap();
    assert!(explained(checkout), "only the outer repository was queried");
    // The local index can truthfully report .cache/ as ignored while a
    // containing checkout tracks an edited file inside it.
    let web = overlap.parent().unwrap();
    git(web, &["add", "-f", ".cache/lint/a"]);
    std::fs::write(overlap.join("lint/a"), vec![2; 100_000]).unwrap();
    git(web, &["init", "-q"]);
    std::fs::write(web.join(".gitignore"), "/.cache/lint/\n").unwrap();
    assert!(poo::providers::git::is_ignored_dir(web, std::ffi::OsStr::new(".cache")));
    let refreshed = scan::scan(&ctx.cfg, &ctx.cat, &opts);
    let guarded = refreshed.items.iter().find(|i| Path::new(&i.path) == checkout).unwrap();
    assert_eq!(guarded.tier, poo::model::Tier::Protected);
    let edited = refreshed.items.iter().find(|i| Path::new(&i.path) == overlap).unwrap();
    assert_eq!(edited.tier, poo::model::Tier::Protected);
    let danger = CleanOptions { mode: RiskLevel::Danger, ..Default::default() };
    assert!(clean::admit(edited, &ctx.cat, &danger, &[]).is_err());

    // Force: the folders were written a moment ago.
    let force = CleanOptions { mode: RiskLevel::Force, ..Default::default() };
    let res = clean::clean(&ops::resolve_ids(&report, &ids).unwrap(), &ctx.cat, &force);
    let outcome = |c: &Path| {
        let r = res.results.iter().find(|r| Path::new(&r.path) == c).unwrap();
        (r.status.as_str(), r.reason.as_deref())
    };
    assert_eq!(outcome(nested), ("cleaned", None));
    assert!(!nested.exists());
    assert_eq!(outcome(checkout), ("skipped", Some("the ignored folder contains a Git repository")));
    assert!(checkout.join("lint/repo/work").exists());
    assert_eq!(outcome(overlap), ("skipped", Some("Git may track files in this folder")));
    assert_eq!(std::fs::read(overlap.join("lint/a")).unwrap(), vec![2; 100_000]);
    for kept in [changed, tracked] {
        assert_eq!(outcome(kept), ("skipped", Some("git does not confirm it is ignored")));
        assert!(kept.join("lint/a").exists());
    }

    let _ = std::fs::remove_dir_all(&base);
}
