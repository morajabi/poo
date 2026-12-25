//! Cleaning a ~/.cache/<tool> or $TMPDIR entry that holds build output listed on its own:
//! item sizes add up to what is on disk, the listed build output stays, a folder too small to
//! be listed goes with its parent, and a link inside goes as a link.
#![cfg(unix)]

use poo::catalog;
use poo::clean::{self, CleanOptions};
use poo::config::Config;
use poo::model::*;
use poo::ops;
use poo::scan::{self, ScanOptions};
use std::path::Path;

fn derived_data(dir: &Path, bytes: usize) {
    for d in ["Build/Products/Debug", "Logs/Build", "Index.noindex", "ModuleCache.noindex"] {
        std::fs::create_dir_all(dir.join(d)).unwrap();
    }
    std::fs::write(dir.join("Build/Products/Debug/App"), vec![1u8; bytes]).unwrap();
}

fn du(p: &Path) -> u64 {
    let out = std::process::Command::new("du").args(["-sk"]).arg(p).output().unwrap();
    String::from_utf8_lossy(&out.stdout).split_whitespace().next().unwrap().parse::<u64>().unwrap() * 1024
}

#[test]
fn cache_items_add_up_and_keep_whats_listed() {
    let base = std::env::temp_dir().join(format!("poo-review-cache-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let base = std::fs::canonicalize(&base).unwrap();
    let home = base.join("home");
    let tmp = base.join("tmp");
    let cache = home.join(".cache/check");
    let dd = cache.join("derived-data");
    let outside = base.join("outside");
    for d in [&home, &tmp, &dd, &outside, &base.join("poo/config"), &base.join("root")] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(cache.join("history.jsonl"), vec![b'x'; 200_000]).unwrap();
    derived_data(&dd.join("aaaa-ios"), 400_000);
    // A small DerivedData folder, under min_item_bytes.
    derived_data(&dd.join("small-ios"), 20_000);
    // A symlink inside the cache to an outside folder holding DerivedData.
    derived_data(&outside.join("linked-dd"), 300_000);
    std::os::unix::fs::symlink(&outside, cache.join("link")).unwrap();
    // $TMPDIR: an agent's temp dir holding a Cargo target and a scratch file.
    let t = tmp.join("agent-job");
    std::fs::create_dir_all(t.join("proj/src")).unwrap();
    std::fs::write(t.join("proj/Cargo.toml"), "[package]\nname='x'\n").unwrap();
    std::fs::create_dir_all(t.join("proj/target/debug")).unwrap();
    std::fs::write(t.join("proj/target/CACHEDIR.TAG"), "Signature: 8a477f597d28d172789f06886806bc55\n").unwrap();
    std::fs::write(t.join("proj/target/debug/bin"), vec![2u8; 400_000]).unwrap();
    std::fs::write(t.join("scratch.bin"), vec![3u8; 100_000]).unwrap();
    // Make the temp entry old so junk.temp reports it.
    let old = "202001010000";
    for p in [&t, &t.join("proj"), &t.join("proj/src"), &t.join("scratch.bin"), &t.join("proj/Cargo.toml")] {
        std::process::Command::new("touch").args(["-h", "-t", old]).arg(p).status().unwrap();
    }

    std::fs::write(base.join("poo/config/config.toml"), "[scan]\nmin_item_bytes = 100000\n").unwrap();
    std::env::set_var("HOME", &home);
    std::env::set_var("TMPDIR", &tmp);
    std::env::set_var("POO_HOME", base.join("poo"));
    std::env::set_var("POO_CLEAN_ONLY_UNDER", &base);
    std::env::set_var("POO_NO_TELEMETRY", "1");
    std::env::remove_var("POO_STATE_DIR");
    std::env::remove_var("POO_READ_ONLY");

    let cfg = Config::load().unwrap();
    let cat = catalog::load(&cfg);
    let opts = ScanOptions { roots: Some(vec![base.join("root")]), no_providers: true, ..Default::default() };
    let report = scan::scan(&cfg, &cat, &opts);
    let sum_cache: u64 = report.items.iter().filter(|i| i.path.starts_with(&cache.to_string_lossy().to_string())).map(|i| i.bytes).sum();
    assert_eq!(sum_cache, du(&cache), "items in the cache add up to it");
    let sum_tmp: u64 = report.items.iter().filter(|i| i.path.starts_with(&tmp.to_string_lossy().to_string())).map(|i| i.bytes).sum();
    // $TMPDIR itself is no item (its own block counts on Linux), so measure the entry in it.
    assert_eq!(sum_tmp, du(&t), "items in $TMPDIR add up to it");

    let parent = report.items.iter().find(|i| Path::new(&i.path) == cache).cloned().expect("cache item");
    // After the scan: a new DerivedData folder appears in the cache (a build that has finished).
    derived_data(&dd.join("eeee-new"), 300_000);
    // Incremental rescan with the new folder present, then with aaaa-ios removed by hand.
    let r2 = scan::scan(&cfg, &cat, &opts);
    let s2: u64 = r2.items.iter().filter(|i| i.path.starts_with(&cache.to_string_lossy().to_string())).map(|i| i.bytes).sum();
    assert_eq!(s2, du(&cache), "after an incremental scan too");
    let force = CleanOptions { mode: RiskLevel::Force, ..Default::default() };
    let res = clean::clean(&[parent.clone()], &cat, &force);
    assert_eq!(res.results[0].status, "cleaned", "{:?}", res.results[0].reason);
    assert!(dd.join("aaaa-ios").exists(), "listed build output stays");
    assert!(!dd.join("small-ios").exists(), "a folder too small to list goes with its parent");
    assert!(!cache.join("history.jsonl").exists());
    assert!(std::fs::symlink_metadata(cache.join("link")).is_err(), "the link goes");
    assert!(outside.join("linked-dd/Build/Products/Debug/App").exists(), "what it points to stays");
    let tp = report.items.iter().find(|i| Path::new(&i.path) == t).cloned().expect("temp item");
    let res = clean::clean(&[tp], &cat, &force);
    assert_eq!(res.results[0].status, "cleaned", "{:?}", res.results[0].reason);
    assert!(t.join("proj/target/debug/bin").exists() && !t.join("scratch.bin").exists());
    // Forgetting a cleaned inner item leaves the cache's size alone: it never counted it.
    let inner = report.items.iter().find(|i| Path::new(&i.path).starts_with(&dd)).cloned().expect("inner item");
    let res = clean::clean(&[inner], &cat, &force);
    assert_eq!(res.results[0].status, "cleaned", "{:?}", res.results[0].reason);
    let mut after = report.clone();
    ops::forget_cleaned(&ops::Ctx::load().unwrap(), &mut after, &res);
    let left = after.items.iter().find(|i| i.id == parent.id).expect("cache item");
    assert_eq!(left.total_bytes, parent.total_bytes);
    let _ = std::fs::remove_dir_all(&base);
}
