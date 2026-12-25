//! A worktree whose repository is gone needs a check for work, but the build output poo
//! recognises inside it is listed and cleaned on its own. Throwaway HOME and POO_HOME. One
//! test: env vars are process-wide.
#![cfg(unix)]

use poo::{ask, catalog, clean::{self, CleanOptions}, config::Config, model::*, ops, plan, providers::git::git, scan::{self, ScanOptions}, tui::app::Review, util::bytes};
use std::cell::Cell;
use std::path::Path;
use std::time::{Duration, SystemTime};

/// Sets the mtime of a path and everything inside it to `days` ago.
fn age(p: &Path, days: u64) {
    let t = SystemTime::now() - Duration::from_secs(days * 86400);
    let md = std::fs::symlink_metadata(p).unwrap();
    if md.is_dir() {
        for e in std::fs::read_dir(p).unwrap().flatten() {
            age(&e.path(), days);
        }
    }
    if !md.file_type().is_symlink() {
        std::fs::File::open(p).unwrap().set_modified(t).unwrap();
    }
}

#[test]
fn build_output_in_an_orphaned_worktree_is_its_own_item() {
    let base = std::env::temp_dir().join(format!("poo-orphan-output-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("home/dev/orphan/target/debug")).unwrap();
    let base = std::fs::canonicalize(base).unwrap();
    let root = base.join("home/dev");
    let orphan = root.join("orphan");
    let target = orphan.join("target");
    std::fs::write(orphan.join(".git"), "gitdir: /nowhere/.git/worktrees/orphan\n").unwrap();
    std::fs::write(orphan.join("Cargo.toml"), "[package]\nname = 'fixture'\n").unwrap();
    std::fs::write(orphan.join("notes.txt"), "keep me").unwrap();
    std::fs::write(target.join("debug/app"), vec![1; 2_000_000]).unwrap();
    // A hint names it too: deleting the folder still takes it, so it is not kept as `inner`.
    std::fs::write(target.join(".poo.json"), serde_json::json!({"owner": base.join("home/gone")}).to_string()).unwrap();
    // A submodule (its .git points into the missing repository) and a repository with pack
    // garbage, both after target/ in path order: part of the folder, not listed again.
    std::fs::create_dir_all(orphan.join("vendor/lib")).unwrap();
    std::fs::write(orphan.join("vendor/lib/.git"), "gitdir: /nowhere/.git/worktrees/orphan/modules/vendor/lib\n").unwrap();
    std::fs::write(orphan.join("vendor/lib/data"), vec![1; 2_000_000]).unwrap();
    let repo = orphan.join("vendor/repo");
    std::fs::create_dir_all(&repo).unwrap();
    assert!(git(&repo, &["init", "--quiet"], 20).is_some());
    std::fs::write(repo.join(".git/objects/pack/tmp_pack_one"), vec![1; 2_000_000]).unwrap();
    age(&root, 400);
    std::env::set_var("HOME", base.join("home"));
    std::env::set_var("POO_HOME", base.join("poo"));
    std::env::set_var("POO_ISOLATED", "1");
    std::env::set_var("POO_CLEAN_ONLY_UNDER", &base);
    std::env::set_var("POO_NO_TELEMETRY", "1");
    // The default smallest item: what is left around the build output is far below it.
    let mut cfg = Config::default();
    cfg.hints.enabled = true;
    let cat = catalog::load(&cfg);
    let opts = ScanOptions { roots: Some(vec![root]), full: true, ..Default::default() };
    let mut report = scan::scan(&cfg, &cat, &opts);
    let at = |p: &Path| {
        report.items.iter().find(|i| Path::new(&i.path) == p).cloned().unwrap_or_else(|| {
            panic!("no item for {}: {:?}", p.display(), report.items.iter().map(|i| &i.path).collect::<Vec<_>>())
        })
    };
    let (output, folder) = (at(&target), at(&orphan));
    assert_eq!((output.rule.as_str(), output.tier), ("rust.target", Tier::Cold), "{:?}", output.reasons);
    assert_eq!(folder.tier, Tier::Review, "{:?}", folder.reasons);
    assert!(folder.reasons.iter().any(|r| r.contains("check for work")), "{:?}", folder.reasons);
    assert_eq!(folder.total_bytes, folder.bytes + output.bytes);
    assert!(!folder.meta.contains_key("inner"), "{:?}", folder.meta);
    let listed: Vec<&str> = report.items.iter().map(|i| i.path.as_str()).filter(|p| Path::new(p).starts_with(&orphan)).collect();
    assert_eq!(listed.len(), 2, "what is inside the folder is counted once: {listed:?}");

    // Choosing the folder and what is inside it counts each byte once.
    assert_eq!(plan::freed_total(&[&folder, &output]), folder.total_bytes);
    assert_eq!(plan::drop_nested(vec![folder.clone(), output.clone()]).len(), 1);
    let force = CleanOptions { mode: RiskLevel::Force, ..Default::default() };
    let both = ops::resolve_ids(&report, &[folder.id.clone(), output.id.clone()]).unwrap();
    let preview = CleanOptions { dry_run: true, ..force };
    let dry = clean::clean(&both, &cat, &preview);
    assert_eq!(dry.results.iter().map(|r| r.bytes).sum::<u64>(), folder.total_bytes, "{:?}", dry.results);
    // So do the terminal UI's review, the progress total, the question before cleaning and
    // the question for an agent.
    let review = Review { items: both.clone(), title: String::new(), mode: RiskLevel::Force, trash: false, dry: true, admits: vec![Ok(vec![]); 2], offset: 0, confirming: false, error: None };
    assert_eq!(review.cleanable(), (2, folder.total_bytes));
    let progress = Cell::new(0);
    clean::clean_with(&both, &cat, &preview, Some(&|p| progress.set(p.total_bytes)));
    assert_eq!(progress.get(), folder.total_bytes);
    let brief = ask::for_items(&report, &[&folder.id, &output.id]).unwrap();
    assert!(brief.prompt.contains(&format!("2 items, {} in total", bytes(folder.total_bytes))), "{}", brief.prompt);
    scan::save_report(&report).unwrap();
    let asked = std::process::Command::new(env!("CARGO_BIN_EXE_poo")).args(["clean", &folder.id, &output.id, "--force", "--json"]).output().unwrap();
    let said = format!("{}{}", String::from_utf8_lossy(&asked.stdout), String::from_utf8_lossy(&asked.stderr));
    assert!(said.contains(&format!("cleaning 2 items ({}) needs confirmation", bytes(folder.total_bytes))), "{said}");

    // The stale plan takes the build output and leaves the rest of the folder.
    let stale = plan::evaluate(cat.plan("stale").unwrap(), &report, &plan::Filter::default(), None, &cat, plan::Admission::default());
    assert_eq!(stale.items.iter().map(|i| i.path.as_str()).collect::<Vec<_>>(), vec![output.path.as_str()]);
    let cleaned = clean::clean(&stale.items, &cat, &CleanOptions::default());
    assert_eq!(cleaned.results[0].status, "cleaned", "{:?}", cleaned.results);
    assert!(!target.exists() && orphan.join("notes.txt").exists() && orphan.join("Cargo.toml").exists());
    // Before the next scan, the folder no longer counts what was cleaned out of it.
    ops::forget_cleaned(&ops::Ctx::load().unwrap(), &mut report, &cleaned);
    let left = report.items.iter().find(|i| i.id == folder.id).unwrap();
    assert_eq!(left.total_bytes, left.bytes);
    std::fs::remove_dir_all(base).unwrap();
}
