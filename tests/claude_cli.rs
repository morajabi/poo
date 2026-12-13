//! `poo integration install|uninstall claude` runs the `claude` it found in `~/.local/bin`
//! even when the caller's PATH (the app's launchd PATH) does not list that folder.

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;

/// A throwaway home whose `~/.local/bin/claude` appends its arguments to `argv.log`.
fn fake_home(name: &str) -> PathBuf {
    let home = std::env::temp_dir().join(format!("poo-claude-cli-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let bin = home.join(".local/bin");
    std::fs::create_dir_all(&bin).unwrap();
    let claude = bin.join("claude");
    std::fs::write(&claude, format!("#!/bin/sh\necho \"$*\" >> {}\n", home.join("argv.log").display())).unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    home
}

fn poo(home: &PathBuf, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_poo"))
        .args(["integration"])
        .args(args)
        .env("HOME", home)
        .env("POO_HOME", home.join(".poo"))
        .env_remove("CLAUDE_CONFIG_DIR")
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap()
}

fn argv(home: &PathBuf) -> Vec<String> {
    std::fs::read_to_string(home.join("argv.log")).unwrap_or_default().lines().map(String::from).collect()
}

#[test]
fn install_runs_claude_from_local_bin() {
    let home = fake_home("install");
    let out = poo(&home, &["install", "claude", "--mcp-only", "--yes"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let log = argv(&home);
    assert_eq!(log.len(), 2, "{:?}", log);
    assert_eq!(log[0], "mcp remove --scope user poo");
    assert!(log[1].starts_with("mcp add --scope user poo -- ") && log[1].ends_with(" mcp"), "{}", log[1]);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn uninstall_runs_claude_from_local_bin() {
    let home = fake_home("uninstall");
    let out = poo(&home, &["uninstall", "claude"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(argv(&home), ["mcp remove --scope user poo"]);
    let _ = std::fs::remove_dir_all(&home);
}
