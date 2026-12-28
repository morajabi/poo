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
    let opts = ScanOptions { roots: Some(vec![root]), roots_only: true, full: true, ..Default::default() };
    let mut report = scan::scan(&cfg, &cat, &opts);
    let at = |p: &Path| {
        report.items.iter().find(|i| Path::new(&i.path) == p).cloned().unwrap_or_else(|| {
            panic!("no item for {}: {:?}", p.display(), report.items.iter().map(|i| &i.path).collect::<Vec<_>>())
        })
    };
    let (output, folder) = (at(&target), at(&orphan));
    assert_eq!((output.rule.as_str(), output.tier), ("rust.target", Tier::Review), "{:?}", output.reasons);
    assert_eq!(folder.tier, Tier::Review, "{:?}", folder.reasons);
    assert!(folder.reasons.iter().any(|r| r.contains("check for work")), "{:?}", folder.reasons);
    assert_eq!(folder.cost, Cost::Data);
    assert!(folder.rebuild.is_none());
    assert!(folder.recommend.as_deref().unwrap().contains("only copy"));
    assert!(folder.safeguards.iter().any(|s| s.contains("cannot bring it back")));
    assert_eq!(folder.total_bytes, folder.bytes + output.bytes);
    assert!(!folder.meta.contains_key("inner"), "{:?}", folder.meta);
    let listed: Vec<&str> = report.items.iter().map(|i| i.path.as_str()).filter(|p| Path::new(p).starts_with(&orphan)).collect();
    assert_eq!(listed.len(), 2, "what is inside the folder is counted once: {listed:?}");

    // Neither the missing Git index nor the lack of a dirty flag proves the checkout is clean.
    let app = poo::tui::app::App::new(ops::Ctx::load().unwrap(), Some(report.clone()), false);
    let row = app.worktree_rows().into_iter().find(|r| !r.repo && r.path == folder.path).unwrap();
    assert_eq!(row.state, "orphan");
    assert!(row.branch.is_empty());
    assert_eq!(row.item_id.as_ref(), Some(&folder.id));
    assert_eq!(row.tier, Some(Tier::Review));
    assert_eq!(row.bytes, folder.total_bytes);
    let lines = poo::tui::view::item_lines(&folder, &app, 200, &poo::tui::theme::Theme::detect());
    assert!(lines.iter().any(|l| l.to_string().contains("only copy")));
    assert!(lines.iter().all(|l| !l.to_string().contains("git worktree add")));

    // Choosing the folder and what is inside it counts each byte once.
    assert_eq!(plan::freed_total(&[&folder, &output]), folder.total_bytes);
    assert_eq!(plan::drop_nested(vec![folder.clone(), output.clone()]).len(), 1);
    let force = CleanOptions { mode: RiskLevel::Force, ..Default::default() };
    let both = ops::resolve_ids(&report, &[folder.id.clone(), output.id.clone()]).unwrap();
    let preview = CleanOptions { dry_run: true, ..force.clone() };
    let dry = clean::clean(&both, &cat, &preview);
    assert_eq!(dry.results.iter().map(|r| r.bytes).sum::<u64>(), folder.total_bytes, "{:?}", dry.results);
    // The submodule and repository under vendor/ are independent checkouts.
    // The child can be cleaned on its own. The parent cannot take them with it.
    assert_eq!((dry.cleaned, dry.freed_bytes), (1, output.bytes), "{:?}", dry.results);
    assert!(clean::admit(&folder, &cat, &force, &[]).unwrap_err().contains("another checkout"));
    // So do the terminal UI's review, the progress total, the question before cleaning and
    // the question for an agent.
    let review = Review { items: both.clone(), title: String::new(), mode: RiskLevel::Force, trash: false, dry: true, admits: vec![Ok(vec![]); 2], offset: 0, confirming: false, error: None };
    assert_eq!(review.cleanable(), (2, folder.total_bytes, folder.total_frees));
    let progress = Cell::new(0);
    clean::clean_with(&both, &cat, &preview, Some(&|p| progress.set(p.total_bytes)));
    assert_eq!(progress.get(), folder.total_bytes);
    let brief = ask::for_items(&report, &[&folder.id, &output.id]).unwrap();
    assert!(brief.prompt.contains(&format!("2 items, {} in total", bytes(folder.total_bytes))), "{}", brief.prompt);
    scan::save_report(&report).unwrap();
    let show = std::process::Command::new(env!("CARGO_BIN_EXE_poo")).args(["show", &folder.id, "--text"]).output().unwrap();
    let detail = String::from_utf8_lossy(&show.stdout);
    assert!(show.status.success() && detail.contains("only copy"), "{detail}");
    assert!(!detail.contains("git worktree") && !detail.contains("branch and its commits stay"), "{detail}");
    let asked = std::process::Command::new(env!("CARGO_BIN_EXE_poo")).args(["clean", &folder.id, &output.id, "--force", "--json"]).output().unwrap();
    let said = format!("{}{}", String::from_utf8_lossy(&asked.stdout), String::from_utf8_lossy(&asked.stderr));
    assert!(said.contains(&format!("cleaning 2 items ({}) needs confirmation", bytes(folder.total_bytes))), "{said}");

    // The missing Git index means there is no way to rule out a tracked fixture.
    // Even apparently cold output needs an explicit choice.
    let stale = plan::evaluate(cat.plan("stale").unwrap(), &report, &plan::Filter::default(), None, &cat, plan::Admission::default());
    assert!(!stale.items.iter().any(|i| i.id == output.id || i.id == folder.id));
    let selected = ops::resolve_ids(&report, std::slice::from_ref(&output.id)).unwrap();
    let mut scheduled = force.clone();
    scheduled.actor = "schedule:guard".into();
    assert!(clean::admit(&output, &cat, &scheduled, &[]).is_err());
    let original = std::fs::read(orphan.join(".git")).unwrap();
    std::fs::write(orphan.join(".git"), format!("gitdir: {}\n", repo.join(".git").display())).unwrap();
    assert!(clean::admit(&output, &cat, &force, &[]).is_err());
    assert!(clean::admit(&folder, &cat, &force, &[]).is_err());
    std::fs::write(orphan.join(".git"), original).unwrap();
    let cleaned = clean::clean(&selected, &cat, &force);
    assert_eq!(cleaned.results[0].status, "cleaned", "{:?}", cleaned.results);
    assert!(!target.exists() && orphan.join("notes.txt").exists() && orphan.join("Cargo.toml").exists());
    // Before the next scan, the folder no longer counts what was cleaned out of it.
    ops::forget_cleaned(&ops::Ctx::load().unwrap(), &mut report, &cleaned);
    let left = report.items.iter().find(|i| i.id == folder.id).unwrap();
    assert_eq!(left.total_bytes, left.bytes);
    let project = report.projects.iter().find(|p| p.path == folder.path).unwrap();
    assert_eq!((project.artifact_bytes, project.item_count), (folder.bytes, 1));

    // Erasing a disposable checkout removes its project row, but not a sibling with
    // the same path prefix. Everything above remains intact for the caller to review.
    let disposable = orphan.with_file_name("orphan-2");
    std::fs::create_dir(&disposable).unwrap();
    std::fs::write(disposable.join(".git"), "gitdir: /nowhere/.git/worktrees/orphan-2\n").unwrap();
    std::fs::write(disposable.join("scratch"), vec![1; 2_000_000]).unwrap();
    let child = disposable.join("target");
    std::fs::create_dir_all(child.join("debug")).unwrap();
    std::fs::write(disposable.join("Cargo.toml"), "[package]\n").unwrap();
    std::fs::write(child.join("debug/app"), vec![2; 2_000_000]).unwrap();
    age(&disposable, 40);
    let mut latest = scan::scan(&cfg, &cat, &opts);
    let item = latest.items.iter().find(|i| Path::new(&i.path) == disposable).unwrap();
    let inside = latest.items.iter().find(|i| Path::new(&i.path) == child).unwrap();
    let together = ops::resolve_ids(&latest, &[item.id.clone(), inside.id.clone()]).unwrap();
    let permitted = clean::clean(&together, &cat, &preview);
    assert_eq!((permitted.cleaned, permitted.freed_bytes), (2, item.total_bytes), "{:?}", permitted.results);
    // A selected child that has since stopped matching must not be erased
    // through its parent, even when that parent would pass on its own.
    let manifest = disposable.join("Cargo.toml");
    std::fs::remove_file(&manifest).unwrap();
    let blocked = clean::clean(&together, &cat, &force);
    assert_eq!((blocked.skipped, blocked.freed_bytes), (2, 0), "{:?}", blocked.results);
    assert!(blocked.results[1].reason.as_deref().unwrap().contains("selected item inside"));
    assert!(child.join("debug/app").is_file());
    std::fs::write(manifest, "[package]\n").unwrap();
    std::fs::create_dir(child.join("debug/.git")).unwrap();
    assert!(clean::admit(item, &cat, &force, &[]).is_err());
    std::fs::remove_dir(child.join("debug/.git")).unwrap();
    let picked = ops::resolve_ids(&latest, std::slice::from_ref(&item.id)).unwrap();
    let removed = clean::clean(&picked, &cat, &force);
    assert_eq!(removed.cleaned, 1, "{:?}", removed.results);
    ops::forget_cleaned(&app.ctx, &mut latest, &removed);
    assert!(!latest.projects.iter().any(|p| Path::new(&p.path) == disposable));
    assert!(latest.projects.iter().any(|p| Path::new(&p.path) == orphan));
    assert!(!disposable.exists() && orphan.join("notes.txt").exists());
    std::fs::remove_dir_all(base).unwrap();
}
