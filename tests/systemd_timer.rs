//! A systemctl stub keeps the tests out of the user's service manager.
#![cfg(target_os = "linux")]

use poo::schedule::LABEL;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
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
  "--user enable /"*)
    test -f "$3"
    mkdir -p "$wants"
    ln -sf "$3" "$wants/" ;;
  "--user restart "*)
    test -f "$wants/$3"
    test ! -f "$HOME/fail-start" ;;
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
    assert!(service.contains("Type=oneshot\nKillMode=process\n"));
    assert!(service.contains("\" schedule tick"));
    assert!(service.contains(&format!("Environment=\"HOME={}\"", home.display())));
    let timer = fs::read_to_string(units.join(format!("{LABEL}.timer"))).unwrap();
    assert!(timer.contains("OnActiveSec=1s"));
    assert!(timer.contains("OnCalendar=*:0/15"));
    let calls = fs::read_to_string(home.join("calls")).unwrap();
    let dir = units.display();
    assert!(calls.contains(&format!("--user link {dir}/{LABEL}.service\n--user enable {dir}/{LABEL}.timer\n--user restart {LABEL}.timer")), "{calls}");
    assert!(poo(&home, &["schedule"], false).contains("scheduler installed, not loaded"));
    fs::write(home.join("active"), "").unwrap();
    assert!(poo(&home, &["schedule"], false).contains("scheduler running"));
    assert!(poo(&home, &["doctor"], false).contains("scheduler running; 1 schedule on"));
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn disabling_the_last_schedule_removes_only_the_units() {
    let home = home("disable-POO_HOME=value");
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
fn a_missing_timer_does_not_prevent_service_removal() {
    let home = home("missing-timer");
    let units = home.join(".config/systemd/user");
    poo(&home, &["schedule", "add", "nightly", "--yes"], false);
    let service = units.join(format!("{LABEL}.service"));
    assert!(service.exists());
    fs::remove_file(units.join(format!("{LABEL}.timer"))).unwrap();
    poo(&home, &["schedule", "disable", "nightly"], false);
    assert!(!service.exists());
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
    assert_eq!(calls.matches("--user restart ").count(), 1, "{calls}");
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
    assert!(poo(&home, &["schedule"], true).contains("scheduler running"));
    assert!(poo(&home, &["doctor"], true).contains("scheduler running; 1 schedule on"));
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
    let check_stop = |args: &[&str], warning: bool| {
        let out = command(&home, args, false).output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{err}");
        assert_eq!(err.contains("systemd did not confirm"), warning, "{err}");
        assert_eq!(err.contains(&format!("systemctl --user stop {LABEL}.timer")), warning, "{err}");
    };
    check_stop(&["schedule", "disable", "nightly"], true);
    assert!(!link.is_symlink());
    assert!(!units.join(format!("{LABEL}.service")).exists());
    assert!(!units.join(format!("{LABEL}.timer")).exists());
    fs::remove_file(home.join("offline")).unwrap();
    poo(&home, &["schedule", "enable", "nightly", "--yes"], false);
    fs::write(home.join("offline"), "").unwrap();
    check_stop(&["schedule", "uninstall"], true);
    check_stop(&["schedule", "uninstall"], false);
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_failed_service_write_leaves_the_timer_for_uninstall() {
    let home = home("retry");
    let units = home.join(".config/systemd/user");
    let service = units.join(format!("{LABEL}.service"));
    let timer = units.join(format!("{LABEL}.timer"));
    fs::create_dir_all(&service).unwrap();
    let out = command(&home, &["schedule", "add", "nightly", "--yes"], false).output().unwrap();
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
fn a_failed_restart_does_not_report_an_active_timer() {
    let home = home("restart");
    fs::write(home.join("fail-start"), "").unwrap();
    let out = command(&home, &["schedule", "add", "nightly", "--yes"], false).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("systemctl --user restart"));
    assert!(!String::from_utf8_lossy(&out.stdout).contains("scheduler agent active"));
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn install_refuses_symlinks_before_writing_either_unit() {
    for kind in ["timer", "service"] {
        let home = home(kind);
        let units = home.join(".config/systemd/user");
        fs::create_dir_all(&units).unwrap();
        let outside = home.join("outside");
        fs::write(&outside, "keep").unwrap();
        let unit = units.join(format!("{LABEL}.{kind}"));
        symlink(&outside, &unit).unwrap();
        let out = command(&home, &["schedule", "add", "nightly", "--yes"], false).output().unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains(&format!("{LABEL}.{kind}")));
        assert!(unit.is_symlink());
        assert_eq!(fs::read_to_string(outside).unwrap(), "keep");
        assert_eq!(fs::read_dir(units).unwrap().count(), 1);
        fs::remove_dir_all(home).unwrap();
    }
}

#[test]
fn relative_config_is_saved_from_the_install_directory() {
    let home = home("relative");
    let project = home.join("project");
    fs::create_dir(&project).unwrap();
    let out = command(&home, &["schedule", "install"], false)
        .current_dir(&project).env("POO_HOME", "./build-state").output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let service = fs::read_to_string(home.join(format!(".config/systemd/user/{LABEL}.service"))).unwrap();
    assert!(service.contains(&format!("Environment=\"POO_HOME={}/build-state\"", project.display())), "{service}");
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn temporary_config_can_remove_its_explicit_install() {
    let home = home("temporary");
    let units = home.join(".config/systemd/user");
    let timer = units.join(format!("{LABEL}.timer"));
    let service = units.join(format!("{LABEL}.service"));
    poo(&home, &["schedule", "add", "nightly", "--yes"], true);
    assert!(!timer.exists());
    poo(&home, &["schedule", "install"], true);
    assert!(timer.exists() && service.exists());
    poo(&home, &["schedule", "disable", "nightly"], true);
    assert!(!timer.exists() && !service.exists());
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn combined_environment_assignments_protect_another_config() {
    let home = home("combined");
    poo(&home, &["schedule", "add", "nightly", "--yes"], false);
    let service = home.join(format!(".config/systemd/user/{LABEL}.service"));
    let edited = fs::read_to_string(&service).unwrap() + "Environment=PATH=/bin \"POO_CONFIG_DIR=/var/other\"\n";
    fs::write(&service, &edited).unwrap();
    let note = poo(&home, &["schedule", "disable", "nightly"], false);
    assert!(note.contains("another poo config"), "{note}");
    assert_eq!(fs::read_to_string(service).unwrap(), edited);
    fs::remove_dir_all(home).unwrap();
}
