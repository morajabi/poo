//! A worktree whose repository is gone needs a check for work, but the build output poo
//! recognises inside it is listed and cleaned on its own. Throwaway HOME and POO_HOME. One
//! test: env vars are process-wide.
#![cfg(unix)]

use poo::{catalog, clean::{self, CleanOptions}, config::Config, model::*, ops, plan, scan::{self, ScanOptions}};
use std::path::Path;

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
    let old = std::process::Command::new("find").arg(&root).args(["-exec", "touch", "-t", "202001010000", "{}", "+"]).status().unwrap();
    assert!(old.success());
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
    let report = scan::scan(&cfg, &cat, &opts);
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

    // Choosing the folder and what is inside it counts each byte once.
    assert_eq!(plan::freed_total(&[&folder, &output]), folder.total_bytes);
    assert_eq!(plan::drop_nested(vec![folder.clone(), output.clone()]).len(), 1);
    let force = CleanOptions { mode: RiskLevel::Force, ..Default::default() };
    let both = ops::resolve_ids(&report, &[folder.id.clone(), output.id.clone()]).unwrap();
    let dry = clean::clean(&both, &cat, &CleanOptions { dry_run: true, ..force });
    assert_eq!(dry.results.iter().map(|r| r.bytes).sum::<u64>(), folder.total_bytes, "{:?}", dry.results);

    // The stale plan takes the build output and leaves the rest of the folder.
    let stale = plan::evaluate(cat.plan("stale").unwrap(), &report, &plan::Filter::default(), None, &cat, plan::Admission::default());
    assert_eq!(stale.items.iter().map(|i| i.path.as_str()).collect::<Vec<_>>(), vec![output.path.as_str()]);
    let cleaned = clean::clean(&stale.items, &cat, &CleanOptions::default());
    assert_eq!(cleaned.results[0].status, "cleaned", "{:?}", cleaned.results);
    assert!(!target.exists() && orphan.join("notes.txt").exists() && orphan.join("Cargo.toml").exists());
    std::fs::remove_dir_all(base).unwrap();
}
