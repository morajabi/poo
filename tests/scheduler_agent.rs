//! launchctl can still know a job after Homebrew removed its executable (#77).
#![cfg(target_os = "macos")]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

#[test]
fn diagnostics_require_a_loaded_program_and_recent_tick_but_never_reload_it() {
    let home = std::env::temp_dir().join(format!("poo-scheduler-{}", std::process::id()));
    fs::create_dir(&home).unwrap();
    let home = home.canonicalize().unwrap();
    let stub = home.join("launchctl");
    fs::write(&stub, r#"#!/bin/sh
echo "$1" >> "$HOME/calls"
case "$1" in
    print) test -f "$HOME/active" && test ! -f "$HOME/stopped" ;;
    bootstrap) touch "$HOME/active" ;;
    bootout) rm -f "$HOME/active" ;;
esac
"#).unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
    let state = home.join("state");
    let output = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_poo"))
            .args(args)
            .env_clear()
            .env("PATH", format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", home.display()))
            .env("HOME", &home)
            .env("POO_HOME", &state)
            .env("POO_NO_UPDATE_CHECK", "1")
            .env("POO_NO_TELEMETRY", "1")
            .env("POO_ISOLATED", "1")
            .env("RAYON_NUM_THREADS", "2")
            .output()
            .unwrap()
    };
    let run = |args: &[&str]| {
        let out = output(args);
        assert!(out.status.success(), "{args:?} {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    fs::create_dir_all(state.join("config")).unwrap();
    let config = state.join("config/config.toml");
    let contents = "# keep this comment\n[[schedule]]\nid = \"nightly\"\nplan = \"stale\"\nevery = \"1d\"\n";
    fs::write(&config, contents).unwrap();
    fs::create_dir_all(state.join("state")).unwrap();
    let old = serde_json::json!({"last_run": {"nightly": {
        "at": 1, "status": "ran", "freed_bytes": 4_000_000_000u64,
        "cleaned": 1, "skipped": 0, "failed": 0, "free_after": 0
    }}});
    fs::write(state.join("state/schedules.json"), old.to_string()).unwrap();
    let text = run(&["schedule", "ls", "--text"]);
    let list: serde_json::Value = serde_json::from_str(&run(&["schedule", "ls", "--json"])).unwrap();
    assert!(text.contains("freed 4.00 GB"), "{text}");
    assert!(list["schedules"][0]["last_run"].get("frees").is_none());
    run(&["schedule", "install"]);
    let plist = home.join("Library/LaunchAgents/com.morajabi.poo.scheduler.plist");
    let original = fs::read_to_string(&plist).unwrap();
    let tick = |t: i64| fs::write(state.join("state/schedules.json"), serde_json::json!({"last_tick":t}).to_string()).unwrap();
    let check = |reason: Option<&str>, loaded: bool| {
        for cmd in ["doctor", "schedule"] {
            let text = run(&[cmd, "--text"]);
            let v: serde_json::Value = serde_json::from_str(&run(&[cmd, "--json"])).unwrap();
            assert_eq!(v["agent_loaded"], loaded);
            assert_eq!(v["agent_stopped"], serde_json::json!(reason), "{text}");
            assert_eq!(v["agent_needs_attention"], reason.is_some() && !text.contains("scheduler starting"), "{text}");
            assert_eq!(text.contains("scheduler running"), reason.is_none(), "{text}");
            if let Some(reason) = reason {
                assert!(text.contains(reason) && text.contains("poo schedule install"), "{text}");
            }
        }
    };
    check(Some("no check recorded yet"), true);
    assert!(run(&["doctor", "--text"]).contains("scheduler starting"));
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    fs::File::open(&plist).unwrap().set_modified(old).unwrap();
    check(Some("no check recorded yet"), true);
    assert!(run(&["doctor", "--text"]).contains("scheduler needs attention"));
    tick(poo::util::now() - 3 * 86400);
    check(Some("no check in the last day"), true);
    tick(i64::MAX);
    check(Some("no check in the last day"), true);
    let list: serde_json::Value = serde_json::from_str(&run(&["schedule", "--json"])).unwrap();
    assert!(list["schedules"][0]["next_run"].as_i64().unwrap() <= poo::util::now());
    tick(poo::util::now());
    check(None, true);
    let mut broken = plist::Value::from_file(&plist).unwrap();
    let mut other_home = broken.clone();
    let env = other_home.as_dictionary_mut().unwrap().get_mut("EnvironmentVariables").unwrap().as_dictionary_mut().unwrap();
    env.insert("HOME".into(), plist::Value::String("/another-home".into()));
    other_home.to_file_binary(&plist).unwrap();
    check(Some("the scheduler belongs to another poo config"), true);
    assert!(run(&["doctor", "--text"]).contains("replace the other config"));
    broken.as_dictionary_mut().unwrap().insert("Program".into(), plist::Value::String("/missing".into()));
    broken.to_file_binary(&plist).unwrap();
    check(Some("the launch agent runs another program"), true);
    broken.as_dictionary_mut().unwrap().remove("Program");
    broken.as_dictionary_mut().unwrap().get_mut("ProgramArguments").unwrap().as_array_mut().unwrap()[0] =
        plist::Value::String(home.join("missing/bin/poo").display().to_string());
    broken.to_file_binary(&plist).unwrap();
    check(Some("its program is gone"), true);
    fs::write(home.join("stopped"), "").unwrap();
    check(Some("installed, not loaded"), false);
    run(&["history"]);
    assert_eq!(plist::Value::from_file(&plist).unwrap(), broken);
    let loads = || fs::read_to_string(home.join("calls")).unwrap().lines().filter(|s| *s == "bootstrap").count();
    assert_eq!(loads(), 1);
    run(&["schedule", "install"]);
    assert_eq!(loads(), 2);
    assert_eq!(fs::read_to_string(&plist).unwrap(), original);
    assert_eq!(fs::read_to_string(config).unwrap(), contents);
    // A user can remove a plist without unloading its job. Do not treat
    // another loaded job sharing the label as ours, even on explicit repair.
    fs::remove_file(home.join("stopped")).unwrap();
    fs::remove_file(&plist).unwrap();
    for cmd in ["doctor", "schedule"] {
        let text = run(&[cmd, "--text"]);
        assert!(text.contains("launchctl print") && text.contains("launchctl bootout"), "{text}");
    }
    let before = fs::read_to_string(home.join("calls")).unwrap();
    for action in ["install", "uninstall"] {
        let out = output(&["schedule", action, "--text"]);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("launchctl bootout"), "{out:?}");
        assert!(home.join("active").exists() && !plist.exists());
    }
    assert!(fs::read_to_string(home.join("calls")).unwrap()[before.len()..].lines().all(|l| l == "print"));
    fs::remove_dir_all(&home).unwrap();
}

#[test]
fn launchd_replacements_preserve_ownership_and_roll_back_on_failure() {
    let home = std::env::temp_dir().join(format!("poo-replace-agent-{}", std::process::id()));
    fs::create_dir(&home).unwrap();
    let home = home.canonicalize().unwrap();
    let stub = home.join("launchctl");
    fs::write(
        &stub,
        r#"#!/bin/sh
set -eu
case "$1" in
    print) test ! -f "$HOME/deny-query" && test -f "$HOME/active" ;;
    bootout)
        test -f "$HOME/active" || exit 3
        test ! -f "$HOME/deny-stop" || exit 5
        /bin/rm "$HOME/active" ;;
    bootstrap)
        test ! -f "$HOME/active"
        if test -f "$HOME/fail-once"; then /bin/rm "$HOME/fail-once"; exit 6; fi
        /usr/bin/touch "$HOME/active" ;;
    *) exit 1 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
    let run = |action: &str, config: &str, success: bool| {
        let out = Command::new(env!("CARGO_BIN_EXE_poo"))
            .args(["schedule", action])
            .current_dir(&home)
            .env_clear()
            .env("PATH", &home)
            .env("HOME", &home)
            .env("POO_HOME", config)
            .env("POO_NO_UPDATE_CHECK", "1")
            .env("POO_NO_TELEMETRY", "1")
            .env("POO_ISOLATED", "1")
            .output()
            .unwrap();
        assert_eq!(out.status.success(), success, "{out:?}");
    };
    let plist = home.join("Library/LaunchAgents/com.morajabi.poo.scheduler.plist");
    let active = home.join("active");
    fs::write(home.join("fail-once"), "").unwrap();
    run("install", "old", false);
    assert!(!plist.exists() && !active.exists());
    run("install", "old", true);
    let value = plist::Value::from_file(&plist).unwrap();
    for key in ["StandardOutPath", "StandardErrorPath"] {
        assert_eq!(value.as_dictionary().unwrap()[key].as_string(), home.join("old/state/scheduler.log").to_str());
    }
    value.to_file_binary(&plist).unwrap();
    let original = fs::read(&plist).unwrap();
    fs::write(home.join("deny-stop"), "").unwrap();
    for action in ["install", "uninstall"] {
        run(action, "old", false);
        assert!(active.exists());
        assert_eq!(fs::read(&plist).unwrap(), original);
    }
    // Both operations can be denied, e.g. outside the GUI session.
    fs::write(home.join("deny-query"), "").unwrap();
    run("uninstall", "old", false);
    assert!(active.exists());
    assert_eq!(fs::read(&plist).unwrap(), original);
    fs::remove_file(home.join("deny-query")).unwrap();
    fs::remove_file(home.join("deny-stop")).unwrap();
    fs::write(home.join("fail-once"), "").unwrap();
    run("install", "new", false);
    assert!(active.exists());
    assert_eq!(fs::read(&plist).unwrap(), original);

    // Neither repair nor removal should replace a custom job occupying the same path.
    let other = home.join("other");
    fs::rename(&plist, &other).unwrap();
    std::os::unix::fs::symlink(&other, &plist).unwrap();
    for action in ["install", "uninstall"] {
        run(action, "old", false);
        assert!(plist.is_symlink() && active.exists());
        assert_eq!(fs::read(&other).unwrap(), original);
    }
    fs::remove_file(&plist).unwrap();
    for name in ["Program", "ProgramArguments"] {
        let mut custom = value.clone();
        let dict = custom.as_dictionary_mut().unwrap();
        if name == "Program" {
            dict.insert(name.into(), plist::Value::String("/bin/sh".into()));
        } else {
            dict.get_mut(name).unwrap().as_array_mut().unwrap()[0] = plist::Value::String("/bin/sh".into());
        }
        custom.to_file_binary(&plist).unwrap();
        for action in ["install", "uninstall"] {
            run(action, "old", false);
            assert!(active.exists());
            assert_eq!(plist::Value::from_file(&plist).unwrap(), custom);
        }
    }
    // A failed repair must not start a previously stopped scheduler.
    fs::write(&plist, &original).unwrap();
    fs::remove_file(&active).unwrap();
    fs::write(home.join("fail-once"), "").unwrap();
    run("install", "new", false);
    assert!(!active.exists());
    assert_eq!(fs::read(&plist).unwrap(), original);
    run("install", "new", true);
    assert!(active.exists());
    run("uninstall", "new", true);
    assert!(!active.exists() && !plist.exists());
    run("install", "", true);
    let value = plist::Value::from_file(&plist).unwrap();
    let env = value.as_dictionary().unwrap()["EnvironmentVariables"].as_dictionary().unwrap();
    assert_eq!(env["POO_HOME"].as_string(), home.to_str());
    run("uninstall", "", true);
    fs::remove_dir_all(home).unwrap();
}
