#![cfg(unix)]

use poo::{catalog, clean::{self, CleanOptions}, config::Config, model::RiskLevel, ops, plan, scan::{self, ScanOptions}};
use std::path::Path;

#[test]
fn swiftpm_output_choices_are_safe() {
    let base = std::env::temp_dir().join(format!("poo-swiftpm-{}", std::process::id()));
    std::fs::create_dir_all(base.join("home/projects/Kit/.build")).unwrap();
    let base = std::fs::canonicalize(base).unwrap();
    let root = base.join("home/projects");
    let package = root.join("Kit");
    let build = package.join(".build");
    for p in ["out/Products/Debug", "out/Intermediates.noindex", "arm64-apple-macosx/debug", "arm64-apple-macosx/release", "index-build/arm64-apple-macosx", "checkouts/dep/.git", "repositories/dep", "artifacts"] {
        std::fs::create_dir_all(build.join(p)).unwrap();
    }
    for p in ["out/Products/Debug/bin", "arm64-apple-macosx/debug/bin", "index-build/arm64-apple-macosx/data", "checkouts/dep/data", "repositories/dep/data"] {
        std::fs::write(build.join(p), vec![1; 100_000]).unwrap();
    }
    std::fs::write(build.join("workspace-state.json"), "{}").unwrap();
    std::fs::write(package.join("Package.swift"), "// package").unwrap();
    std::fs::create_dir_all(root.join("Loose/.build/out/Products")).unwrap();
    std::fs::create_dir_all(root.join("other/out/Products")).unwrap();
    std::fs::create_dir_all(base.join("tmp")).unwrap();
    std::env::set_var("HOME", base.join("home"));
    std::env::set_var("TMPDIR", base.join("tmp"));
    std::env::set_var("POO_HOME", base.join("poo"));
    std::env::set_var("POO_ISOLATED", "1");
    std::env::set_var("POO_CLEAN_ONLY_UNDER", &base);
    let mut cfg = Config::default();
    cfg.scan.min_item_bytes = 1;
    let cat = catalog::load(&cfg);
    let opts = ScanOptions { roots: Some(vec![root]), roots_only: true, no_providers: true, full: true, ..Default::default() };
    let report = scan::scan(&cfg, &cat, &opts);
    let items: Vec<_> = report.items.iter().filter(|i| i.rule == "swift.build" || i.rule == "swift.build-output").collect();
    assert_eq!(items.len(), 4, "{:?}", items.iter().map(|i| &i.path).collect::<Vec<_>>());
    let parent = items.iter().find(|i| Path::new(&i.path) == build).unwrap();
    let out = items.iter().find(|i| Path::new(&i.path) == build.join("out")).unwrap();
    let explainer = poo::ignored::Explainer::new(&cat);
    assert!(explainer.explains(&build.join("out")));
    assert!(!explainer.explains(&base.join("home/projects/Loose/.build/out")));
    let linked = base.join("home/projects/Linked");
    std::fs::create_dir_all(&linked).unwrap();
    std::fs::write(linked.join("Package.swift"), "// package").unwrap();
    std::os::unix::fs::symlink(&build, linked.join(".build")).unwrap();
    assert!(!explainer.explains(&linked.join(".build/out")));
    assert_eq!(plan::freed_total(&items), items.iter().map(|i| i.total_bytes).sum::<u64>());
    let du = std::process::Command::new("du").args(["-sk"]).arg(&build).output().unwrap();
    let bytes = String::from_utf8_lossy(&du.stdout).split_whitespace().next().unwrap().parse::<u64>().unwrap() * 1024;
    let sum: u64 = items.iter().map(|i| i.bytes).sum();
    assert!(sum.abs_diff(bytes) <= 8192, "items {sum}, du {bytes}");
    let mut excluded = cfg.clone();
    excluded.scan.exclude.push(build.join("out").to_string_lossy().into());
    assert!(!scan::scan(&excluded, &cat, &opts).items.iter().any(|i| i.path == out.path));
    let mut small = cfg.clone();
    small.scan.min_item_bytes = 150_000;
    let folded = scan::scan(&small, &cat, &opts);
    assert!(!folded.items.iter().any(|i| i.path == out.path));
    let force = CleanOptions { mode: RiskLevel::Force, ..Default::default() };
    let selected = ops::resolve_ids(&report, &[out.id.clone()]).unwrap();
    std::fs::remove_file(package.join("Package.swift")).unwrap();
    assert_ne!(clean::clean(&selected, &cat, &force).results[0].status, "cleaned");
    std::fs::write(package.join("Package.swift"), "// package").unwrap();
    std::fs::rename(build.join("out/Products"), build.join("Products-saved")).unwrap();
    std::fs::rename(build.join("out/Intermediates.noindex"), build.join("Intermediates-saved")).unwrap();
    assert_ne!(clean::clean(&selected, &cat, &force).results[0].status, "cleaned");
    std::fs::rename(build.join("Products-saved"), build.join("out/Products")).unwrap();
    std::fs::rename(build.join("Intermediates-saved"), build.join("out/Intermediates.noindex")).unwrap();
    assert_eq!(clean::clean(&selected, &cat, &force).results[0].status, "cleaned");
    assert!(build.join("checkouts").exists() && build.join("repositories").exists() && build.join("workspace-state.json").exists());
    let selected = ops::resolve_ids(&report, &[parent.id.clone()]).unwrap();
    assert_eq!(clean::clean(&selected, &cat, &force).results[0].status, "cleaned");
    assert!(build.join("arm64-apple-macosx").exists() && build.join("index-build").exists());
    assert!(!build.join("checkouts").exists() && !build.join("repositories").exists());
    let selected = ops::resolve_ids(&report, &[items.iter().find(|i| i.path == build.join("arm64-apple-macosx").to_string_lossy()).unwrap().id.clone()]).unwrap();
    assert_eq!(clean::clean(&selected, &cat, &force).results[0].status, "cleaned");
    // A partially retained default build still offers its module cache separately.
    let partial = base.join("home/projects/Partial");
    std::fs::create_dir_all(partial.join(".build/out/ModuleCache.noindex")).unwrap();
    std::fs::create_dir_all(partial.join(".build/checkouts")).unwrap();
    std::fs::write(partial.join("Package.swift"), "// package").unwrap();
    std::fs::write(partial.join(".build/out/ModuleCache.noindex/cache"), vec![1; 100_000]).unwrap();
    std::fs::create_dir_all(partial.join(".build/unrelated-folder-name/unrelated-child-name")).unwrap();
    let partial_report = scan::scan(&cfg, &cat, &opts);
    assert!(!partial_report.items.iter().any(|i| i.path == partial.join(".build/unrelated-folder-name").to_string_lossy()));
    let partial_item = partial_report.items.iter().find(|i| i.path == partial.join(".build/out").to_string_lossy()).expect("partial output is selectable");
    let selected = ops::resolve_ids(&partial_report, &[partial_item.id.clone()]).unwrap();
    assert_eq!(clean::clean(&selected, &cat, &force).results[0].status, "cleaned");
    assert!(partial.join(".build/checkouts").exists());
    // Selecting both removes both portions and reports their disjoint sizes once.
    let another = base.join("home/projects/Second");
    std::fs::create_dir_all(another.join(".build/out/Products")).unwrap();
    std::fs::create_dir_all(another.join(".build/checkouts")).unwrap();
    std::fs::write(another.join("Package.swift"), "// package").unwrap();
    std::fs::write(another.join(".build/out/Products/bin"), vec![1; 100_000]).unwrap();
    std::fs::write(another.join(".build/checkouts/data"), vec![1; 100_000]).unwrap();
    let second = scan::scan(&cfg, &cat, &opts);
    let chosen: Vec<_> = second.items.iter().filter(|i| i.path == another.join(".build").to_string_lossy() || i.path == another.join(".build/out").to_string_lossy()).collect();
    assert_eq!(chosen.len(), 2);
    let expected = plan::freed_total(&chosen);
    let ids: Vec<_> = chosen.iter().map(|i| i.id.clone()).collect();
    let selected = ops::resolve_ids(&second, &ids).unwrap();
    let result = clean::clean(&selected, &cat, &force);
    assert!(result.results.iter().all(|r| r.status == "cleaned"), "{:?}", result.results);
    assert_eq!(result.freed_bytes, expected);
    assert!(!another.join(".build/out").exists() && !another.join(".build/checkouts").exists());
    std::fs::remove_dir_all(base).unwrap();
}
