//! systemd user units and the manager operations used to maintain them.
use anyhow::{bail, Result};
use std::path::{Path, PathBuf};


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
) -> (String, String) {
    let mut env = String::new();
    for (key, value) in [("PATH", path), ("HOME", home)]
        .into_iter()
        .chain(vars.iter().map(|(k, v)| (*k, v.as_str())))
    {
        env.push_str(&format!(
            "Environment=\"{}={}\"\n",
            key,
            quote(value, false)
        ));
    }
    let unset: Vec<_> = super::HOME_VARS.iter().filter(|key| !vars.iter().any(|(k, _)| k == *key)).copied().collect();
    if !unset.is_empty() { env.push_str(&format!("UnsetEnvironment={}\n", unset.join(" "))); }
    let log = log.replace('%', "%%");
    let service = format!("[Unit]\nDescription=poo scheduler\n\n[Service]\nType=oneshot\nExecStart=\"{}\" schedule tick\n{}Nice=10\nIOSchedulingClass=idle\nStandardOutput=append:{}\nStandardError=append:{}\n", quote(bin, true), env, log, log);
    let timer = format!("[Unit]\nDescription=poo scheduler timer\n\n[Timer]\nOnActiveSec=1s\nOnUnitActiveSec={}\n\n[Install]\nWantedBy=timers.target\n", super::TICK_SECS);
    (service, timer)
}

pub fn unit_home_vars(text: &str) -> Option<Vec<(&'static str, String)>> {
    let mut vars = Vec::new();
    for line in text.lines().filter(|line| line.trim_start().starts_with("Environment=")) {
        if !line.contains("POO_") && !line.contains("XDG_") { continue; }
        let mut matched = false;
        for key in super::HOME_VARS {
            let prefix = format!("Environment=\"{}=", key);
            if let Some(value) = line.strip_prefix(&prefix).and_then(|v| v.strip_suffix('"')) {
                if vars.iter().any(|(k, _)| *k == key) { return None; }
                let mut out = String::new();
                let mut chars = value.chars();
                while let Some(c) = chars.next() {
                    match c {
                        '\\' => out.push(match chars.next()? {
                            'n' => '\n', 'r' => '\r', 't' => '\t',
                            '\\' => '\\', '"' => '"', _ => return None,
                        }),
                        '%' if chars.next()? == '%' => out.push('%'),
                        '%' => return None,
                        c => out.push(c),
                    }
                }
                vars.push((key, out));
                matched = true;
                break;
            }
        }
        if !matched { return None; }
    }
    vars.sort_by_key(|(key, _)| super::HOME_VARS.iter().position(|k| k == key));
    Some(vars)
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
    #[cfg(test)]
    fn fake(program: PathBuf) -> Self {
        Self { program }
    }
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
pub fn unit_loaded(m: &Manager) -> bool {
    matches!(m.call(&["is-active", TIMER]), crate::util::Probe::Yes)
}
fn fragment(m: &Manager, unit: &str) -> Option<PathBuf> {
    let program = m.program.to_str()?;
    let out = crate::util::run_capture(&[program, "--user", "show", "-p", "FragmentPath", "--value", unit], 5)?;
    let path = out.trim();
    (!path.is_empty()).then(|| PathBuf::from(path))
}
fn same_path(a: &Path, b: &Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

pub fn unit_paths(m: &Manager, dir: &Path) -> Vec<PathBuf> {
    let ours = dir.join(SERVICE);
    let mut paths = vec![ours.clone()];
    if let Some(p) = fragment(m, SERVICE) {
        if p != ours {
            paths.push(p);
        }
    }
    paths
}
fn write_unit(path: &Path, contents: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let tmp = path.with_extension(format!("tmp-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let result = (|| -> Result<()> {
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        file.write_all(contents)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() { let _ = std::fs::remove_file(tmp); }
    result
}
pub fn install_units(m: &Manager, dir: &Path, service: &str, timer: &str) -> Result<PathBuf> {
    if !manager_available(m) {
        bail!(MANUAL);
    }
    std::fs::create_dir_all(dir)?;
    let paths = [dir.join(SERVICE), dir.join(TIMER)];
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
    if old[0].as_deref() == Some(service.as_bytes()) && old[1].as_deref() == Some(timer.as_bytes()) && unit_loaded(m) {
        return Ok(paths[0].clone());
    }
    let result = (|| -> Result<()> {
        write_unit(&paths[0], service.as_bytes())?;
        write_unit(&paths[1], timer.as_bytes())?;
        m.checked(&["daemon-reload"])?;
        for (unit, path) in [(SERVICE, &paths[0]), (TIMER, &paths[1])] {
            let found = fragment(m, unit);
            if !found.as_ref().is_some_and(|p| same_path(p, path)) {
                bail!("systemd reads {} instead of {}; start poo with the manager's XDG_CONFIG_HOME", found.map(|p| p.display().to_string()).unwrap_or_else(|| "no unit folder".into()), path.display());
            }
        }
        m.checked(&["enable", TIMER])?;
        m.checked(&["restart", TIMER])?;
        Ok(())
    })();
    if let Err(e) = result {
        for (path, contents) in paths.iter().zip(&old) {
            match contents { Some(bytes) => write_unit(path, bytes)?, None if path.exists() => std::fs::remove_file(path)?, None => () }
        }
        let _ = m.checked(&["daemon-reload"]);
        return Err(e);
    }
    Ok(paths[0].clone())
}

pub fn remove_units(m: &Manager, dir: &Path) -> Result<()> {
    let available = manager_available(m);
    if available {
        for unit in [SERVICE, TIMER] {
            if let Some(found) = fragment(m, unit) {
                if !same_path(&found, &dir.join(unit)) {
                    bail!("systemd reads {} instead of {}; scheduler not touched", found.display(), dir.join(unit).display());
                }
            }
        }
        m.checked(&["disable", "--now", TIMER])?;
    }
    for name in [SERVICE, TIMER] {
        match std::fs::remove_file(dir.join(name)) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
    }
    let reload = if available {
        m.checked(&["daemon-reload"]).map(|_| ())
    } else {
        Ok(())
    };
    reload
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
                manager: Manager::fake(program),
                log,
            }
        }
        fn calls(&self) -> String {
            std::fs::read_to_string(&self.log).unwrap_or_default()
        }
        fn install(&self) -> Result<PathBuf> {
            install_units(&self.manager, &self.dir, "service", "timer")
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
        let (service, timer) = systemd_units("/a b/$poo", "/tmp/log", "/bin", "/home", &vars);
        assert!(service.contains("ExecStart=\"/a b/$$poo\" schedule tick"));
        assert!(service.contains("a%%\\\""));
        assert_eq!(unit_home_vars(&service), Some(vars));
        assert!(timer.contains("OnActiveSec=1s\nOnUnitActiveSec=900"));
        assert!(timer.contains("WantedBy=timers.target"));
    }
    #[test]
    fn install_calls_manager_in_order() {
        let f = Fixture::new(None, "never matches");
        f.install().unwrap();
        assert!(f.dir.join(SERVICE).exists() && f.dir.join(TIMER).exists());
        assert_eq!(f.calls(), "--user show -p Version --value\n--user show -p FragmentPath --value poo-scheduler.service\n--user show -p FragmentPath --value poo-scheduler.timer\n--user daemon-reload\n--user show -p FragmentPath --value poo-scheduler.service\n--user show -p FragmentPath --value poo-scheduler.timer\n--user enable poo-scheduler.timer\n--user restart poo-scheduler.timer\n");
    }
    #[test]
    fn install_refuses_unread_folder() {
        let f = Fixture::new(Some("/elsewhere/poo-scheduler.service"), "never matches");
        let err = f.install().unwrap_err().to_string();
        assert!(err.contains("/elsewhere") && err.contains(&f.dir.to_string_lossy().to_string()));
        assert!(!f.dir.join(SERVICE).exists() && !f.dir.join(TIMER).exists());
        assert!(!f.calls().contains("enable"));
    }
    #[test]
    fn install_handles_missing_manager_and_stderr() {
        let f = Fixture::new(None, "Version");
        assert_eq!(f.install().unwrap_err().to_string(), MANUAL);
        assert!(!f.dir.join(SERVICE).exists());
        assert_eq!(f.calls(), "--user show -p Version --value\n");
        let f = Fixture::new(None, "enable");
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
                std::fs::write(f.dir.join(name), "x").unwrap();
            }
            remove_units(&f.manager, &f.dir).unwrap();
            assert!(!f.dir.join(SERVICE).exists() && !f.dir.join(TIMER).exists());
            assert!(f.dir.join("other.service").exists());
            if fail == "Version" {
                assert_eq!(f.calls(), "--user show -p Version --value\n");
            } else {
                assert_eq!(f.calls(), "--user show -p Version --value\n--user show -p FragmentPath --value poo-scheduler.service\n--user show -p FragmentPath --value poo-scheduler.timer\n--user disable --now poo-scheduler.timer\n--user daemon-reload\n");
            }
        }
    }
    #[test]
    fn unknown_ownership_is_rejected() {
        assert_eq!(unit_home_vars("Environment=POO_HOME=/other/config"), None);
        assert_eq!(unit_home_vars(r#"Environment="POO_HOME=other\q""#), None);
        assert_eq!(unit_home_vars("Environment=\"XDG_FUTURE=value\""), None);
        let (service, _) = systemd_units("/bin/poo", "/tmp/log", "/bin", "/home", &[]);
        assert!(service.contains("UnsetEnvironment=POO_HOME POO_CONFIG_DIR POO_STATE_DIR XDG_CONFIG_HOME XDG_STATE_HOME"));
    }
    #[test]
    fn failed_disable_keeps_units_for_retry() {
        let f = Fixture::new(None, "disable");
        for name in [SERVICE, TIMER] { std::fs::write(f.dir.join(name), name).unwrap(); }
        assert!(remove_units(&f.manager, &f.dir).is_err());
        assert!(f.dir.join(SERVICE).exists() && f.dir.join(TIMER).exists());
        assert!(remove_units(&f.manager, &f.dir).is_err());
        assert_eq!(f.calls().matches("disable --now").count(), 2);
    }
    #[test]
    fn failed_refresh_preserves_both_files() {
        for fail in ["daemon-reload", "enable", "restart"] {
            let f = Fixture::new(None, fail);
            std::fs::write(f.dir.join(SERVICE), "old service").unwrap();
            std::fs::write(f.dir.join(TIMER), "old timer").unwrap();
            assert!(f.install().is_err());
            assert_eq!(std::fs::read_to_string(f.dir.join(SERVICE)).unwrap(), "old service");
            assert_eq!(std::fs::read_to_string(f.dir.join(TIMER)).unwrap(), "old timer");
        }
        let f = Fixture::new(Some("/elsewhere/poo-scheduler.service"), "never matches");
        std::fs::write(f.dir.join(SERVICE), "old service").unwrap();
        std::fs::write(f.dir.join(TIMER), "old timer").unwrap();
        assert!(f.install().is_err());
        assert_eq!(std::fs::read_to_string(f.dir.join(SERVICE)).unwrap(), "old service");
        assert_eq!(std::fs::read_to_string(f.dir.join(TIMER)).unwrap(), "old timer");
    }
    #[test]
    fn unchanged_active_timer_is_not_restarted() {
        let f = Fixture::new(None, "never matches");
        f.install().unwrap();
        f.install().unwrap();
        assert_eq!(f.calls().matches("restart").count(), 1);
    }
    #[test]
    fn status_and_fragment_use_fake_manager() {
        let f = Fixture::new(Some("/elsewhere/poo-scheduler.service"), "never matches");
        assert!(unit_loaded(&f.manager));
        assert_eq!(
            unit_paths(&f.manager, &f.dir),
            vec![
                f.dir.join(SERVICE),
                PathBuf::from("/elsewhere/poo-scheduler.service")
            ]
        );
        let f = Fixture::new(None, "is-active");
        assert!(!unit_loaded(&f.manager));
    }
}
