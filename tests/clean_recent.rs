//! A folder used after the scan is not cleaned by the tier the scan gave it: the clean looks
//! at what changed inside it since. Scans a sandbox with `poo scan --root`, touches a file in
//! an unused build folder, and cleans it by id with the real binary, in a throwaway HOME and
//! POO_HOME.
#![cfg(target_os = "macos")]

use serde_json::Value;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, SystemTime};

fn poo(dir: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_poo"));
    c.env("HOME", dir.join("home"))
        .env("TMPDIR", dir.join("tmp"))
        .env("POO_HOME", dir.join("poo"))
        .env("POO_CLEAN_ONLY_UNDER", dir.join("home/dev"))
        .env("POO_NO_UPDATE_CHECK", "1")
        .env("POO_NO_TELEMETRY", "1")
        .env_remove("POO_READ_ONLY")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME")
        .env_remove("POO_CONFIG_DIR")
        .env_remove("POO_STATE_DIR");
    c
}

fn json(c: &mut Command) -> Value {
    let out = c.output().unwrap();
    serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
}

fn age(p: &Path, when: SystemTime) {
    std::fs::File::open(p).unwrap().set_times(std::fs::FileTimes::new().set_accessed(when).set_modified(when)).unwrap();
}

fn first(v: &Value) -> (String, String, Vec<String>) {
    let r = &v["results"][0];
    let warnings = r["warnings"].as_array().map(|a| a.iter().filter_map(|w| w.as_str().map(String::from)).collect()).unwrap_or_default();
    (r["status"].as_str().unwrap_or_default().into(), r["reason"].as_str().unwrap_or_default().into(), warnings)
}

#[test]
fn a_folder_used_after_the_scan_is_refused_below_include_in_use() {
    let dir = std::env::temp_dir().join(format!("poo-clean-recent-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for d in ["tmp", "poo/config", "home/dev/app/src", "home/dev/app/target/debug/deps"] {
        std::fs::create_dir_all(dir.join(d)).unwrap();
    }
    let dir = std::fs::canonicalize(dir).unwrap();
    let app = dir.join("home/dev/app");
    std::fs::write(app.join("Cargo.toml"), "[package]\n").unwrap();
    std::fs::write(app.join("src/main.rs"), "fn main() {}\n").unwrap();
    let target = app.join("target");
    let bin = target.join("debug/deps/app-1234");
    std::fs::write(&bin, vec![7u8; 2_000_000]).unwrap();
    std::fs::write(target.join(".rustc_info.json"), "{}").unwrap();
    // Nobody has touched the project in 60 days: its build is unused.
    let old = SystemTime::now() - Duration::from_secs(60 * 86400);
    for f in [&bin, &target.join(".rustc_info.json"), &app.join("Cargo.toml"), &app.join("src/main.rs")] {
        age(f, old);
    }
    for d in ["debug/deps", "debug", ""] {
        age(&target.join(d), old);
    }
    for d in [app.join("src"), app.clone()] {
        age(&d, old);
    }
    std::fs::write(dir.join("poo/config/config.toml"), "[scan]\nmin_item_bytes = 1000000\n").unwrap();

    let out = poo(&dir).args(["scan", "--root"]).arg(dir.join("home/dev")).arg("--json").output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let r = json(poo(&dir).args(["ls", "--json"]));
    let item = r["items"].as_array().unwrap().iter().find(|i| i["path"].as_str() == Some(&*target.to_string_lossy())).unwrap_or_else(|| panic!("{}", r)).clone();
    assert_eq!(item["tier"], "cold", "{}", item);
    let id = item["id"].as_str().unwrap().to_string();

    // A build writes into it a minute after the scan.
    std::fs::write(target.join("debug/deps/app-5678"), "new").unwrap();

    let v = json(poo(&dir).args(["clean", &id, "--yes", "--json"]));
    let (s, why, _) = first(&v);
    assert_eq!(s, "skipped", "cleaned a folder used after the scan: {}", v);
    assert!(why.contains("since the scan") && why.contains("--include-in-use"), "{}", why);
    assert!(bin.exists());

    // An agent cleaning on its own (autonomy tier) is refused the same way.
    let v = json(poo(&dir).args(["clean", &id, "--yes", "--json", "--max-tier", "auto"]));
    assert_eq!(first(&v).0, "skipped", "{}", v);
    assert!(bin.exists());

    // Someone who knows says so: cleaned, with the warning.
    let v = json(poo(&dir).args(["clean", &id, "--yes", "--json", "--include-in-use"]));
    let (s, why, warnings) = first(&v);
    assert_eq!(s, "cleaned", "{}", why);
    assert!(warnings.iter().any(|w| w.starts_with("recent:") && w.contains("since the scan")), "{:?}", warnings);
    assert!(!bin.exists());

    let _ = std::fs::remove_dir_all(&dir);
}

fn item(path: &Path, tier: &str, last_used: i64) -> poo::model::Item {
    serde_json::from_value(serde_json::json!({
        "id": "x", "path": path, "name": "x", "rule": "rust.target", "bucket": "build", "group": "G", "bytes": 1, "total_bytes": 1,
        "files": 1, "tier": tier, "cost": "rebuild", "reasons": [], "action": {"kind": "delete"}, "last_used": last_used,
    }))
    .unwrap()
}

#[test]
fn the_recheck_never_takes_a_partial_look_as_unused() {
    use poo::clean::CleanOptions;
    use poo::model::{RiskLevel, Tier};
    use poo::recent::{newer_than, Found};
    let cat = poo::catalog::load(&poo::config::Config::default());
    let admit_ = |i: &poo::model::Item, o: &CleanOptions| poo::recent::admit(i, cat.rule(&i.rule), o);
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("poo-recent-walk-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("a/b/c")).unwrap();
    let dir = std::fs::canonicalize(dir).unwrap();
    let t = poo::util::now();
    let hours_ago = |h: u64| SystemTime::now() - Duration::from_secs(h * 3600);
    let opts = |mode, max_tier| CleanOptions { mode, max_tier: Some(max_tier), ..Default::default() };
    std::fs::write(dir.join("a/b/c/old"), "x").unwrap();
    age(&dir.join("a/b/c/old"), hours_ago(24 * 40));
    let baseline = t - 30 * 86400;

    // Nothing since the scan: admitted in every mode, after a full look.
    assert_eq!(newer_than(&dir, baseline, t - 3600, &[], Duration::from_secs(20)), Found::Nothing);
    assert!(admit_(&item(&dir, "cold", baseline), &opts(RiskLevel::Standard, Tier::Cold)).unwrap().is_empty());

    // Finder looking is not use.
    std::fs::write(dir.join("a/.DS_Store"), "x").unwrap();
    assert_eq!(newer_than(&dir, baseline, t - 3600, &[], Duration::from_secs(20)), Found::Nothing);

    // Used three hours ago, after a scan a while back: not hot, but no longer cold either. A run
    // limited to cold (an agent on its own, a schedule) leaves it; one that takes warm does not.
    std::fs::write(dir.join("a/b/used"), "x").unwrap();
    age(&dir.join("a/b/used"), hours_ago(3));
    let why = admit_(&item(&dir, "cold", baseline), &opts(RiskLevel::Standard, Tier::Cold)).unwrap_err();
    assert!(why.contains("since the scan") && why.contains("no longer"), "{}", why);
    assert!(admit_(&item(&dir, "cold", baseline), &opts(RiskLevel::Force, Tier::Cold)).is_err(), "a lower limit holds in every mode");
    assert!(admit_(&item(&dir, "cold", baseline), &opts(RiskLevel::Standard, Tier::Warm)).is_ok());
    // Items listed on their own inside it stay when it is cleaned: their use is theirs.
    assert_eq!(newer_than(&dir, baseline, t - 3600, &[dir.join("a/b")], Duration::from_secs(20)), Found::Nothing);

    // A folder it cannot read could hold anything: refused below --include-in-use.
    std::fs::remove_file(dir.join("a/b/used")).unwrap();
    let locked = dir.join("a/locked");
    std::fs::create_dir_all(&locked).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    assert!(matches!(newer_than(&dir, baseline, t - 3600, &[], Duration::from_secs(20)), Found::Unknown(_)));
    let why = admit_(&item(&dir, "cold", baseline), &opts(RiskLevel::Standard, Tier::Warm)).unwrap_err();
    assert!(why.contains("cannot tell") && why.contains("--include-in-use"), "{}", why);
    let warnings = admit_(&item(&dir, "cold", baseline), &opts(RiskLevel::Force, Tier::Warm)).unwrap();
    assert!(warnings.iter().any(|w| w.starts_with("recent:")), "{:?}", warnings);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();

    // Out of time before it looked everywhere: could not tell, never unused.
    assert!(matches!(newer_than(&dir, baseline, t - 3600, &[], Duration::ZERO), Found::Unknown(_)));

    // A file used just now ends the walk at once.
    std::fs::write(dir.join("a/b/c/now"), "x").unwrap();
    assert!(matches!(newer_than(&dir, baseline, t - 3600, &[], Duration::ZERO), Found::Unknown(_)), "the limit is checked before any read");
    assert!(matches!(newer_than(&dir, baseline, t - 3600, &[], Duration::from_secs(20)), Found::Newer(n) if n >= t - 3600));
    let why = admit_(&item(&dir, "idle", baseline), &opts(RiskLevel::Standard, Tier::Warm)).unwrap_err();
    assert!(why.contains("since the scan") && why.contains("--include-in-use"), "{}", why);
    // Junk does not depend on use (nothing to rebuild), so it is not walked...
    assert!(admit_(&item(&dir, "junk", baseline), &opts(RiskLevel::Standard, Tier::Warm)).is_ok());
    // ...unless its rule lists only what sat untouched (temp files), or it keeps items inside
    // it: then any change since the scan means the scan's choice no longer holds.
    let mut temp = item(&dir, "junk", baseline);
    temp.rule = "junk.temp".into();
    let why = admit_(&temp, &opts(RiskLevel::Standard, Tier::Warm)).unwrap_err();
    assert!(why.contains("changed") && why.contains("since the scan") && why.contains("--include-in-use"), "{}", why);
    let mut keeps = item(&dir, "junk", baseline);
    keeps.meta.insert("inner".into(), serde_json::json!([dir.join("a/b").to_string_lossy()]));
    assert!(admit_(&keeps, &opts(RiskLevel::Standard, Tier::Warm)).is_err(), "what it keeps was chosen at scan time");
    std::fs::remove_file(dir.join("a/b/c/now")).unwrap();
    // Every file in it is older than that scan now, but the folder itself was put here after it
    // (a package unpacked just now is all from 1985).
    assert_eq!(newer_than(&dir, baseline, i64::MIN, &[], Duration::from_secs(20)), Found::Nothing);
    let why = admit_(&temp, &opts(RiskLevel::Standard, Tier::Warm)).unwrap_err();
    assert!(why.contains("changed") && why.contains("since the scan"), "{}", why);
    temp.last_used = poo::fsutil::changed_at(&dir);
    assert!(admit_(&temp, &opts(RiskLevel::Standard, Tier::Warm)).is_ok(), "nothing changed since the scan");

    let _ = std::fs::remove_dir_all(&dir);
}
