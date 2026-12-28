//! A command whose program lives in the item ({path}/bin/evict) runs that program or
//! nothing: when it is gone, no other tool of the same name runs in its place.
#![cfg(unix)]

use poo::catalog;
use poo::clean::{self, CleanOptions};
use poo::config::Config;
use poo::model::*;
use std::os::unix::fs::PermissionsExt;

#[test]
fn a_program_inside_the_item_is_that_one_or_none() {
    let base = std::env::temp_dir().join(format!("poo-placeholder-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let base = std::fs::canonicalize(&base).unwrap();
    let home = base.join("home");
    let item_dir = home.join("cache/tool-x");
    std::fs::create_dir_all(&item_dir).unwrap();
    std::fs::write(item_dir.join("data"), "x").unwrap();
    // Another `evict` the minimal PATH would find.
    let other = home.join(".local/bin/evict");
    std::fs::create_dir_all(other.parent().unwrap()).unwrap();
    std::fs::write(&other, format!("#!/bin/sh\ntouch {}/OTHER-RAN\n", base.display())).unwrap();
    std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::env::set_var("HOME", &home);
    std::env::set_var("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
    std::env::set_var("POO_HOME", base.join("poo"));
    std::env::set_var("POO_CLEAN_ONLY_UNDER", &home);
    std::env::set_var("POO_NO_TELEMETRY", "1");
    std::fs::create_dir_all(base.join("poo/config/mods")).unwrap();
    std::fs::write(
        base.join("poo/config/mods/team.toml"),
        r#"
[[rule]]
id = "team.tool-x"
name = "Tool X cache"
bucket = "caches"
kind = "path"
paths = ["~/cache/tool-x"]
command = ["{path}/bin/evict", "--all"]
cost = "rebuild"
"#,
    )
    .unwrap();
    let cat = catalog::load(&Config::default());
    assert!(cat.rule("team.tool-x").is_some(), "mod loads");

    let item: Item = serde_json::from_value(serde_json::json!({
        "id": "abc123abc123", "path": item_dir, "name": "tool-x", "rule": "team.tool-x",
        "bucket": "caches", "group": "G", "bytes": 1, "total_bytes": 1, "total_frees": 1, "files": 1,
        "tier": "cold", "cost": "rebuild", "reasons": [],
        "action": {"kind": "command", "command": ["{path}/bin/evict", "--all"]},
    }))
    .unwrap();
    let force = CleanOptions { mode: RiskLevel::Force, ..Default::default() };
    let res = clean::clean(&[item], &cat, &force);
    assert!(!base.join("OTHER-RAN").exists(), "another evict ran: {:?}", res.results[0]);
    assert_ne!(res.results[0].status, "cleaned", "{:?}", res.results[0]);
    let _ = std::fs::remove_dir_all(&base);
}
