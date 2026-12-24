#![cfg(unix)]

use serde_json::Value;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

#[test]
fn docker_build_cache_scan_and_history() {
    let dir = std::env::temp_dir().join(format!("poo-docker-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    let docker = dir.join("docker");
    std::fs::write(
        &docker,
        r#"#!/bin/sh
case "$*" in
    "context inspect "*) echo '{"Name":"test","Endpoints":{"docker":{"Host":"unix:///test.sock"}}}' ;;
    info|"--context test info"*) exit 0 ;;
    "--context test system df "*)
        echo '{"Type":"Build Cache","Size":"4GB","Reclaimable":"4GB"}' ;;
    "--context test builder du --format json")
        [ "$MODE" != old-buildx ] || exit 125
        echo '{"ID":"old","Type":"regular","Reclaimable":true,"Shared":false,"LastUsedAt":"8 days ago","Size":"1.3GB"}' ;;
    "--context test builder prune -f --filter until=168h")
        case "$MODE" in
            old-buildx) echo 'Total reclaimed space: 1.25GB' ;;
            no-total) echo 'Done' ;;
            *) printf 'ID\tRECLAIMABLE\tSIZE\nTotal:\t1.25GB\n' ;;
        esac ;;
    *) exit 1 ;;
esac
"#,
    )
    .unwrap();
    std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();

    let cat = poo::catalog::load(&poo::config::Config::default());
    let off: Vec<_> = cat.rules.iter().filter(|r| r.id != "docker.engine").map(|r| format!("{:?}", r.id)).collect();
    for mode in ["ages", "old-buildx", "no-total"] {
        let home = dir.join(mode);
        std::fs::create_dir_all(home.join("poo/config")).unwrap();
        std::fs::create_dir(home.join("root")).unwrap();
        let poo = |args: &[&str]| -> Value {
            let out = Command::new(env!("CARGO_BIN_EXE_poo"))
                .env_clear()
                .env("HOME", &home)
                .env("POO_HOME", home.join("poo"))
                .env("PATH", format!("{}:/usr/bin:/bin", dir.display()))
                .env("POO_NO_UPDATE_CHECK", "1")
                .env("POO_NO_TELEMETRY", "1")
                .env("MODE", mode)
                .args(args)
                .arg("--json")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{mode} {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            serde_json::from_slice(&out.stdout).unwrap()
        };
        std::fs::write(
            home.join("poo/config/config.toml"),
            format!(
                "roots = [{:?}]\ndisabled_rules = [{}]\n",
                home.join("root"),
                off.join(", ")
            ),
        )
        .unwrap();

        poo(&["scan"]);
        let item = &poo(&["ls", "-n", "0"])["items"][0];
        let fallback = mode == "old-buildx";
        assert_eq!(
            item["total_bytes"],
            if fallback { 4_000_000_000u64 } else { 1_300_000_000 }
        );
        assert_eq!(item["reasons"].to_string().contains("upper bound"), fallback);
        poo(&["clean", item["id"].as_str().unwrap(), "--yes"]);
        let entry = &poo(&["history"])["history"][0];
        let estimated = mode == "no-total";
        assert_eq!(entry["bytes"], if estimated { 1_300_000_000 } else { 1_250_000_000 });
        assert_eq!(entry["notes"].to_string().contains("scan estimate"), estimated);
    }
    std::fs::remove_dir_all(dir).unwrap();
}
