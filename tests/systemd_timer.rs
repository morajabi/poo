//! Linux scheduling against a per-test systemctl stub. No host manager is changed.
#![cfg(target_os = "linux")]
use poo::schedule::LABEL;
use std::{fs, os::unix::fs::{symlink, PermissionsExt}, path::PathBuf, process::Command};

struct Home(PathBuf);

impl Home {
    fn new(name: &str) -> Self {
        let home = std::env::temp_dir().join(format!("poo timer {name}-{}", std::process::id()));
        fs::create_dir(&home).unwrap();
        let home = home.canonicalize().unwrap();
        let stub = home.join("systemctl");
        fs::write(&stub, r#"#!/bin/sh
set -eu
echo "$*" >> "$HOME/calls"
test "$1" = --user
test "$XDG_RUNTIME_DIR" = "/run/user/$(id -u)"
test ! -f "$HOME/offline"
units="$HOME/.config/systemd/user"
wants="$units/timers.target.wants"
case "$2" in
  show)
    test ! -f "$HOME/broken-${3#*=}"
    if [ "$3" = --property=FragmentPath ]; then
      test ! -f "$HOME/broken-query"
      if [ -f "$HOME/shadow/$5" ]; then echo "$HOME/shadow/$5"
      elif [ -f "$units/$5" ] || { [ -f "$HOME/active" ] && [ "${5##*.}" = timer ]; }; then echo "$units/$5"; fi
    elif [ "$3" = --property=ActiveState ]; then
      if [ "${5##*.}" = service ]; then
        if [ -f "$HOME/failed" ]; then echo failed; else echo inactive; fi
      elif [ -f "$HOME/active" ]; then echo active; else echo inactive; fi
    elif [ "$3" = --property=UnitFileState ]; then
      if [ -L "$wants/$5" ]; then echo enabled; else echo disabled; fi
    fi ;;
  daemon-reload) ;;
  link) test -f "$3" ;;
  enable) mkdir -p "$wants"; ln -sf "$3" "$wants/" ;;
  is-enabled) test -L "$wants/$3" && echo enabled ;;
  stop) rm -f "$HOME/active" ;;
  restart) test -f "$wants/$3"; rm -f "$HOME/active"; test ! -f "$HOME/fail-start"; touch "$HOME/active" ;;
  start) test -f "$units/$3"; touch "$HOME/active" ;;
  is-active) test -f "$HOME/active" ;;
  disable)
    if [ "$3" = --now ]; then test "$#" = 4; rm -f "$wants/$4" "$HOME/active"; else rm -f "$wants/$3"; fi ;;
  *) exit 1 ;;
esac
"#).unwrap();
        fs::set_permissions(stub, fs::Permissions::from_mode(0o755)).unwrap();
        Self(home)
    }

    fn unit(&self, suffix: &str) -> PathBuf {
        self.0.join(format!(".config/systemd/user/{LABEL}.{suffix}"))
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_poo"));
        cmd.args(args).arg("--text").current_dir(&self.0).env_clear()
            .env("PATH", format!("{}:/usr/bin:/bin", self.0.display()))
            .env("HOME", &self.0).env("COLUMNS", "200").env("POO_NO_TELEMETRY", "1")
            .env("POO_NO_UPDATE_CHECK", "1");
        cmd
    }

    fn run(&self, args: &[&str]) -> String {
        let out = self.command(args).output().unwrap();
        assert!(out.status.success(), "{args:?} {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    }

    fn calls(&self) -> String {
        fs::read_to_string(self.0.join("calls")).unwrap()
    }
}

impl Drop for Home {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
}

#[test]
fn timer_health_and_last_disable() {
    let h = Home::new("life");
    assert!(h.run(&["schedule", "add", "nightly", "--yes"]).contains("enable-linger"));
    let service = fs::read_to_string(h.unit("service")).unwrap();
    assert!(service.contains("Type=oneshot") && service.contains(" schedule tick"));
    let timer = fs::read_to_string(h.unit("timer")).unwrap();
    assert!(timer.contains("OnCalendar=*:0/15") && timer.contains("WantedBy=timers.target"));
    assert!(h.run(&["schedule"]).contains("no check recorded yet"));
    let state = h.0.join(".local/state/poo");
    fs::create_dir_all(&state).unwrap();
    fs::write(state.join("schedules.json"), serde_json::json!({"last_tick":poo::util::now()}).to_string()).unwrap();
    assert!(h.run(&["doctor"]).contains("scheduler running"));
    fs::write(h.0.join("failed"), "").unwrap();
    assert!(h.run(&["schedule"]).contains("last scheduled check failed"));
    fs::remove_file(h.0.join("failed")).unwrap();
    fs::write(h.0.join("broken-ActiveState"), "").unwrap();
    assert!(h.run(&["schedule"]).contains("cannot verify the user service state"));
    fs::remove_file(h.0.join("broken-ActiveState")).unwrap();
    h.run(&["schedule", "add", "weekly", "--yes"]);
    h.run(&["schedule", "disable", "nightly"]);
    assert!(!h.calls().contains("--user disable"));
    let dropin = h.unit("timer.d/local.conf");
    fs::create_dir_all(dropin.parent().unwrap()).unwrap();
    fs::write(&dropin, "[Timer]\nAccuracySec=5s\n").unwrap();
    h.run(&["schedule", "rm", "weekly"]);
    assert!(h.calls().contains(&format!("--user disable --now {LABEL}.timer\n")));
    assert!(!h.calls().contains(&format!("--now {LABEL}.service")));
    assert!(!h.unit("timer").exists() && !h.unit("service").exists() && dropin.exists());
}

#[test]
fn manager_unavailable_and_failed_start() {
    let h = Home::new("offline");
    let offline = h.0.join("offline");
    fs::write(&offline, "").unwrap();
    assert!(h.run(&["schedule", "add", "nightly", "--yes"]).contains("poo schedule tick"));
    assert!(h.run(&["doctor"]).contains("poo schedule tick"));
    assert!(!h.unit("timer").exists());
    fs::remove_file(&offline).unwrap();
    fs::write(h.0.join("fail-start"), "").unwrap();
    let out = h.command(&["schedule", "install"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("systemctl --user restart"));
    assert!(!h.unit("timer").exists() && !h.unit("service").exists());
    let link = h.unit("timer").with_file_name("timers.target.wants").join(format!("{LABEL}.timer"));
    assert!(!link.is_symlink());
    fs::remove_file(h.0.join("fail-start")).unwrap();
    h.run(&["schedule", "install"]);
    assert!(link.is_symlink());
    fs::write(offline, "").unwrap();
    assert!(h.run(&["schedule", "disable", "nightly"]).contains("systemctl --user stop"));
    assert!(!link.is_symlink() && !h.unit("timer").exists() && !h.unit("service").exists());
}

#[test]
fn partial_or_foreign_units() {
    for kind in ["timer", "service"] {
        let h = Home::new(kind);
        let unit = h.unit(kind);
        let other = h.0.join("other");
        fs::create_dir_all(unit.parent().unwrap()).unwrap();
        fs::write(&other, "keep").unwrap();
        symlink(&other, &unit).unwrap();
        assert!(!h.command(&["schedule", "install"]).output().unwrap().status.success());
        assert_eq!(fs::read_to_string(&other).unwrap(), "keep");
        assert_eq!(fs::read_dir(unit.parent().unwrap()).unwrap().count(), 1);
        fs::remove_file(&unit).unwrap();
        fs::write(&unit, "# hand written").unwrap();
        assert!(!h.command(&["schedule", "uninstall"]).output().unwrap().status.success());
        fs::remove_file(&unit).unwrap();
        h.run(&["schedule", "install"]);
        fs::remove_file(unit).unwrap();
        if kind == "timer" {
            let broken = h.0.join("broken-ActiveState");
            fs::write(&broken, "").unwrap();
            assert!(!h.command(&["schedule", "uninstall"]).output().unwrap().status.success());
            assert!(h.0.join("active").exists() && h.unit("service").exists());
            fs::remove_file(broken).unwrap();
        }
        h.run(&["schedule", "uninstall"]);
        assert!(!h.unit("timer").exists() && !h.unit("service").exists());
        assert!(!h.0.join("active").exists());
    }
}

#[test]
fn failed_query_or_shadowed_service_keeps_the_active_timer() {
    let h = Home::new("shadowed");
    h.run(&["schedule", "install"]);
    let original = fs::read(h.unit("timer")).unwrap();
    fs::create_dir(h.0.join("shadow")).unwrap();
    for path in [h.0.join("broken-query"), h.0.join(format!("shadow/{LABEL}.service"))] {
        fs::write(&path, "custom").unwrap();
        for action in ["install", "uninstall"] {
            assert!(!h.command(&["schedule", action]).output().unwrap().status.success());
            assert_eq!(fs::read(h.unit("timer")).unwrap(), original);
            assert!(h.0.join("active").exists());
        }
        fs::remove_file(path).unwrap();
    }
    assert!(!h.calls().contains("--user disable"));
}

#[test]
fn failed_repair_preserves_the_active_timer_and_its_enablement() {
    let h = Home::new("repair");
    h.run(&["schedule", "install"]);
    let timer = h.unit("timer");
    let link = timer.with_file_name("timers.target.wants").join(format!("{LABEL}.timer"));
    let original = fs::read(h.unit("service")).unwrap();
    fs::write(h.0.join("fail-start"), "").unwrap();
    let repair = || {
        let out = h.command(&["schedule", "install"]).env("POO_HOME", "another").output().unwrap();
        assert!(!out.status.success());
        assert_eq!(fs::read(h.unit("service")).unwrap(), original);
        assert!(h.0.join("active").exists() && link.is_symlink());
    };
    for property in ["ActiveState", "UnitFileState"] {
        let broken = h.0.join(format!("broken-{property}"));
        fs::write(&broken, "").unwrap();
        repair();
        assert_eq!(h.calls().matches("--user restart").count(), 1);
        fs::remove_file(broken).unwrap();
    }
    // This restart reaches the manager but fails after stopping the old job.
    repair();
    assert_eq!(h.calls().matches("--user restart").count(), 2);
    assert!(h.calls().contains("--user start "));
    assert!(!h.calls().contains("--user disable"));
}

#[test]
fn a_loaded_timer_without_either_unit_file_requires_manual_verification() {
    let h = Home::new("orphan");
    h.run(&["schedule", "install"]);
    fs::remove_file(h.unit("timer")).unwrap();
    fs::remove_file(h.unit("service")).unwrap();
    for action in ["install", "uninstall"] {
        let out = h.command(&["schedule", action]).output().unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("systemctl --user stop"), "{out:?}");
        assert!(!h.unit("timer").exists() && !h.unit("service").exists());
        assert!(h.0.join("active").exists());
    }
    assert_eq!(h.calls().matches("--user restart").count(), 1);
    assert!(!h.calls().contains("--user disable"));
}

#[test]
fn relative_paths_and_config_ownership() {
    let h = Home::new("relative");
    let config = "project spaces %u \"special\" $HOME";
    let out = h.command(&["schedule", "install"]).env("POO_HOME", config).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let service = fs::read_to_string(h.unit("service")).unwrap();
    assert!(service.contains(&format!("POO_HOME={}/project spaces %%u \\\"special\\\" $HOME", h.0.display())), "{service}");
    assert!(service.contains("UnsetEnvironment=POO_CONFIG_DIR POO_STATE_DIR XDG_CONFIG_HOME XDG_STATE_HOME"));
    assert!(h.run(&["schedule", "add", "nightly", "--yes"]).contains("another config"));
    assert!(h.run(&["schedule", "disable", "nightly"]).contains("another config"));
    assert_eq!(fs::read_to_string(h.unit("service")).unwrap(), service);
    assert_eq!(h.calls().matches("--user restart").count(), 1);
    h.run(&["schedule", "install"]);
    assert_eq!(h.calls().matches("--user restart").count(), 2);
    assert_ne!(fs::read_to_string(h.unit("service")).unwrap(), service);
}
