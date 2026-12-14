//! systemd user units and the manager operations used to maintain them.
use anyhow::{bail, Result};
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub struct NoManager;
impl std::fmt::Display for NoManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(MANUAL) }
}
impl std::error::Error for NoManager {}
const SERVICE: &str = "poo-scheduler.service";
const TIMER: &str = "poo-scheduler.timer";
pub const MANUAL: &str = "no systemd user service manager here, so schedules will not run by themselves; run `poo schedule tick` every 15 minutes with your own scheduler, using the same POO_* variables as this shell (see docs/mods.md)";

fn quote(s: &str, exec: bool) -> String {
    let s = s
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t")
        .replace('%', "%%");
    if exec {
        s.replace('$', "$$")
    } else {
        s
    }
}

pub fn systemd_units(
    bin: &str,
    log: &str,
    path: &str,
    home: &str,
    vars: &[(&str, String)],
) -> Result<(String, String)> {
    if log.contains(['\r', '\n']) { bail!("scheduler log path contains a newline, which systemd does not support"); }
    let env = format!("Environment=\"PATH={}\"\nEnvironment=\"HOME={}\"\n{}", quote(path, false), quote(home, false), config_environment(vars));
    let log = log.replace('%', "%%");
    let service = format!("[Unit]\nDescription=poo scheduler\n\n[Service]\nType=oneshot\nExecStart=\"{}\" schedule tick\n{}Nice=10\nIOSchedulingClass=idle\nStandardOutput=append:{}\nStandardError=append:{}\n", quote(bin, true), env, log, log);
    let timer = format!("[Unit]\nDescription=poo scheduler timer\n\n[Timer]\nOnActiveSec=1s\nOnUnitActiveSec={}\n\n[Install]\nWantedBy=timers.target\n", super::TICK_SECS);
    Ok((mark(&service), mark(&timer)))
}

// The version and checksum reject edited or unfamiliar unit formats.
fn mark(body: &str) -> String {
    format!("# poo-systemd-v1: {}\n{}", crate::util::sha256_hex(body.as_bytes()), body)
}
fn marked(text: &str) -> bool {
    text.split_once('\n').is_some_and(|(header, body)| header == format!("# poo-systemd-v1: {}", crate::util::sha256_hex(body.as_bytes())))
}

fn config_environment(vars: &[(&str, String)]) -> String {
    let mut env = String::new();
    for (key, value) in vars {
        env.push_str(&format!("Environment=\"{}={}\"\n", key, quote(value, false)));
    }
    let unset: Vec<_> = super::HOME_VARS.iter().filter(|key| !vars.iter().any(|(k, _)| k == *key)).copied().collect();
    if !unset.is_empty() { env.push_str(&format!("UnsetEnvironment={}\n", unset.join(" "))); }
    env
}

pub fn unit_matches_home_vars(text: &str, home: &str, vars: &[(&str, String)]) -> bool {
    if !marked(text) { return false; }
    let expected_home = format!("Environment=\"HOME={}\"", quote(home, false));
    let mut found_home = false;
    let mut config = String::new();
    for line in text.lines() {
        let line = line.trim_start();
        if line.starts_with("Environment=\"HOME=") {
            if found_home || line != expected_home { return false; }
            found_home = true;
        } else if line.starts_with("Environment=\"PATH=") {
            // The generated PATH occupies one quoted assignment.
            if !line.ends_with('"') { return false; }
            let mut chars = line[13..line.len()-1].chars();
            while let Some(c) = chars.next() {
                if c == '\\' { if chars.next().is_none() { return false; } }
                else if c == '"' { return false; }
            }
        } else if line.starts_with("Environment=") || line.starts_with("UnsetEnvironment=") {
            config.push_str(line);
            config.push('\n');
        } else if line.split('=').next().is_some_and(|key| matches!(key.trim(), "Environment" | "UnsetEnvironment" | "EnvironmentFile")) {
            return false;
        }
    }
    found_home && config == config_environment(vars)
}

pub struct Manager {
    program: PathBuf,
}
impl Default for Manager {
    fn default() -> Self {
        Self {
            program: "systemctl".into(),
        }
    }
}
impl Manager {
    fn call(&self, args: &[&str]) -> crate::util::Probe {
        let mut argv = vec![self.program.to_string_lossy().into_owned(), "--user".into()];
        argv.extend(args.iter().map(|s| s.to_string()));
        crate::util::run_probe(&argv, None, 5)
    }
    fn checked(&self, args: &[&str]) -> Result<()> {
        match self.call(args) {
            crate::util::Probe::Yes => Ok(()),
            crate::util::Probe::No(e) | crate::util::Probe::Unknown(e) => bail!("systemctl {} failed: {}", args.join(" "), e),
        }
    }
}
pub fn manager_available(m: &Manager) -> bool {
    matches!(m.call(&["show", "-p", "Version", "--value"]), crate::util::Probe::Yes)
}
pub fn service_failed(m: &Manager) -> bool {
    matches!(m.call(&["is-failed", SERVICE]), crate::util::Probe::Yes)
}
pub fn unit_loaded(m: &Manager) -> bool {
    matches!(m.call(&["is-active", TIMER]), crate::util::Probe::Yes)
}
fn fragment(m: &Manager, unit: &str) -> Option<PathBuf> {
    let program = m.program.to_str()?;
    let out = crate::util::run_capture(&[program, "--user", "show", "-p", "FragmentPath", "--value", unit], 5)?;
    let path = out.trim();
    (!path.is_empty()).then(|| PathBuf::from(path))
}
fn has_dropins(m: &Manager, unit: &str) -> bool {
    m.program.to_str().and_then(|program| crate::util::run_capture(&[program, "--user", "show", "-p", "DropInPaths", "--value", unit], 5))
        .is_none_or(|paths| !paths.trim().is_empty())
}
pub fn has_overrides(m: &Manager, dir: &Path) -> bool {
    [SERVICE, TIMER].iter().any(|unit| {
        (dir.join(unit).exists() || fragment(m, unit).is_some()) && has_dropins(m, unit)
    })
}
fn same_path(a: &Path, b: &Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

pub fn unit_paths(m: &Manager, dir: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for unit in [SERVICE, TIMER] {
        let ours = dir.join(unit);
        paths.push(ours.clone());
        if let Some(p) = fragment(m, unit) {
            if p != ours { paths.push(p); }
        }
    }
    paths
}
pub fn unit_owned(text: &str, path: &Path, home: &str, vars: &[(&str, String)]) -> bool {
    if path.file_name().is_some_and(|name| name == TIMER) { marked(text) }
    else { unit_matches_home_vars(text, home, vars) }
}
fn check_owned(paths: &[PathBuf]) -> Result<()> {
    for path in paths {
        match std::fs::read_to_string(path) {
            Ok(text) if !marked(&text) => bail!("refusing unknown or edited scheduler unit {}; remove it manually to take over", path.display()),
            Ok(_) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}
pub fn install_units(m: &Manager, dir: &Path, service: &str, timer: &str) -> Result<PathBuf> {
    if !manager_available(m) {
        return Err(NoManager.into());
    }
    if has_overrides(m, dir) { bail!("scheduler unit drop-ins exist or could not be checked; scheduler not touched"); }
    std::fs::create_dir_all(dir)?;
    let paths = [dir.join(SERVICE), dir.join(TIMER)];
    check_owned(&paths)?;
    // Never follow a unit symlink, and keep the exact previous files for rollback.
    let mut old = Vec::new();
    for path in &paths {
        match std::fs::symlink_metadata(path) {
            Ok(meta) if !meta.file_type().is_file() => bail!("refusing to replace {}", path.display()),
            Ok(_) => old.push(Some(std::fs::read(path)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => old.push(None),
            Err(e) => return Err(e.into()),
        }
    }
    for (unit, path) in [(SERVICE, &paths[0]), (TIMER, &paths[1])] {
        if let Some(found) = fragment(m, unit) {
            if !same_path(&found, path) {
                bail!("systemd reads {} instead of {}; start poo with the manager's XDG_CONFIG_HOME", found.display(), path.display());
            }
        }
    }
    let enabled = match m.call(&["is-enabled", TIMER]) {
        crate::util::Probe::Yes => true,
        crate::util::Probe::No(_) => false,
        crate::util::Probe::Unknown(e) => bail!("systemctl is-enabled failed: {}", e),
    };
    let active = unit_loaded(m);
    if old[0].as_deref() == Some(service.as_bytes()) && old[1].as_deref() == Some(timer.as_bytes()) && enabled && active {
        return Ok(paths[0].clone());
    }
    let mut enable_attempted = false;
    let result = (|| -> Result<()> {
        std::fs::write(&paths[0], service.as_bytes())?;
        std::fs::write(&paths[1], timer.as_bytes())?;
        m.checked(&["daemon-reload"])?;
        for (unit, path) in [(SERVICE, &paths[0]), (TIMER, &paths[1])] {
            let found = fragment(m, unit);
            if !found.as_ref().is_some_and(|p| same_path(p, path)) {
                bail!("systemd reads {} instead of {}; start poo with the manager's XDG_CONFIG_HOME", found.map(|p| p.display().to_string()).unwrap_or_else(|| "no unit folder".into()), path.display());
            }
        }
        if [SERVICE, TIMER].iter().any(|unit| has_dropins(m, unit)) {
            bail!("scheduler unit drop-ins exist or could not be checked; scheduler not touched");
        }
        enable_attempted = true;
        m.checked(&["enable", TIMER])?;
        m.checked(&["restart", TIMER])?;
        Ok(())
    })();
    if let Err(e) = result {
        let rollback = if !enabled && enable_attempted { m.checked(&["disable", "--now", TIMER]).err() } else { None };
        for (path, contents) in paths.iter().zip(&old) {
            match contents { Some(bytes) => std::fs::write(path, bytes)?, None if path.exists() => std::fs::remove_file(path)?, None => () }
        }
        let reload = m.checked(&["daemon-reload"]);
        let restore = if active { reload.and_then(|_| m.checked(&["restart", TIMER])).err() } else { None };
        if let Some(restore) = restore { return Err(e.context(format!("failed to restore running timer: {restore}"))); }
        return Err(match rollback { Some(rollback) => e.context(format!("failed to roll back timer enablement: {rollback}")), None => e });
    }
    Ok(paths[0].clone())
}

pub fn remove_units(m: &Manager, dir: &Path) -> Result<()> {
    let paths = [dir.join(SERVICE), dir.join(TIMER)];
    check_owned(&paths)?;
    if !manager_available(m) {
        bail!("systemd user manager unavailable; scheduler removal could not be confirmed and units were not removed");
    }
    if has_overrides(m, dir) { bail!("scheduler unit drop-ins exist or could not be checked; scheduler not touched"); }
    let mut timer_found = paths[1].exists();
    for (unit, path) in [(SERVICE, &paths[0]), (TIMER, &paths[1])] {
        if let Some(found) = fragment(m, unit) {
            if !same_path(&found, path) {
                bail!("systemd reads {} instead of {}; scheduler not touched", found.display(), path.display());
            }
            if unit == TIMER { timer_found = true; }
        }
    }
    if timer_found { m.checked(&["disable", "--now", TIMER])?; }
    for path in paths {
        match std::fs::remove_file(path) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
    }
    m.checked(&["daemon-reload"])?;
    Ok(())
}
pub fn agent_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::util::home().join(".config"))
        .join("systemd/user")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    struct Fixture {
        dir: PathBuf,
        manager: Manager,
        log: PathBuf,
    }
    impl Fixture {
        fn new(fragment: Option<&str>, fail: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "poo-systemd-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let log = dir.join("calls");
            let program = dir.join("systemctl");
            let frag = fragment
                .map(str::to_owned)
                .unwrap_or_else(|| dir.join(SERVICE).to_string_lossy().into_owned());
            let script = format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\ncase \"$*\" in\n  *'{}'*) echo 'fake failure' >&2; exit 1 ;;\n  *'FragmentPath'*'poo-scheduler.timer'*) printf '%s\\n' '{}' | sed 's/\\.service$/.timer/' ;;\n  *'FragmentPath'*) printf '%s\\n' '{}' ;;\nesac\n", log.display(), fail, frag, frag);
            std::fs::write(&program, script).unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
            Self {
                dir,
                manager: Manager { program },
                log,
            }
        }
        fn calls(&self) -> String {
            std::fs::read_to_string(&self.log).unwrap_or_default()
        }
        fn install(&self) -> Result<PathBuf> {
            install_units(&self.manager, &self.dir, &mark("service"), &mark("timer"))
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.dir).unwrap();
        }
    }
    #[test]
    fn systemd_units_tick_every_interval_and_round_trip() {
        let vars = vec![("POO_HOME", "a%\"\\$\n".to_string())];
        let (service, timer) = systemd_units("/a b/$poo", "/tmp/log", "/bin", "/home", &vars).unwrap();
        assert!(service.contains("ExecStart=\"/a b/$$poo\" schedule tick"));
        assert!(service.contains("a%%\\\""));
        assert!(unit_matches_home_vars(&service, "/home", &vars));
        assert!(timer.contains("OnActiveSec=1s\nOnUnitActiveSec=900"));
        assert!(timer.contains("WantedBy=timers.target"));
        assert!(service.contains("UnsetEnvironment=POO_CONFIG_DIR POO_STATE_DIR XDG_CONFIG_HOME XDG_STATE_HOME"));
        for log in ["/tmp/a\nb", "/tmp/a\rb"] {
            assert!(systemd_units("bin", log, "/bin", "/home", &[]).is_err());
        }
    }
    #[test]
    fn install_calls_manager_in_order() {
        let f = Fixture::new(None, "never matches");
        let script = std::fs::read_to_string(&f.manager.program).unwrap().replace(
            "case \"$*\" in", &format!("case \"$*\" in\n  *is-enabled*|*is-active*) exit 4 ;;\n  *DropInPaths*poo-scheduler.service*) [ -f '{}' ] || exit 1 ;;\n  *DropInPaths*poo-scheduler.timer*) [ -f '{}' ] || exit 1 ;;\n  *FragmentPath*poo-scheduler.service*) [ -f '{}' ] || exit 1; echo '{}' ;;\n  *FragmentPath*poo-scheduler.timer*) [ -f '{}' ] || exit 1; echo '{}' ;;", f.dir.join(SERVICE).display(), f.dir.join(TIMER).display(), f.dir.join(SERVICE).display(), f.dir.join(SERVICE).display(), f.dir.join(TIMER).display(), f.dir.join(TIMER).display()));
        std::fs::write(&f.manager.program, script).unwrap();
        f.install().unwrap();
        assert!(f.dir.join(SERVICE).exists() && f.dir.join(TIMER).exists());
        assert_eq!(f.calls(), "--user show -p Version --value\n--user show -p FragmentPath --value poo-scheduler.service\n--user show -p FragmentPath --value poo-scheduler.timer\n--user show -p FragmentPath --value poo-scheduler.service\n--user show -p FragmentPath --value poo-scheduler.timer\n--user is-enabled poo-scheduler.timer\n--user is-active poo-scheduler.timer\n--user daemon-reload\n--user show -p FragmentPath --value poo-scheduler.service\n--user show -p FragmentPath --value poo-scheduler.timer\n--user show -p DropInPaths --value poo-scheduler.service\n--user show -p DropInPaths --value poo-scheduler.timer\n--user enable poo-scheduler.timer\n--user restart poo-scheduler.timer\n");
    }
    #[test]
    fn install_refuses_unread_folder() {
        let f = Fixture::new(Some("/elsewhere/poo-scheduler.service"), "never matches");
        std::fs::write(f.dir.join(SERVICE), mark("old service")).unwrap();
        std::fs::write(f.dir.join(TIMER), mark("old timer")).unwrap();
        let err = f.install().unwrap_err().to_string();
        assert!(err.contains("/elsewhere") && err.contains(&f.dir.to_string_lossy().to_string()));
        assert_eq!(std::fs::read_to_string(f.dir.join(SERVICE)).unwrap(), mark("old service"));
        assert_eq!(std::fs::read_to_string(f.dir.join(TIMER)).unwrap(), mark("old timer"));
        assert!(!f.calls().contains("enable"));
    }
    #[test]
    fn install_handles_missing_manager_and_stderr() {
        let f = Fixture::new(None, "Version");
        assert_eq!(f.install().unwrap_err().to_string(), MANUAL);
        assert!(!f.dir.join(SERVICE).exists());
        assert_eq!(f.calls(), "--user show -p Version --value\n");
        let f = Fixture::new(None, " enable ");
        assert!(f
            .install()
            .unwrap_err()
            .to_string()
            .contains("fake failure"));
    }
    #[test]
    fn remove_with_and_without_manager() {
        for fail in ["never matches", "Version"] {
            let f = Fixture::new(None, fail);
            for name in [SERVICE, TIMER, "other.service"] {
                std::fs::write(f.dir.join(name), mark("x")).unwrap();
            }
            if fail == "Version" {
                assert!(remove_units(&f.manager, &f.dir).is_err());
                assert!(f.dir.join(TIMER).exists());
                assert_eq!(f.calls(), "--user show -p Version --value\n");
                continue;
            }
            remove_units(&f.manager, &f.dir).unwrap();
            assert!(!f.dir.join(SERVICE).exists() && !f.dir.join(TIMER).exists());
            assert!(f.dir.join("other.service").exists());
            {
                assert_eq!(f.calls(), "--user show -p Version --value\n--user show -p DropInPaths --value poo-scheduler.service\n--user show -p DropInPaths --value poo-scheduler.timer\n--user show -p FragmentPath --value poo-scheduler.service\n--user show -p FragmentPath --value poo-scheduler.timer\n--user disable --now poo-scheduler.timer\n--user daemon-reload\n");
            }
        }
        let f = Fixture::new(None, "FragmentPath");
        std::fs::write(f.dir.join(TIMER), mark("timer")).unwrap();
        remove_units(&f.manager, &f.dir).unwrap();
        assert!(f.calls().contains("disable --now poo-scheduler.timer"));
    }
    #[test]
    fn failed_disable_keeps_units_for_retry() {
        let f = Fixture::new(None, "disable");
        for name in [SERVICE, TIMER] { std::fs::write(f.dir.join(name), mark(name)).unwrap(); }
        assert!(remove_units(&f.manager, &f.dir).is_err());
        assert!(f.dir.join(SERVICE).exists() && f.dir.join(TIMER).exists());
        assert!(remove_units(&f.manager, &f.dir).is_err());
        assert_eq!(f.calls().matches("disable --now").count(), 2);
    }
    #[test]
    fn failed_refresh_preserves_both_files() {
        for fail in ["daemon-reload", " enable ", "restart"] {
            let f = Fixture::new(None, fail);
            std::fs::write(f.dir.join(SERVICE), mark("old service")).unwrap();
            std::fs::write(f.dir.join(TIMER), mark("old timer")).unwrap();
            let err = f.install().unwrap_err();
            if fail == "restart" {
                assert!(err.to_string().contains("failed to restore running timer"));
                assert_eq!(f.calls().matches("restart poo-scheduler.timer").count(), 2);
            }
            assert_eq!(std::fs::read_to_string(f.dir.join(SERVICE)).unwrap(), mark("old service"));
            assert_eq!(std::fs::read_to_string(f.dir.join(TIMER)).unwrap(), mark("old timer"));
        }
    }
    #[test]
    fn unchanged_active_timer_is_not_restarted() {
        let f = Fixture::new(None, "never matches");
        f.install().unwrap();
        f.install().unwrap();
        assert_eq!(f.calls().matches("restart").count(), 1);
    }
    #[test]
    fn failed_service_is_distinct_from_active_timer_and_unknown() {
        let f = Fixture::new(None, "never matches");
        assert!(unit_loaded(&f.manager));
        assert!(service_failed(&f.manager));
        let f = Fixture::new(None, "is-failed");
        assert!(unit_loaded(&f.manager));
        assert!(!service_failed(&f.manager));
        let missing = Manager { program: f.dir.join("missing") };
        assert!(!unit_loaded(&missing));
        assert!(!service_failed(&missing));
    }
    #[test]
    fn ownership_ignores_path_contents_and_requires_exact_config() {
        let vars = vec![("POO_HOME", "a%\"\\".to_owned())];
        let (service, _) = systemd_units("bin", "log", "/POO_HOME/XDG_STATE_HOME", "/XDG_CONFIG_HOME", &vars).unwrap();
        assert!(unit_matches_home_vars(&service, "/XDG_CONFIG_HOME", &vars));
        let body = service.split_once('\n').unwrap().1;
        assert!(!unit_matches_home_vars(&mark(&body.replace("UnsetEnvironment=", "#UnsetEnvironment=")), "/XDG_CONFIG_HOME", &vars));
        assert!(!unit_matches_home_vars(&mark(&(body.to_owned() + "EnvironmentFile=/tmp/config\n")), "/XDG_CONFIG_HOME", &vars));
        assert!(!unit_matches_home_vars(&mark(&(body.to_owned() + "Environment=\"XDG_FUTURE=x\"\n")), "/XDG_CONFIG_HOME", &vars));
        assert!(!unit_matches_home_vars(&service, "/XDG_CONFIG_HOME", &[]));
        assert!(!unit_matches_home_vars(&service, "/home/two", &vars));
        assert!(!unit_matches_home_vars(&mark("Environment=POO_HOME=/other/config"), "/home", &[]));
        assert!(!unit_matches_home_vars(&mark("Environment=\"XDG_FUTURE=value\""), "/home", &[]));
        assert!(!unit_matches_home_vars(&mark(""), "/home", &[]));
    }
    #[test]
    fn fresh_restart_failure_restores_manager_state() {
        let f = Fixture::new(None, "never matches");
        let enabled = f.dir.join("enabled");
        let active = f.dir.join("active");
        let script = std::fs::read_to_string(&f.manager.program).unwrap().replace(
            "case \"$*\" in",
            &format!("case \"$*\" in\n  *is-enabled*|*is-active*) exit 4 ;;\n  *' enable '*) touch '{}' ;;\n  *' restart '*) touch '{}'; exit 1 ;;\n  *' disable --now '*) rm -f '{}' '{}' ;;", enabled.display(), active.display(), enabled.display(), active.display()));
        std::fs::write(&f.manager.program, script).unwrap();
        assert!(f.install().is_err());
        assert!(!enabled.exists() && !active.exists());
        assert!(!f.dir.join(SERVICE).exists() && !f.dir.join(TIMER).exists());
    }
    #[test]
    fn missing_timer_and_exit_four_are_tolerated() {
        let f = Fixture::new(None, "never matches");
        let script = std::fs::read_to_string(&f.manager.program).unwrap().replace(
            "case \"$*\" in", "case \"$*\" in\n  *is-enabled*) exit 4 ;;");
        std::fs::write(&f.manager.program, script).unwrap();
        f.install().unwrap();
        assert!(f.calls().contains("enable poo-scheduler.timer"));
        let f = Fixture::new(Some(""), "disable");
        std::fs::write(f.dir.join(SERVICE), mark("service")).unwrap();
        remove_units(&f.manager, &f.dir).unwrap();
        assert!(!f.dir.join(SERVICE).exists());
    }
    #[test]
    fn foreign_or_edited_timer_is_not_replaced_or_removed() {
        let f = Fixture::new(None, "never matches");
        let timer = f.dir.join(TIMER);
        for contents in ["foreign".to_string(), format!("{}Extra=yes\n", mark("timer"))] {
            std::fs::write(&timer, &contents).unwrap();
            assert!(f.install().is_err());
            assert!(remove_units(&f.manager, &f.dir).is_err());
            assert_eq!(std::fs::read_to_string(&timer).unwrap(), contents);
        }
    }
    #[test]
    fn dropins_block_install_and_removal() {
        let f = Fixture::new(None, "never matches");
        let script = std::fs::read_to_string(&f.manager.program).unwrap().replace(
            "case \"$*\" in", "case \"$*\" in\n  *DropInPaths*) echo /foreign/override.conf ;;");
        std::fs::write(&f.manager.program, script).unwrap();
        std::fs::write(f.dir.join(TIMER), mark("timer")).unwrap();
        assert!(f.install().is_err());
        assert!(remove_units(&f.manager, &f.dir).is_err());
        assert!(f.dir.join(TIMER).exists());

        let f = Fixture::new(None, "never matches");
        let script = std::fs::read_to_string(&f.manager.program).unwrap().replace(
            "case \"$*\" in", &format!("case \"$*\" in\n  *DropInPaths*) [ ! -f '{}' ] || echo /foreign/override.conf ;;", f.dir.join(SERVICE).display()));
        std::fs::write(&f.manager.program, script).unwrap();
        // A fresh install has no fragment before the write; the post-reload check must stop it.
        let script = std::fs::read_to_string(&f.manager.program).unwrap().replace(
            "case \"$*\" in", &format!("case \"$*\" in\n  *FragmentPath*poo-scheduler.service*) [ -f '{}' ] || exit 1; echo '{}' ;;\n  *FragmentPath*poo-scheduler.timer*) [ -f '{}' ] || exit 1; echo '{}' ;;", f.dir.join(SERVICE).display(), f.dir.join(SERVICE).display(), f.dir.join(TIMER).display(), f.dir.join(TIMER).display()));
        std::fs::write(&f.manager.program, script).unwrap();
        assert!(f.install().is_err());
        assert!(!f.calls().contains("--user enable "));
        assert!(!f.dir.join(SERVICE).exists() && !f.dir.join(TIMER).exists());
    }
    #[test]
    fn unit_paths_include_systemd_fragment() {
        let f = Fixture::new(Some("/elsewhere/poo-scheduler.service"), "never matches");
        assert_eq!(
            unit_paths(&f.manager, &f.dir),
            vec![
                f.dir.join(SERVICE),
                PathBuf::from("/elsewhere/poo-scheduler.service"),
                f.dir.join(TIMER),
                PathBuf::from("/elsewhere/poo-scheduler.timer")
            ]
        );
    }
}
