//! A systemctl stub keeps the tests out of the user's service manager.
#![cfg(target_os = "linux")]

use poo::schedule::{next_run, presets, ScheduleState, LABEL, TICK_SECS};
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
set -e
test ! -f "$HOME/offline"
test "$XDG_RUNTIME_DIR" = "/run/user/$(id -u)"
units="$HOME/.config/systemd/user"
wants="$units/timers.target.wants"
case "$*" in
  "--user show --property=Version"|"--user daemon-reload") exit 0 ;;
  "--user is-active "*) test -f "$HOME/active" ;;
  "--user link /"*) test -f "$3" ;;
  "--user enable --now /"*)
    test -f "$4"
    mkdir -p "$wants"
    ln -sf "$4" "$wants/" ;;
  "--user disable --now "*)
    test -f "$units/$4"
    test -f "$units/$5"
    rm -f "$wants/$4" ;;
  *) exit 1 ;;
esac
"#).unwrap();
    fs::set_permissions(stub, fs::Permissions::from_mode(0o755)).unwrap();
    home
}

fn command(home: &Path, args: &[&str], other: bool) -> Command {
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
    cmd
}

fn poo(home: &Path, args: &[&str], other: bool) -> String {
    let out = command(home, args, other).output().unwrap();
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
    let dir = units.display();
    assert!(calls.contains(&format!("--user link {dir}/{LABEL}.service\n--user enable --now {dir}/{LABEL}.timer")), "{calls}");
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
    assert!(!fs::read_to_string(home.join("calls")).unwrap().contains("--user disable "));
    poo(&home, &["schedule", "disable", "nightly"], false);
    let calls = fs::read_to_string(home.join("calls")).unwrap();
    assert!(calls.contains(&format!("--user disable --now {LABEL}.timer {LABEL}.service\n--user daemon-reload")), "{calls}");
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
fn explicit_install_takes_over_once() {
    let home = home("explicit");
    poo(&home, &["schedule", "add", "nightly", "--yes"], false);
    poo(&home, &["schedule", "add", "quick", "--yes"], true);
    poo(&home, &["schedule", "install"], true);
    fs::write(home.join("calls"), "").unwrap();
    let note = poo(&home, &["schedule", "install"], false);
    assert!(note.contains("scheduler agent active"), "{note}");
    let calls = fs::read_to_string(home.join("calls")).unwrap();
    assert_eq!(calls.matches("--user enable --now ").count(), 1, "{calls}");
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
    fs::write(home.join("active"), "").unwrap();
    assert!(poo(&home, &["schedule"], true).contains("scheduler installed, not loaded"));
    assert!(poo(&home, &["doctor"], true).contains("scheduler is not loaded"));
    poo(&home, &["schedule", "disable", "quick"], true);
    assert_eq!(fs::read(service).unwrap(), original);
    assert!(home.join(format!(".config/systemd/user/{LABEL}.timer")).exists());
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn an_unquoted_config_in_an_edited_service_prevents_removal() {
    let home = home("edited");
    poo(&home, &["schedule", "add", "nightly", "--yes"], false);
    let service = home.join(format!(".config/systemd/user/{LABEL}.service"));
    let edited = fs::read_to_string(&service).unwrap() + "  Environment=POO_CONFIG_DIR=/var/other\n";
    fs::write(&service, &edited).unwrap();
    let note = poo(&home, &["schedule", "disable", "nightly"], false);
    assert!(note.contains("another poo config"), "{note}");
    assert_eq!(fs::read_to_string(service).unwrap(), edited);
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn losing_the_manager_does_not_leave_enabled_units_on_disk() {
    let home = home("lost-manager");
    poo(&home, &["schedule", "add", "nightly", "--yes"], false);
    let units = home.join(".config/systemd/user");
    let link = units.join(format!("timers.target.wants/{LABEL}.timer"));
    assert!(link.is_symlink());
    fs::write(home.join("offline"), "").unwrap();
    poo(&home, &["schedule", "disable", "nightly"], false);
    assert!(!link.is_symlink());
    assert!(!units.join(format!("{LABEL}.service")).exists());
    assert!(!units.join(format!("{LABEL}.timer")).exists());
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_failed_service_removal_keeps_the_timer_for_retry() {
    let home = home("retry");
    let units = home.join(".config/systemd/user");
    let service = units.join(format!("{LABEL}.service"));
    let timer = units.join(format!("{LABEL}.timer"));
    fs::create_dir_all(&service).unwrap();
    fs::write(&timer, "").unwrap();
    fs::write(home.join("offline"), "").unwrap();
    let out = command(&home, &["schedule", "uninstall"], false).output().unwrap();
    assert!(!out.status.success());
    assert!(timer.exists());
    fs::remove_dir(service).unwrap();
    poo(&home, &["schedule", "uninstall"], false);
    assert!(!timer.exists());
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn uninstall_succeeds_even_without_units_or_a_manager() {
    let home = home("uninstall");
    poo(&home, &["schedule", "uninstall"], false);
    fs::write(home.join("offline"), "").unwrap();
    poo(&home, &["schedule", "uninstall"], false);
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn cron_ticks_keep_their_offset_from_the_quarter_hour() {
    let (_, _, quick) = presets().into_iter().find(|(id, _, _)| *id == "quick").unwrap();
    let last_tick = poo::util::now() / 60 * 60 - 1;
    let state = ScheduleState { last_tick, ..Default::default() };
    assert_eq!(next_run(&quick, &state), last_tick + TICK_SECS);
}
