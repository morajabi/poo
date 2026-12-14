//! systemd user units and the manager operations used to maintain them.
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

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
    let log = quote(log, false);
    let service = format!("[Unit]\nDescription=poo scheduler\n\n[Service]\nType=oneshot\nExecStart=\"{}\" schedule tick\n{}Nice=10\nIOSchedulingClass=idle\nStandardOutput=append:{}\nStandardError=append:{}\n", quote(bin, true), env, log, log);
    let timer = format!("[Unit]\nDescription=poo scheduler timer\n\n[Timer]\nOnActiveSec=1s\nOnUnitActiveSec={}\n\n[Install]\nWantedBy=timers.target\n", super::TICK_SECS);
    (service, timer)
}

pub fn unit_home_vars(text: &str) -> Vec<(&'static str, String)> {
    super::HOME_VARS
        .iter()
        .filter_map(|key| {
            let prefix = format!("Environment=\"{}=", key);
            let value = text
                .lines()
                .find_map(|line| line.strip_prefix(&prefix)?.strip_suffix('"'))?;
            let mut out = String::new();
            let mut chars = value.chars();
            while let Some(c) = chars.next() {
                match c {
                    '\\' => out.push(match chars.next()? {
                        'n' => '\n',
                        'r' => '\r',
                        't' => '\t',
                        c => c,
                    }),
                    '%' => {
                        if chars.next()? != '%' {
                            return None;
                        }
                        out.push('%');
                    }
                    c => out.push(c),
                }
            }
            Some((*key, out))
        })
        .collect()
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
    fn call(&self, args: &[&str]) -> std::io::Result<Output> {
        Command::new(&self.program)
            .arg("--user")
            .args(args)
            .output()
    }
    fn checked(&self, args: &[&str]) -> Result<Output> {
        let output = self
            .call(args)
            .with_context(|| format!("systemctl {}", args.join(" ")))?;
        if !output.status.success() {
            bail!(
                "systemctl {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(output)
    }
}
pub fn manager_available(m: &Manager) -> bool {
    m.call(&["show", "-p", "Version", "--value"])
        .is_ok_and(|o| o.status.success())
}
pub fn unit_loaded(m: &Manager) -> bool {
    m.call(&["is-active", TIMER])
        .is_ok_and(|o| o.status.success())
}
fn fragment(m: &Manager) -> Option<PathBuf> {
    let out = m
        .call(&["show", "-p", "FragmentPath", "--value", SERVICE])
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let path = String::from_utf8(out.stdout).ok()?;
    let path = path.trim();
    (!path.is_empty()).then(|| PathBuf::from(path))
}
pub fn unit_paths(m: &Manager, dir: &Path) -> Vec<PathBuf> {
    let ours = dir.join(SERVICE);
    let mut paths = vec![ours.clone()];
    if let Some(p) = fragment(m) {
        if p != ours {
            paths.push(p);
        }
    }
    paths
}
pub fn install_units(m: &Manager, dir: &Path, service: &str, timer: &str) -> Result<PathBuf> {
    if !manager_available(m) {
        bail!(MANUAL);
    }
    std::fs::create_dir_all(dir)?;
    let service_path = dir.join(SERVICE);
    std::fs::write(&service_path, service)?;
    std::fs::write(dir.join(TIMER), timer)?;
    m.checked(&["daemon-reload"])?;
    let found = fragment(m);
    if found.as_deref() != Some(service_path.as_path()) {
        std::fs::remove_file(&service_path)?;
        std::fs::remove_file(dir.join(TIMER))?;
        bail!(
            "systemd reads {} instead of {}; start poo with the manager's XDG_CONFIG_HOME",
            found
                .as_deref()
                .and_then(Path::parent)
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "no unit folder".into()),
            dir.display()
        );
    }
    m.checked(&["enable", TIMER])?;
    m.checked(&["restart", TIMER])?;
    Ok(service_path)
}
pub fn remove_units(m: &Manager, dir: &Path) -> Result<()> {
    let available = manager_available(m);
    let disable = if available {
        m.checked(&["disable", "--now", TIMER]).map(|_| ())
    } else {
        Ok(())
    };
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
    disable?;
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
            let script = format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\ncase \"$*\" in\n  *'{}'*) echo 'fake failure' >&2; exit 1 ;;\n  *'FragmentPath'*) printf '%s\\n' '{}' ;;\nesac\n", log.display(), fail, frag);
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
        assert_eq!(unit_home_vars(&service), vars);
        assert!(timer.contains("OnActiveSec=1s\nOnUnitActiveSec=900"));
        assert!(timer.contains("WantedBy=timers.target"));
    }
    #[test]
    fn install_calls_manager_in_order() {
        let f = Fixture::new(None, "never matches");
        f.install().unwrap();
        assert!(f.dir.join(SERVICE).exists() && f.dir.join(TIMER).exists());
        assert_eq!(f.calls(), "--user show -p Version --value\n--user daemon-reload\n--user show -p FragmentPath --value poo-scheduler.service\n--user enable poo-scheduler.timer\n--user restart poo-scheduler.timer\n");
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
                assert_eq!(f.calls(), "--user show -p Version --value\n--user disable --now poo-scheduler.timer\n--user daemon-reload\n");
            }
        }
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
