//! Experimental Windows support: poo scans and reports, and refuses every clean. Runs only
//! on Windows, in a throwaway HOME and POO_HOME with `scan --root` on a sandbox.
#![cfg(windows)]

use poo::clean::{floor_check, NOT_ON_WINDOWS};
use poo::model::*;
use std::path::{Path, PathBuf};
use std::process::Command;

fn poo_in(home: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_poo"))
        .args(args)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("POO_HOME", home.join(".poo"))
        .env("POO_ISOLATED", "1")
        .env("POO_NO_UPDATE_CHECK", "1")
        .env("POO_NO_TELEMETRY", "1")
        .env("POO_AGENT", "0")
        .env("COLUMNS", "80")
        .output()
        .unwrap()
}

fn sandbox(name: &str) -> (PathBuf, PathBuf) {
    let home = std::env::temp_dir().join(format!("poo-win-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let app = home.join("dev").join("app");
    std::fs::create_dir_all(app.join("target").join("debug")).unwrap();
    std::fs::write(app.join("Cargo.toml"), "[package]\nname = \"app\"\n").unwrap();
    std::fs::write(app.join("target").join("debug").join("big"), vec![1u8; 3_000_000]).unwrap();
    std::fs::create_dir_all(app.join("node_modules").join("left-pad")).unwrap();
    std::fs::write(app.join("package.json"), "{}").unwrap();
    std::fs::write(app.join("node_modules").join("left-pad").join("index.js"), vec![b'x'; 2_000_000]).unwrap();
    (home, app)
}

fn items(home: &Path) -> Vec<serde_json::Value> {
    let o = poo_in(home, &["ls", "-n", "0", "--json"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    v["items"].as_array().unwrap().clone()
}

#[test]
fn scan_finds_build_output_and_clean_refuses() {
    let (home, app) = sandbox("scan");
    let o = poo_in(&home, &["scan", "--root", home.join("dev").to_str().unwrap(), "--json"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let found = items(&home);
    // Report paths are canonical: long names, no \\?\ prefix.
    let (home, app) = (poo::util::canonicalize(&home).unwrap(), poo::util::canonicalize(&app).unwrap());
    let path_of = |i: &serde_json::Value| PathBuf::from(i["path"].as_str().unwrap());
    let target = found.iter().find(|i| path_of(i) == app.join("target")).unwrap_or_else(|| panic!("no target in {:?}", found));
    assert!(found.iter().any(|i| path_of(i) == app.join("node_modules")), "no node_modules in {:?}", found);
    assert!(found.iter().all(|i| path_of(i).starts_with(home.join("dev"))), "outside the root: {:?}", found);
    assert!(target["bytes"].as_u64().unwrap() >= 3_000_000, "{}", target);
    let id = target["id"].as_str().unwrap();

    // A real clean is an error, in every mode, and nothing moves.
    for mode in [&[][..], &["--force"][..], &["--dangerously-include-protected"][..]] {
        let mut args = vec!["clean", id, "--yes", "--json"];
        args.extend(mode);
        let o = poo_in(&home, &args);
        assert!(!o.status.success(), "{:?} succeeded", args);
        assert!(String::from_utf8_lossy(&o.stderr).contains("not supported on Windows"), "{}", String::from_utf8_lossy(&o.stderr));
    }
    let o = poo_in(&home, &["free", "1M", "--yes", "--json"]);
    assert!(!o.status.success(), "free succeeded");

    // A dry run names the reason for each item.
    let o = poo_in(&home, &["clean", id, "--dry-run", "--json"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["results"][0]["status"], "skipped", "{}", v);
    assert_eq!(v["results"][0]["reason"], NOT_ON_WINDOWS, "{}", v);

    assert!(app.join("target").join("debug").join("big").exists());
    assert!(app.join("node_modules").join("left-pad").join("index.js").exists());
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn the_floor_refuses_everything() {
    let (home, app) = sandbox("floor");
    let user = std::env::var("USERPROFILE").unwrap();
    for p in [
        app.join("target").to_string_lossy().to_string(),
        format!(r"{}\AppData\Local\Temp\poo-x", user),
        r"C:\Windows\Temp".to_string(),
        r"C:\Program Files\Git".to_string(),
        r"C:\ProgramData".to_string(),
        r"D:\dev\app\target".to_string(),
        "docker://images".to_string(),
    ] {
        let item = Item {
            id: "x".into(),
            path: p.clone(),
            name: "x".into(),
            rule: "rust.target".into(),
            bucket: "build".into(),
            group: "Rust".into(),
            tags: vec![],
            bytes: 1,
            total_bytes: 1,
            files: 1,
            last_used: None,
            tier: Tier::Cold,
            cost: Cost::Rebuild,
            reasons: vec![],
            rebuild: None,
            project: None,
            repo: None,
            agent: None,
            action: Action { kind: ActionKind::Delete, command: None },
            risks: vec![],
            safeguards: vec![],
            children: vec![],
            meta: Default::default(),
            frees: 0,
            total_frees: None,
            report_only: false,
            recommend: None,
        };
        for mode in [RiskLevel::Standard, RiskLevel::Force, RiskLevel::Danger] {
            for kind in [ActionKind::Delete, ActionKind::Trash, ActionKind::Command] {
                let it = Item { action: Action { kind, command: None }, ..item.clone() };
                assert_eq!(floor_check(&it, Some(RuleKind::Artifact), true, mode).unwrap_err(), NOT_ON_WINDOWS, "{} {:?} {:?}", p, mode, kind);
            }
        }
    }
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn deleting_primitives_refuse() {
    let (home, app) = sandbox("delete");
    assert!(poo::delete::erase(&app.join("target"), false).is_err());
    assert!(poo::delete::bury(&app.join("target"), None).is_err());
    assert!(app.join("target").join("debug").join("big").exists());
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn process_list_is_unknown_so_clean_would_skip() {
    assert!(poo::procs::try_list().is_none());
}

#[test]
fn only_the_installer_updates_poo() {
    let m = poo::update::managed_by(Path::new(r"C:\Users\me\AppData\Local\Programs\poo\poo.exe")).unwrap();
    assert!(m.contains("install.ps1"), "{}", m);
}
