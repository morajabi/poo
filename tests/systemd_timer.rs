//! A systemctl stub keeps the tests out of the user's service manager.
#![cfg(target_os = "linux")]

use poo::schedule::LABEL;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

fn home(name: &str) -> PathBuf {
    let home = std::env::temp_dir().join(format!("poo timer {}-{}", name, std::process::id()));
    let _ = fs::remove_dir_all(&home);
    fs::create_dir_all(&home).unwrap();
    let stub = home.join("systemctl");
    fs::write(&stub, r#"#!/bin/sh
echo "$*" >> "$HOME/calls"
case "$*" in
  "--user show --property=Version") test ! -f "$HOME/offline" ;;
  "--user is-active "*) test -f "$HOME/active" ;;
  "--user daemon-reload"|"--user enable --now "*|"--user disable --now "*) exit 0 ;;
  *) exit 1 ;;
esac
"#).unwrap();
    fs::set_permissions(stub, fs::Permissions::from_mode(0o755)).unwrap();
    home
}

fn poo(home: &Path, args: &[&str], other: bool) -> String {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_poo"));
    cmd.args(args).arg("--text").env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", home.display()))
        .env("HOME", home)
        .env("COLUMNS", "200")
        .env("POO_NO_UPDATE_CHECK", "1")
        .env("POO_NO_TELEMETRY", "1");
    if other {
        cmd.env("XDG_CONFIG_HOME", home.join("other"));
    }
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn installs_units_and_reports_timer_activity() {
    let home = home("install");
    let units = home.join(".config/systemd/user");
    let note = poo(&home, &["schedule", "add", "nightly", "--yes"], false);
    assert!(note.contains("loginctl enable-linger"), "{note}");
    let service = fs::read_to_string(units.join(format!("{LABEL}.service"))).unwrap();
    assert!(service.contains("Type=oneshot"));
    assert!(service.contains("\" schedule tick"));
    assert!(service.contains(&format!("Environment=\"HOME={}\"", home.display())));
    let timer = fs::read_to_string(units.join(format!("{LABEL}.timer"))).unwrap();
    assert!(timer.contains("OnActiveSec=1s"));
    assert!(timer.contains("OnCalendar=*:0/15"));
    let calls = fs::read_to_string(home.join("calls")).unwrap();
    assert!(calls.contains(&format!("--user daemon-reload\n--user enable --now {LABEL}.timer")), "{calls}");
    assert!(poo(&home, &["schedule"], false).contains("scheduler installed, not loaded"));
    fs::write(home.join("active"), "").unwrap();
    assert!(poo(&home, &["schedule"], false).contains("scheduler running"));
    assert!(poo(&home, &["doctor"], false).contains("scheduler running for 1 schedule"));
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn disabling_the_last_schedule_removes_only_the_units() {
    let home = home("disable");
    let units = home.join(".config/systemd/user");
    let timer = units.join(format!("{LABEL}.timer"));
    let service = units.join(format!("{LABEL}.service"));
    let dropin = units.join(format!("{LABEL}.timer.d/local.conf"));
    fs::create_dir_all(dropin.parent().unwrap()).unwrap();
    fs::write(&dropin, "[Timer]\nAccuracySec=5s\n").unwrap();
    poo(&home, &["schedule", "add", "nightly", "--yes"], false);
    poo(&home, &["schedule", "add", "quick", "--yes"], false);
    poo(&home, &["schedule", "disable", "quick"], false);
    assert!(timer.exists() && service.exists());
    assert!(!fs::read_to_string(home.join("calls")).unwrap().contains("disable"));
    poo(&home, &["schedule", "disable", "nightly"], false);
    let calls = fs::read_to_string(home.join("calls")).unwrap();
    assert!(calls.contains(&format!("--user disable --now {LABEL}.timer\n--user daemon-reload")), "{calls}");
    assert!(!timer.exists() && !service.exists() && dropin.exists());
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn without_a_manager_saves_the_schedule_and_explains_manual_ticks() {
    let home = home("offline");
    fs::write(home.join("offline"), "").unwrap();
    assert!(poo(&home, &["schedule", "add", "nightly", "--yes"], false).contains("poo schedule tick"));
    assert!(poo(&home, &["doctor"], false).contains("poo schedule tick"));
    assert!(!home.join(".config/systemd/user").exists());
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn another_config_leaves_the_installed_units_alone() {
    let home = home("config");
    poo(&home, &["schedule", "add", "nightly", "--yes"], false);
    let service = home.join(format!(".config/systemd/user/{LABEL}.service"));
    let original = fs::read(&service).unwrap();
    let note = poo(&home, &["schedule", "add", "quick", "--yes"], true);
    assert!(note.contains("another poo config"), "{note}");
    poo(&home, &["schedule", "disable", "quick"], true);
    assert_eq!(fs::read(service).unwrap(), original);
    assert!(home.join(format!(".config/systemd/user/{LABEL}.timer")).exists());
    fs::remove_dir_all(home).unwrap();
}
