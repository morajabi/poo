//! Registering the MCP server with Claude Code from the app: the app (and launchd) starts poo
//! with only the system folders on PATH, while the native installer puts `claude` in
//! ~/.local/bin. poo finds it there, so it must also run it from there (#35).
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

fn poo(home: &Path, args: &[&str]) -> std::process::Output {
    run_poo(home, Path::new(env!("CARGO_BIN_EXE_poo")), "/usr/bin:/bin:/usr/sbin:/sbin", args)
}

fn run_poo(home: &Path, exe: &Path, path: &str, args: &[&str]) -> std::process::Output {
    Command::new(exe)
        .args(args)
        .env_clear()
        .env("PATH", path)
        .env("HOME", home)
        .env("POO_HOME", home.join(".poo"))
        .env("POO_NO_UPDATE_CHECK", "1")
        .env("POO_NO_TELEMETRY", "1")
        .output()
        .unwrap()
}

/// A home with Claude Code's config folder and `claude` in ~/.local/bin running `script`.
fn home_with_claude(name: &str, script: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let home = std::env::temp_dir().join(format!("poo-agent-install-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let home = home.canonicalize().unwrap();
    let bin = home.join(".local/bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    let claude = bin.join("claude");
    std::fs::write(&claude, format!("#!/bin/sh\n{}\n", script)).unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    (home, bin)
}

#[test]
fn claude_in_local_bin_is_run_from_there_with_the_app_path() {
    let (home, bin) = home_with_claude("ok", "echo \"$* | PATH=$PATH\" >> \"$HOME/claude.log\"");

    let out = poo(&home, &["integration", "install", "claude", "--yes"]);
    assert!(out.status.success(), "install failed: {}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let log = std::fs::read_to_string(home.join("claude.log")).unwrap_or_default();
    let add = log.lines().find(|l| l.starts_with("mcp add --scope user poo -- ")).unwrap_or_else(|| panic!("no `claude mcp add` ran:\n{}", log));
    // `claude` finds tools installed beside it (a `#!/usr/bin/env node` launcher, for one).
    assert!(add.contains(&format!("PATH={}:", bin.display())), "{}", add);

    std::fs::remove_file(home.join("claude.log")).unwrap();
    let out = poo(&home, &["integration", "uninstall", "claude"]);
    assert!(out.status.success(), "uninstall failed: {}", String::from_utf8_lossy(&out.stderr));
    let log = std::fs::read_to_string(home.join("claude.log")).unwrap_or_default();
    assert!(log.contains("mcp remove --scope user poo"), "no `claude mcp remove` ran:\n{}", log);
    let _ = std::fs::remove_dir_all(&home);
}

/// The app shows only the error message, so it says why an install failed, not just how many.
#[test]
fn a_failed_install_says_why() {
    let (home, _) = home_with_claude("fail", "[ \"$2\" = add ] && { echo 'MCP server poo already exists' >&2; exit 1; }; exit 0");
    let out = poo(&home, &["integration", "install", "claude", "--yes", "--json"]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("1 of the installs failed (claude: failed: claude mcp add failed: MCP server poo already exists)"), "{}", err);
    let _ = std::fs::remove_dir_all(&home);
}

/// Registered means a `poo` entry under `mcpServers`, not the word anywhere in ~/.claude.json
/// (a project folder named poo, a tool name).
#[test]
fn registration_is_read_from_the_servers_key() {
    let (home, _) = home_with_claude("status", "exit 0");
    let registered = |json: &str| {
        std::fs::write(home.join(".claude.json"), json).unwrap();
        let out = poo(&home, &["integration", "status", "--json"]);
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stdout)));
        let list = v.as_array().cloned().or_else(|| v.get("targets").and_then(|t| t.as_array()).cloned()).expect("targets");
        list.iter().find(|t| t["id"] == "claude").unwrap()["mcp_registered"].as_bool().unwrap()
    };
    assert!(!registered(r#"{"projects":{"/x/poo":{"allowedTools":["poo"]}},"tip":"\"poo\""}"#));
    assert!(registered(r#"{"mcpServers":{"poo":{"command":"poo","args":["mcp"]}}}"#));
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn homebrew_installs_save_the_prefix_link_only_for_the_active_version() {
    use std::fs;

    let (home, bin) = home_with_claude("homebrew", "exit 0");
    fs::create_dir(home.join(".cursor")).unwrap();
    let launchctl = bin.join("launchctl");
    fs::write(&launchctl, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&launchctl, fs::Permissions::from_mode(0o755)).unwrap();

    let cellar = home.join("brew/Cellar/poo/0.1.26/bin/poo");
    let link = home.join("brew/bin/poo");
    fs::create_dir_all(cellar.parent().unwrap()).unwrap();
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    fs::copy(env!("CARGO_BIN_EXE_poo"), &cellar).unwrap();
    std::os::unix::fs::symlink("../Cellar/poo/0.1.26/bin/poo", &link).unwrap();

    let path = format!("{}:/usr/bin:/bin", bin.display());
    let install = |exe: &Path, args: &[&str]| {
        let out = run_poo(&home, exe, &path, args);
        assert!(out.status.success(), "{args:?}: {out:?}");
    };
    let json = |path: &str| serde_json::from_slice::<serde_json::Value>(&fs::read(home.join(path)).unwrap()).unwrap();
    let cursor = &["integration", "install", "cursor", "--yes"];
    install(&link, cursor);
    assert_eq!(json(".cursor/mcp.json")["mcpServers"]["poo"]["command"], link.to_str().unwrap());

    install(&link, &["hooks", "install", "claude", "--yes"]);
    let settings = json(".claude/settings.json");
    let command = settings["hooks"]["SessionEnd"][0]["hooks"][0]["command"].as_str().unwrap();
    assert!(command.starts_with(&format!("\"{}\" ", link.display())), "{command}");

    #[cfg(target_os = "macos")]
    {
        install(&link, &["schedule", "install"]);
        let plist = plist::Value::from_file(home.join("Library/LaunchAgents/com.morajabi.poo.scheduler.plist")).unwrap();
        let args = plist.as_dictionary().unwrap()["ProgramArguments"].as_array().unwrap();
        assert_eq!(args[0].as_string(), link.to_str());
    }

    let inactive = home.join("brew/Cellar/poo/0.1.25/bin/poo");
    fs::create_dir_all(inactive.parent().unwrap()).unwrap();
    fs::copy(&cellar, &inactive).unwrap();
    install(&inactive, cursor);
    assert_eq!(json(".cursor/mcp.json")["mcpServers"]["poo"]["command"], inactive.to_str().unwrap());
    fs::remove_dir_all(home).unwrap();
}
