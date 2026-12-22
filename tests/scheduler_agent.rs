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
    let bin = home.join("versions/poo/0.1.26/bin");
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
    let new = home.join("versions/poo/0.1.29");
    fs::rename(home.join("versions/poo/0.1.26"), &new).unwrap();
    fs::remove_file(home.join("bin")).unwrap();
    std::os::unix::fs::symlink(new.join("bin"), home.join("bin")).unwrap();
}

fn agent(home: &Path) -> String {
    fs::read_to_string(home.join("Library/LaunchAgents/com.morajabi.poo.scheduler.plist")).unwrap()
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
    let calls = fs::read(home.join("calls")).unwrap();
    let check_skipped = |cmd: &mut Command| {
        let out = cmd.output().unwrap();
        assert!(out.status.success());
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(!stderr.contains("scheduler"), "{stderr}");
        assert!(agent(&home) == original, "history rewrote the plist");
        assert_eq!(fs::read(home.join("calls")).unwrap(), calls);
    };
    check_skipped(command(&home, &["history"]).env("POO_READ_ONLY", "1"));
    let lock = fs::File::open(&path).unwrap();
    assert!(poo::util::try_lock(&lock));
    check_skipped(&mut command(&home, &["history"]));
    drop(lock);

    let mut foreign = plist::Value::from_file(&path).unwrap();
    foreign.as_dictionary_mut().unwrap()["EnvironmentVariables"].as_dictionary_mut().unwrap()
        .insert("XDG_CONFIG_HOME".into(), "/other".into());
    foreign.to_file_binary(&path).unwrap();
    poo(&home, &["history"]);
    let preserved = plist::Value::from_file(&path).unwrap() == foreign;
    fs::write(&path, &original).unwrap();
    assert!(preserved, "repair overwrote another config's binary plist");
    assert_eq!(bootstraps(&home), 1);

    let stub = home.join("launchctl");
    let working = fs::read(&stub).unwrap();
    fs::write(&stub, "#!/bin/sh\n[ \"$1\" = bootout ]\n").unwrap();
    let out = command(&home, &["history"]).output().unwrap();
    assert!(out.status.success());
    let warning = String::from_utf8(out.stderr).unwrap();
    assert!(warning.contains("launchctl bootstrap failed"), "{warning:?}");
    assert!(warning.contains("run `poo schedule install`"), "{warning}");
    assert!(agent(&home).contains("0.1.29/bin/poo"));
    check_status(&home, Some("installed, not loaded"));

    fs::write(stub, working).unwrap();
    fs::write(path, &original).unwrap();
    let config = home.join(".config/poo/config.toml");
    let saved = fs::read(&config).unwrap();
    fs::remove_file(&config).unwrap();
    assert!(command(&home, &["history"]).env("PATH", format!("{}:/bin:/usr/bin", home.display())).output().unwrap().status.success());
    assert_eq!(agent(&home), original.replace("0.1.26/bin/poo", "0.1.29/bin/poo"));
    assert_eq!(bootstraps(&home), 2);
    fs::write(config, saved).unwrap();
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
    assert!(poo(&home, &["schedule", "--text"]).contains(reason));
    state["last_tick"] = (poo::util::now() - 3 * 86_400).into();
    fs::write(path, state.to_string()).unwrap();
    check_status(&home, Some(reason));
    let out = command(&home, &["doctor", "--text"]).env("POO_STATE_DIR", home.join("other")).output().unwrap();
    assert!(out.status.success() && String::from_utf8(out.stdout).unwrap().contains(reason));
    for cmd in ["doctor", "schedule"] {
        let json: serde_json::Value = serde_json::from_str(&poo(&home, &[cmd])).unwrap();
        assert_eq!(json["agent_stopped"], reason);
        if cmd == "schedule" {
            assert_eq!(json["agent_loaded"], true);
        }
    }

    use std::io::Write;
    use std::process::Stdio;
    let mut child = command(&home, &["mcp"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let request = serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"schedules","arguments":{"action":"list"}}});
    writeln!(child.stdin.take().unwrap(), "{request}").unwrap();
    let out = child.wait_with_output().unwrap();
    let reply: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(reply["result"]["structuredContent"]["agent_stopped"], reason, "{reply}");
    poo(&home, &["history"]);
    assert_eq!(bootstraps(&home), 1);
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn tick_saves_heartbeat_before_finishing() {
    let home = setup("heartbeat");
    poo(&home, &["schedule", "add", "guard", "--when-free-below", "101%", "--yes"]);
    let dir = home.join(".local/state/poo");
    let state = dir.join("schedules.json");
    fs::remove_file(&state).unwrap();
    struct Tick(std::process::Child);
    impl Drop for Tick {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    // A read-only tick plans a dry run but still takes run.lock and waits for scan.lock.
    let lock = fs::File::create(dir.join("scan.lock")).unwrap();
    assert!(poo::util::try_lock(&lock));
    let mut tick = Tick(command(&home, &["schedule", "tick"])
        .env("POO_READ_ONLY", "1")
        .stdout(std::process::Stdio::null())
        .spawn().unwrap());
    let start = std::time::Instant::now();
    let ready = loop {
        if tick.0.try_wait().unwrap().is_some() || start.elapsed().as_secs() >= 60 {
            break false;
        }
        if fs::read_to_string(dir.join("run.lock")).is_ok_and(|s| s.contains("schedule:guard")) {
            break true;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    let saved = fs::read(&state);
    drop(tick);
    drop(lock);
    fs::remove_dir_all(home).unwrap();
    assert!(ready, "guard did not take the run lock");
    let state: serde_json::Value = serde_json::from_slice(&saved.unwrap()).unwrap();
    assert!(state["last_tick"].as_i64().unwrap() > 0);
    assert!(state["last_run"]["guard"].is_null());
}
