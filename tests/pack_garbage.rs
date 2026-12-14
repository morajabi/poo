#![cfg(unix)]
use poo::{catalog, clean, config::Config, model::RiskLevel, plan, scan::{self, ScanOptions}};
use std::{path::{Path, PathBuf}, process::Command};

struct TempTree(PathBuf);
impl Drop for TempTree {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
}

fn git(dir: &Path, args: &[&str]) -> std::process::Output {
    let out = Command::new("git").args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
        .args(args).current_dir(dir).env("LC_ALL", "C").output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    out
}

#[test]
fn pack_garbage_report_is_unique_read_only_and_scoped() {
    let base = std::env::temp_dir().join(format!("poo-pack-report-{}", std::process::id()));
    std::fs::create_dir(&base).unwrap();
    let base = std::fs::canonicalize(base).unwrap();
    let _cleanup = TempTree(base.clone());
    let home = base.join("home");
    let dev = home.join("dev");
    std::fs::create_dir_all(&dev).unwrap();
    std::fs::create_dir_all(base.join("poo/config")).unwrap();
    std::fs::write(base.join("poo/config/config.toml"), "[scan]\nmin_item_bytes = 1\n").unwrap();
    std::env::set_var("HOME", &home);
    std::env::set_var("POO_HOME", base.join("poo"));
    std::env::set_var("POO_ISOLATED", "1");
    std::env::set_var("POO_NO_TELEMETRY", "1");
    std::env::remove_var("POO_STATE_DIR");
    std::env::remove_var("POO_CONFIG_DIR");
    let repo = dev.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    std::fs::write(repo.join("readme"), b"test").unwrap();
    git(&repo, &["add", "readme"]);
    git(&repo, &["commit", "-qm", "fixture"]);
    let wt = dev.join("worktree");
    git(&repo, &["worktree", "add", "-q", "--detach", wt.to_str().unwrap()]);
    let pack = repo.join(".git/objects/pack");
    std::fs::write(pack.join("tmp_pack_one"), b"1234").unwrap();
    std::fs::write(pack.join("tmp_pack_two"), b"123456").unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(41 * 86400);
    let new = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 86400);
    for (name, time) in [("tmp_pack_one", old), ("tmp_pack_two", new)] {
        std::fs::File::open(pack.join(name)).unwrap().set_times(std::fs::FileTimes::new().set_modified(time)).unwrap();
    }
    let cfg = Config::load().unwrap();
    let cat = catalog::load(&cfg);
    assert!(cat.errors.is_empty(), "{:?}", cat.errors);
    let opts = ScanOptions { roots: Some(vec![dev.clone()]), ..Default::default() };
    let report = scan::scan(&cfg, &cat, &opts);
    let items: Vec<_> = report.items.iter().filter(|i| i.rule == "git.pack-garbage").collect();
    assert_eq!(items.len(), 1, "{:?}", report.items);
    let item = items[0];
    assert_eq!(item.bytes, 10);
    assert!(item.report_only);
    assert_eq!(item.bucket, "elsewhere");
    assert!(cat.bucket(&item.bucket).unwrap().report_only);
    assert_eq!(item.project.as_deref(), repo.to_str());
    assert_eq!(item.meta["pack_garbage"].as_array().unwrap().len(), 2);
    let files = item.meta["pack_garbage"].as_array().unwrap();
    assert_eq!(files[0]["age_days"], 41);
    assert_eq!(files[1]["age_days"], 2);
    assert_eq!(item.last_used, files[1]["modified"].as_i64());
    assert!(item.reasons.iter().any(|r| r.contains("41 days") && r.contains("fetch or repack")));
    assert!(cat.plans.iter().all(|p| !plan::eligible(p, item)));
    let result = clean::clean(&[item.clone()], &cat, &clean::CleanOptions { mode: RiskLevel::Force, ..Default::default() });
    assert_eq!(result.results[0].status, "skipped");
    // A cached scan's age_days is a snapshot; text uses the modification time instead.
    let mut display_report = report.clone();
    let shown = display_report.items.iter_mut().find(|i| i.id == item.id).unwrap();
    shown.meta.get_mut("pack_garbage").unwrap()[0]["age_days"] = serde_json::json!(999);
    scan::save_report(&display_report).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_poo"))
        .args(["show", &item.id, "--text"])
        .env("HOME", &home).env("POO_HOME", base.join("poo"))
        .env("POO_ISOLATED", "1").env("POO_NO_UPDATE_CHECK", "1")
        .env_remove("POO_CONFIG_DIR").env_remove("POO_STATE_DIR")
        .output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("4 B  tmp_pack_one  41 days ago"), "{text}");
    assert!(text.contains("6 B  tmp_pack_two  2 days ago"), "{text}");
    assert!(!text.contains("pack_garbage") && !text.contains("inside"), "{text}");
    // A scoped scan of the worktree must not inspect the common store outside its root.
    let scoped = scan::scan(&cfg, &cat, &ScanOptions { roots: Some(vec![wt]), ..Default::default() });
    assert!(!scoped.items.iter().any(|i| i.rule == "git.pack-garbage"));
    let alternates = repo.join(".git/objects/info/alternates");
    let alternate = base.join("alternate");
    std::fs::create_dir_all(&alternate).unwrap();
    git(&alternate, &["init", "-q"]);
    std::fs::write(&alternates, format!("{}\n", alternate.join(".git/objects").display())).unwrap();
    let alternate_store = scan::scan(&cfg, &cat, &opts);
    assert!(!alternate_store.items.iter().any(|i| i.rule == "git.pack-garbage"));
    std::fs::remove_file(alternates).unwrap();
    let moved = repo.join(".git/objects/pack-moved");
    std::fs::rename(&pack, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &pack).unwrap();
    let linked = scan::scan(&cfg, &cat, &opts);
    assert!(!linked.items.iter().any(|i| i.rule == "git.pack-garbage"));
    std::fs::remove_file(&pack).unwrap();
    std::fs::rename(&moved, &pack).unwrap();
    let objects = repo.join(".git/objects");
    let moved_objects = repo.join(".git/objects-moved");
    std::fs::rename(&objects, &moved_objects).unwrap();
    std::os::unix::fs::symlink(&moved_objects, &objects).unwrap();
    let linked = scan::scan(&cfg, &cat, &opts);
    assert!(!linked.items.iter().any(|i| i.rule == "git.pack-garbage"));
    std::fs::remove_file(&objects).unwrap();
    std::fs::rename(&moved_objects, &objects).unwrap();
    std::fs::remove_file(pack.join("tmp_pack_one")).unwrap();
    std::fs::remove_file(pack.join("tmp_pack_two")).unwrap();
    let orphan = pack.join(format!("pack-{}.pack", "a".repeat(40)));
    std::fs::write(&orphan, b"orphan").unwrap();
    let orphaned = scan::scan(&cfg, &cat, &opts);
    assert!(orphaned.items.iter().any(|i| i.rule == "git.pack-garbage" && i.bytes == 6));
}
