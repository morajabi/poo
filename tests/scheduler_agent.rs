#![cfg(target_os = "macos")]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

fn command(home: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(home.join("bin/poo"));
    cmd
        .args(args)
        .env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", home.display()))
        .env("HOME", home)
        .env("POO_NO_UPDATE_CHECK", "1")
        .env("POO_NO_TELEMETRY", "1");
    cmd
}

fn poo(home: &Path, args: &[&str]) -> String {
    let out = command(home, args).output().unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(out.status.success(), "{args:?}: {stdout}{}", String::from_utf8_lossy(&out.stderr));
    stdout
}

fn setup(name: &str) -> PathBuf {
    let home = std::env::temp_dir().join(format!("poo-scheduler-{name}-{}", std::process::id()));
    fs::create_dir(&home).unwrap();
    let home = home.canonicalize().unwrap();
    let bin = home.join("Cellar/poo/0.1.26/bin");
    fs::create_dir_all(&bin).unwrap();
    fs::copy(env!("CARGO_BIN_EXE_poo"), bin.join("poo")).unwrap();
    std::os::unix::fs::symlink(bin, home.join("bin")).unwrap();
    let stub = home.join("launchctl");
    fs::write(&stub, "#!/bin/sh\necho \"$1\" >> \"$HOME/calls\"\n").unwrap();
    fs::set_permissions(stub, fs::Permissions::from_mode(0o755)).unwrap();
    poo(&home, &["schedule", "add", "nightly", "--when-free-below", "1K", "--yes"]);
    poo(&home, &["schedule", "tick"]);
    home
}

fn bootstraps(home: &Path) -> usize {
    fs::read_to_string(home.join("calls")).unwrap().lines().filter(|s| *s == "bootstrap").count()
}

fn check_status(home: &Path, reason: Option<&str>) {
    for cmd in ["doctor", "schedule"] {
        let text = poo(home, &[cmd, "--text"]);
        if let Some(reason) = reason {
            assert!(text.contains(&format!("scheduler stopped: {reason}")), "{text}");
            assert!(text.contains("run `poo schedule install`"), "{text}");
        } else {
            assert!(text.contains("scheduler running"), "{text}");
        }
    }
}

fn upgrade(home: &Path) {
    let new = home.join("Cellar/poo/0.1.29");
    fs::rename(home.join("Cellar/poo/0.1.26"), &new).unwrap();
    fs::remove_file(home.join("bin")).unwrap();
    std::os::unix::fs::symlink(new.join("bin"), home.join("bin")).unwrap();
}

fn agent(home: &Path) -> String {
    fs::read_to_string(home.join("Library/LaunchAgents/com.morajabi.poo.scheduler.plist")).unwrap()
}

#[test]
fn failed_bootstrap_keeps_new_program() {
    let home = setup("failure");
    upgrade(&home);
    fs::write(home.join("launchctl"), "#!/bin/sh\n[ \"$1\" = bootout ]\n").unwrap();
    let out = command(&home, &["history"]).output().unwrap();
    assert!(out.status.success());
    let warning = String::from_utf8(out.stderr).unwrap();
    assert!(warning.contains("launchctl bootstrap failed"), "{warning:?}");
    assert!(warning.contains("run `poo schedule install`"), "{warning}");
    assert!(agent(&home).contains("0.1.29/bin/poo"));
    check_status(&home, Some("installed, not loaded"));
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn missing_config_keeps_agent() {
    let home = setup("missing");
    upgrade(&home);
    let path = home.join("Library/LaunchAgents/com.morajabi.poo.scheduler.plist");
    let target = home.join("scheduler.plist");
    fs::rename(&path, &target).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    std::os::unix::fs::symlink(&target, &path).unwrap();
    fs::remove_file(home.join(".config/poo/config.toml")).unwrap();
    poo(&home, &["history"]);
    assert!(agent(&home).contains("0.1.29/bin/poo"));
    let link = path.is_symlink();
    let mode = path.metadata().unwrap().permissions().mode() & 0o777;
    fs::remove_dir_all(home).unwrap();
    assert_eq!((link, mode), (true, 0o600));
}

#[test]
fn removed_program_is_reported_then_repaired_once() {
    let home = setup("upgrade");
    let original = agent(&home);
    upgrade(&home);
    check_status(&home, Some("its program is gone"));
    assert!(command(&home, &["history"]).env("XDG_CONFIG_HOME", home.join("other")).output().unwrap().status.success());
    assert_eq!(agent(&home), original);
    let path = home.join("Library/LaunchAgents/com.morajabi.poo.scheduler.plist");
    let mut foreign = plist::Value::from_file(&path).unwrap();
    foreign.as_dictionary_mut().unwrap()["EnvironmentVariables"].as_dictionary_mut().unwrap()
        .insert("XDG_CONFIG_HOME".into(), "/other".into());
    foreign.to_file_binary(&path).unwrap();
    poo(&home, &["history"]);
    let preserved = plist::Value::from_file(&path).unwrap() == foreign;
    fs::write(path, &original).unwrap();
    assert!(preserved, "repair overwrote another config's binary plist");
    assert_eq!(bootstraps(&home), 1);
    assert!(command(&home, &["history"]).env("PATH", format!("{}:/bin:/usr/bin", home.display())).output().unwrap().status.success());
    assert_eq!(agent(&home), original.replace("0.1.26/bin/poo", "0.1.29/bin/poo"));
    assert_eq!(bootstraps(&home), 2);
    check_status(&home, None);
    poo(&home, &["history"]);
    assert_eq!(bootstraps(&home), 2);
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn stale_tick_is_reported_without_reinstalling() {
    let home = setup("stale");
    let path = home.join(".local/state/poo/schedules.json");
    let mut state: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    fs::create_dir(home.join("other")).unwrap();
    fs::copy(&path, home.join("other/schedules.json")).unwrap();
    let reason = "no check in the last day";
    state["last_tick"] = (poo::util::now() + 86_400).into();
    fs::write(&path, state.to_string()).unwrap();
    check_status(&home, Some(reason));
    state["last_tick"] = (poo::util::now() - 3 * 86_400).into();
    fs::write(path, state.to_string()).unwrap();
    check_status(&home, Some(reason));
    for cmd in ["doctor", "schedule"] {
        let out = command(&home, &[cmd, "--text"]).env("POO_STATE_DIR", home.join("other")).output().unwrap();
        assert!(String::from_utf8(out.stdout).unwrap().contains(reason));
        let json: serde_json::Value = serde_json::from_str(&poo(&home, &[cmd])).unwrap();
        assert_eq!(json["agent_stopped"], reason);
    }
    let prints = || fs::read_to_string(home.join("calls")).unwrap().lines().filter(|s| *s == "print").count();
    let before = prints();
    let json: serde_json::Value = serde_json::from_str(&poo(&home, &["schedule"])).unwrap();
    assert_eq!(json["agent_loaded"], true);

    let after_schedule = prints();
    use std::io::Write;
    use std::process::Stdio;
    let mut child = command(&home, &["mcp"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let request = serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"schedules","arguments":{"action":"list"}}});
    writeln!(child.stdin.take().unwrap(), "{request}").unwrap();
    let out = child.wait_with_output().unwrap();
    let reply: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(reply["result"]["structuredContent"]["agent_stopped"], reason, "{reply}");
    let queries = (after_schedule - before, prints() - after_schedule);
    poo(&home, &["history"]);
    assert_eq!(bootstraps(&home), 1);
    poo(&home, &["schedule", "tick"]);
    check_status(&home, None);
    fs::remove_dir_all(home).unwrap();
    assert_eq!(queries, (1, 1));
}

#[test]
fn tick_saves_heartbeat_before_finishing() {
    let home = setup("heartbeat");
    poo(&home, &["schedule", "add", "guard", "--when-free-below", "1K", "--yes"]);
    let dir = home.join(".local/state/poo");
    let state = dir.join("schedules.json");
    fs::remove_file(&state).unwrap();
    let log = dir.join("scheduler.log");
    // With no reader, the due guard blocks opening the log before the final save.
    assert!(Command::new("mkfifo").arg(&log).status().unwrap().success());
    let mut child = command(&home, &["schedule", "tick"]).stdout(std::process::Stdio::null()).spawn().unwrap();
    let start = std::time::Instant::now();
    while !state.exists() && start.elapsed().as_secs() < 5 {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let saved = fs::read(&state);
    let running = child.try_wait().unwrap().is_none();
    let reader = fs::OpenOptions::new().read(true).write(true).open(log).unwrap();
    let status = child.wait().unwrap();
    drop(reader);
    fs::remove_dir_all(home).unwrap();
    assert!(running && status.success());
    let state: serde_json::Value = serde_json::from_slice(&saved.unwrap()).unwrap();
    assert!(state["last_tick"].as_i64().unwrap() > 0);
    assert!(state["last_run"]["guard"].is_null());
}
