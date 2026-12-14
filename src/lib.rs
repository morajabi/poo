//! poo: find and safely free disk space eaten by dev builds, worktrees, caches,
//! simulators and the rest. Every piece of knowledge lives in mods (`rules/core`).

pub mod agent;
pub mod ask;
pub mod backup;
pub mod bulk;
pub mod catalog;
pub mod clean;
pub mod config;
pub mod contrib;
pub mod delete;
pub mod fsevents;
pub mod fsutil;
pub mod growth;
pub mod hints;
pub mod hooks;
pub mod ignored;
pub mod mcp;
pub mod ops;
pub mod render;
pub mod safety;
pub mod model;
pub mod plan;
pub mod procs;
pub mod providers;
pub mod scan;
pub mod secrets;
pub mod schedule;
pub mod telemetry;
pub mod tui;
pub mod update;
pub mod util;
pub mod watch;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const REPO: &str = "morajabi/poo";

#[cfg(test)]
pub(crate) fn isolated_secret_test(name: &str) -> bool {
    if std::env::var_os("POO_SECRET_TEST_CHILD").is_some() {
        let root = std::path::PathBuf::from(std::env::var_os("POO_HOME").unwrap());
        assert!(root.starts_with(std::env::temp_dir()));
        assert!(crate::config::config_dir().starts_with(&root));
        assert!(crate::config::state_dir().starts_with(&root));
        assert_eq!(crate::util::home(), root);
        return false;
    }
    let root = std::env::temp_dir().join(format!("poo-secret-test-{}-{}-{}", std::process::id(), crate::util::short_hash(name), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    std::fs::create_dir(&root).unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env("POO_SECRET_TEST_CHILD", "1").env("POO_HOME", &root)
        .env("HOME", &root).env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").env("GIT_TEMPLATE_DIR", "/dev/null")
        .env_remove("POO_CONFIG_DIR").env_remove("POO_STATE_DIR").env_remove("CODEX_HOME").env_remove("CLAUDE_CONFIG_DIR").env_remove("PI_CODING_AGENT_DIR")
        .output().unwrap();
    std::fs::remove_dir_all(&root).unwrap();
    assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    assert!(String::from_utf8_lossy(&output.stdout).contains("test result: ok. 1 passed;"), "child did not run exactly one test");
    true
}
