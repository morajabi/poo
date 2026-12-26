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
# A relative Docker config resolves against the directory of the inspection,
# including when the same context name exists under HOME.
[ "$PWD/$DOCKER_CONFIG" = "$HOME/root/.docker" ] || exit 124
case "$0" in */other/docker) touch "$HOME/invoked-other" ;; esac
case "$*" in
    "context inspect "*) echo '{"Name":"test","Endpoints":{"docker":{"Host":"unix:///test.sock"}}}' ;;
    *"--context other"*) touch "$HOME/invoked-other"; exit 0 ;;
    "--context test info") exit 0 ;;
    "--context test buildx du") echo "$BUILDX_BUILDER" > "$HOME/probed-builder" ;;
    "--context test system df "*)
        echo '{"Type":"Build Cache","Size":"4GB","Reclaimable":"4GB"}' ;;
    "--context test builder du --builder test --format json")
        [ "$MODE" != old-buildx ] || exit 125
        echo '{"ID":"old","Type":"regular","Reclaimable":true,"Shared":false,"LastUsedAt":"2021-07-29T12:36:01Z","Size":"1300000000"}'
        echo '{"ID":"new","Type":"regular","Reclaimable":true,"Shared":false,"LastUsedAt":"2 days ago","Size":"2.7GB"}' ;;
    "--context test builder prune -f --filter until=168h"|"--context test builder prune -f --filter until=168h --builder test")
        [ "$BUILDX_BUILDER" = test ] || exit 1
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
    let other = dir.join("other");
    std::fs::create_dir(&other).unwrap();
    std::fs::copy(&docker, other.join("docker")).unwrap();

    let cat = poo::catalog::load(&poo::config::Config::default());
    let off: Vec<_> = cat.rules.iter().filter(|r| r.id != "docker.engine").map(|r| format!("{:?}", r.id)).collect();
    for mode in ["ages", "old-buildx", "no-total", "changed-cli", "probe-override", "builder-probe"] {
        let home = dir.join(mode);
        std::fs::create_dir_all(home.join("poo/config")).unwrap();
        std::fs::create_dir(home.join("root")).unwrap();
        let poo = |args: &[&str]| -> Value {
            // Both executables report the reviewed endpoint. Running the first
            // after inspecting the second would leave the first unchecked.
            let bin = if mode == "changed-cli" && args[0] == "clean" { &other } else { &dir };
            let out = Command::new(env!("CARGO_BIN_EXE_poo"))
                .env_clear()
                .current_dir(home.join("root"))
                .env("HOME", &home)
                .env("POO_HOME", home.join("poo"))
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .env("DOCKER_CONFIG", ".docker")
                .env("POO_NO_UPDATE_CHECK", "1")
                .env("POO_NO_TELEMETRY", "1")
                .env("MODE", mode)
                .env("BUILDX_BUILDER", "some-other-builder")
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
        let probe = match mode {
            "probe-override" => r#"rule_overrides."docker.engine".probe = ["docker", "--context", "other", "info"]"#,
            "builder-probe" => r#"rule_overrides."docker.engine".probe = ["docker", "buildx", "du"]"#,
            _ => "",
        };
        std::fs::write(
            home.join("poo/config/config.toml"),
            format!(
                "roots = [{:?}]\ndisabled_rules = [{}]\n{probe}\n",
                home.join("root"),
                off.join(", ")
            ),
        )
        .unwrap();

        poo(&["scan"]);
        let item = &poo(&["ls", "-n", "0"])["items"][0];
        let fallback = mode == "old-buildx";
        assert_eq!(item["action"]["command"].to_string().contains("--builder"), !fallback);
        assert_eq!(
            item["total_bytes"],
            if fallback { 4_000_000_000u64 } else { 1_300_000_000 }
        );
        assert_eq!(item["reasons"].to_string().contains("upper bound"), fallback);
        assert_eq!(item["name"].to_string().contains("upper bound"), fallback);
        if matches!(mode, "changed-cli" | "probe-override") {
            let dry = poo(&["clean", item["id"].as_str().unwrap(), "--dry-run"]);
            let result = &dry["results"][0];
            assert_eq!(result["status"], "skipped");
            let reason = if mode == "changed-cli" { "Docker executable changed" } else { "overrides the reviewed target" };
            assert!(result["reason"].as_str().unwrap().contains(reason), "{result}");
            assert!(!home.join("invoked-other").exists());
            continue;
        }
        poo(&["clean", item["id"].as_str().unwrap(), "--yes"]);
        if mode == "builder-probe" {
            assert_eq!(std::fs::read_to_string(home.join("probed-builder")).unwrap().trim(), "test");
        }
        let entry = &poo(&["history"])["history"][0];
        let unknown = mode == "no-total";
        assert_eq!(entry["bytes"], if unknown { 0 } else { 1_250_000_000 });
        assert_eq!(entry["notes"].to_string().contains("unknown"), unknown);
    }
    std::fs::remove_dir_all(dir).unwrap();
}
