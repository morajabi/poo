//! `poo history` explains a delete after the item and its report are gone: who asked, the
//! rule and its reasons then, the risks accepted and what ran. It answers for a missing path,
//! for what was inside a folder that went whole, and for pruned backups. Throwaway HOME and
//! POO_HOME. One test: env vars are process-wide.
#![cfg(target_os = "macos")]

use poo::backup::{self, Backup};
use poo::catalog;
use poo::clean::{self, CleanOptions};
use poo::config::{BackupConfig, Config};
use poo::model::*;
use std::path::Path;

fn item(path: &Path, action: serde_json::Value) -> Item {
    std::fs::create_dir_all(path).unwrap();
    std::fs::write(path.join("blob"), vec![1u8; 9_000]).unwrap();
    serde_json::from_value(serde_json::json!({
        "id": poo::util::short_hash(&path.to_string_lossy()), "path": path, "name": path.file_name().unwrap().to_string_lossy(),
        "rule": "fake.cache", "bucket": "caches", "group": "G", "bytes": 9_000, "total_bytes": 9_000, "files": 1, "tier": "cold",
        "cost": "rebuild", "last_used": poo::util::now() - 40 * 86400, "reasons": ["last used 40d ago"], "action": action,
    }))
    .unwrap()
}

#[test]
fn a_delete_can_be_explained_afterwards() {
    let base = std::env::temp_dir().join(format!("poo-trace-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let base = std::fs::canonicalize(&base).unwrap();
    let home = base.join("home");
    std::fs::create_dir_all(home.join("tools")).unwrap();
    std::fs::create_dir_all(base.join("poo/config/mods")).unwrap();
    std::fs::write(
        base.join("poo/config/mods/fake.toml"),
        "[[rule]]\nid = \"fake.cache\"\nname = \"Fake\"\nbucket = \"caches\"\nkind = \"path\"\npaths = [\"~/tools/*\"]\ncost = \"none\"\n",
    )
    .unwrap();
    std::env::set_var("HOME", &home);
    std::env::set_var("POO_HOME", base.join("poo"));
    std::env::set_var("POO_CLEAN_ONLY_UNDER", &home);
    std::env::set_var("POO_NO_TELEMETRY", "1");
    std::env::remove_var("POO_STATE_DIR");
    std::env::remove_var("POO_READ_ONLY");
    let cat = catalog::load(&Config::load().unwrap());
    assert!(cat.errors.is_empty(), "{:?}", cat.errors);
    let opts = CleanOptions { mode: RiskLevel::Force, actor: "mcp".into(), unattended: true, ..Default::default() };

    let plain = home.join("tools/plain");
    let tool = home.join("tools/tool");
    let mut deleted = item(&plain, serde_json::json!({"kind": "delete"}));
    deleted.risks.push(Risk::new("recent", RiskLevel::Force, "written an hour ago"));
    let ran = item(&tool, serde_json::json!({"kind": "command", "command": ["/bin/rm", "-r", "{path}"]}));
    let id = deleted.id.clone();

    // A dry run deletes nothing, so it leaves no trace.
    clean::clean(&[deleted.clone()], &cat, &CleanOptions { dry_run: true, ..opts.clone() });
    assert!(clean::history(10).is_empty());

    let res = clean::clean(&[deleted, ran], &cat, &opts);
    assert_eq!(res.cleaned, 2, "{:?}", res.results);
    assert!(!plain.exists() && !tool.exists());

    let key = plain.to_string_lossy().to_string();
    let found = clean::history_of(&key, 10);
    assert_eq!(found.len(), 1, "{found:?}");
    let e = &found[0];
    assert_eq!(e["why"], serde_json::json!(["last used 40d ago"]));
    let accepted = e["accepted"].as_array().unwrap();
    assert!(accepted.contains(&"recent: written an hour ago".into()), "{accepted:?}");
    // The clean's own recheck counts too: the test just wrote the file.
    assert!(accepted.iter().any(|a| a.as_str().unwrap().contains("since the scan")), "{accepted:?}");
    assert_eq!(e["action"], "delete");
    assert_eq!(e["version"], poo::VERSION);
    assert_eq!((&e["actor"], &e["unattended"], &e["mode"]), (&"mcp".into(), &true.into(), &"in-use".into()));
    assert!(e["last_used"].is_i64());
    assert!(e.get("status").is_none(), "a clean has no status; readers go by that: {e}");

    // By id, by something that was inside it, and by a folder above it; not by a lookalike.
    assert_eq!(clean::history_of(&id, 10), found);
    assert_eq!(clean::history_of(&plain.join("deep/file").to_string_lossy(), 10), found);
    assert_eq!(clean::history_of(&home.join("tools").to_string_lossy(), 10).len(), 2);
    assert!(clean::history_of(&home.join("tools/plain2").to_string_lossy(), 10).is_empty());
    let by_tool = clean::history_of(&tool.to_string_lossy(), 1);
    // Asked by id from inside a folder that was cleaned once: only that item.
    std::fs::create_dir_all(&plain).unwrap();
    std::env::set_current_dir(&plain).unwrap();
    assert_eq!(clean::history_of(by_tool[0]["id"].as_str().unwrap(), 10), by_tool);
    assert_eq!(clean::history_of("deep/file", 10), found, "a relative path");
    std::env::set_current_dir(&base).unwrap();
    assert_eq!(by_tool[0]["command"], serde_json::json!(["/bin/rm", "-r", tool]));

    // A backup poo expires on its own is gone for good: who, why and what it held stay.
    let copy = backup::new_folder("old").unwrap();
    std::fs::write(copy.join(".env"), "x").unwrap();
    let b: Backup = serde_json::from_value(serde_json::json!({
        "id": "", "at": poo::util::now() - 90 * 86400, "kind": "files", "label": "old", "source": home.join("dev/old"),
        "path": copy, "files": 1, "bytes": 1, "head": "abc123",
    }))
    .unwrap();
    backup::record(b).unwrap();
    backup::enforce(&BackupConfig { auto_prune_days: 30, ..Default::default() }, "schedule:nightly");
    assert!(!copy.exists());
    let pruned = clean::history_of(&home.join("dev/old").to_string_lossy(), 10);
    assert_eq!(pruned.len(), 1, "{pruned:?}");
    assert_eq!((&pruned[0]["status"], &pruned[0]["actor"], &pruned[0]["bytes"]), (&"pruned".into(), &"schedule:nightly".into(), &0.into()));
    assert!(pruned[0]["reason"].as_str().unwrap().contains("auto_prune_days (30)"), "{pruned:?}");
    assert_eq!(pruned[0]["backup"]["head"], "abc123");

    the_log_stays_bounded(&base.join("poo/state"), &home, &cat, &opts);

    let _ = std::fs::remove_dir_all(&base);
}

/// Past its size the log moves aside once: the latest part always stays readable, the oldest
/// goes, and a short new log never replaces a long old one.
fn the_log_stays_bounded(state: &Path, home: &Path, cat: &catalog::Catalog, opts: &CleanOptions) {
    let (log, old) = (state.join("history.jsonl"), state.join("history.old.jsonl"));
    let clean_one = |name: &str| {
        let res = clean::clean(&[item(&home.join("tools").join(name), serde_json::json!({"kind": "delete"}))], cat, opts);
        assert_eq!(res.cleaned, 1, "{:?}", res.results);
    };
    let known = |name: &str| clean::history_of(&home.join("tools").join(name).to_string_lossy(), 10).len();
    let fill = || {
        use std::io::Write;
        let line = format!("{{\"at\":1,\"bytes\":0,\"path\":\"/filler\",\"notes\":[\"{}\"]}}\n", "x".repeat(10_000));
        let text = line.repeat((clean::HISTORY_BYTES as usize) / line.len() + 1);
        std::fs::OpenOptions::new().create(true).append(true).open(&log).unwrap().write_all(text.as_bytes()).unwrap();
    };
    clean_one("first");
    assert!(!old.exists(), "small: one file");
    fill();
    clean_one("second");
    assert!(old.exists() && !log.exists(), "moved aside whole");
    clean_one("third");
    clean_one("fourth");
    assert!(std::fs::metadata(&log).unwrap().len() < 10_000, "a short log stays put");
    assert_eq!([known("first"), known("second"), known("third")], [1, 1, 1], "both files are read");
    assert_eq!(clean::history(1)[0]["name"], "fourth", "newest first across them");
    fill();
    clean_one("fifth");
    assert_eq!([known("first"), known("second")], [0, 0], "the oldest part went");
    assert_eq!([known("third"), known("fifth")], [1, 1]);
    let total: u64 = [&log, &old].iter().filter_map(|p| std::fs::metadata(p).ok()).map(|m| m.len()).sum();
    assert!(total < 2 * clean::HISTORY_BYTES + 100_000, "{total}");
}
