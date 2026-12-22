//! Registering the MCP server with Claude Code from the app: the app (and launchd) starts poo
//! with only the system folders on PATH, while the native installer puts `claude` in
//! ~/.local/bin. poo finds it there, so it must also run it from there (#35).
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

fn poo(home: &Path, args: &[&str]) -> std::process::Output {
    poo_command(home).args(args).output().unwrap()
}

fn poo_command(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_poo"));
    cmd
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", home)
        .env("POO_HOME", home.join(".poo"))
        .env("POO_NO_UPDATE_CHECK", "1")
        .env("POO_NO_TELEMETRY", "1");
    cmd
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

    // A successful install can mention this exact text in a skill path.
    let skills = home.join(".claude/skills");
    std::fs::rename(skills.join("poo"), skills.join("local: failed: copy")).unwrap();
    let out = poo(&home, &["integration", "install", "claude", "--skill-only", "-y"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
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
fn external_skills_are_current_and_left_alone() {
    use std::fs;
    use std::os::unix::fs::symlink;

    let (home, _) = home_with_claude("external", "exit 0");
    let skills = home.join(".claude/skills");
    let managed = home.join("managed");
    fs::create_dir_all(&managed).unwrap();
    fs::create_dir_all(&skills).unwrap();
    let source = managed.join("SKILL.md");
    let published = include_str!("../skill/poo/SKILL.md");
    fs::write(&source, published).unwrap();
    let alias = skills.join("_poo__skill__poo");
    symlink(&managed, &alias).unwrap();
    let default = skills.join("poo");
    let file = default.join("SKILL.md");
    let check = |path: &Path| {
        let before = fs::read(path).unwrap();
        let out = poo(&home, &["integration", "status", "--json"]);
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let target = v["targets"].as_array().unwrap().iter().find(|t| t["id"] == "claude").unwrap();
        assert_eq!(target["skill_installed"], true);
        assert_eq!(target["skill_current"], true);
        assert_eq!(target["skill_external"], true);
        assert_eq!(target["skill_path"], format!("~/{}", path.strip_prefix(&home).unwrap().display()));
        for args in [
            &["integration", "install", "claude", "--skill-only", "-y"][..],
            &["integration", "uninstall", "claude"],
        ] {
            let out = poo(&home, args);
            assert!(out.status.success());
            assert!(String::from_utf8_lossy(&out.stdout).contains("managed elsewhere"));
            assert_eq!(fs::read(path).unwrap(), before);
        }
    };
    check(&alias.join("SKILL.md"));
    assert!(!default.exists());
    fs::remove_file(&alias).unwrap();
    fs::create_dir(&alias).unwrap();
    let local = alias.join("SKILL.md");
    fs::write(&local, "---\nname: poo # local\n---\n").unwrap();
    assert!(poo(&home, &["integration", "install", "claude", "--skill-only", "-y"]).status.success());
    assert!(!default.exists());
    check(&local);
    fs::write(&local, "\u{feff}---\nname: poo\n---\n").unwrap();
    let second = skills.join("zzz");
    fs::create_dir(&second).unwrap();
    fs::write(second.join("SKILL.md"), published).unwrap();
    check(&local);
    fs::remove_dir_all(second).unwrap();
    fs::remove_dir_all(&alias).unwrap();
    fs::write(&source, ::poo::agent::skill_stub().replace("POO_INTEGRATION_VERSION=", "POO_INTEGRATION_VERSION=0")).unwrap();
    symlink(&managed, &default).unwrap();
    check(&file);

    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/latest.json", server.local_addr().unwrap());
    let manifest = std::thread::spawn(move || {
        use std::io::{BufRead, BufReader, Write};
        let (mut stream, _) = server.accept().unwrap();
        for line in BufReader::new(&stream).lines() {
            if line.unwrap().is_empty() {
                break;
            }
        }
        let body = serde_json::json!({"version": ::poo::VERSION}).to_string();
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}", body.len(), body).unwrap();
    });
    let before = fs::read(&source).unwrap();
    let out = poo_command(&home).env("POO_RELEASES_URL", url).args(["update", "--text"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    manifest.join().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("managed elsewhere; update it with your skill manager or dotfiles"));
    assert_eq!(fs::read(&file).unwrap(), before);
    assert!(default.is_symlink());

    fs::remove_file(&default).unwrap();
    fs::create_dir(&default).unwrap();
    symlink(&source, &file).unwrap();
    check(&file);
    assert!(file.is_symlink());
    fs::remove_file(&file).unwrap();
    fs::write(&file, published).unwrap();
    check(&file);
    fs::write(&file, "---\nname : poo\n---\n").unwrap();
    check(&file);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn skill_only_passes_doctor_and_poo_can_still_refresh_and_remove_its_stub() {
    let (home, _) = home_with_claude("owned", "exit 0");
    let skills = home.join("dotfiles/skills");
    std::fs::create_dir_all(&skills).unwrap();
    std::os::unix::fs::symlink(&skills, home.join(".claude/skills")).unwrap();
    let other = home.join(".claude/skills/other");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("SKILL.md"), "---\nname:poo\n---\nname: poo\n").unwrap();
    let install = || poo(&home, &["integration", "install", "claude", "--skill-only", "-y"]);
    assert!(install().status.success());
    let file = skills.join("poo/SKILL.md");
    let stub = std::fs::read_to_string(&file).unwrap();
    let doctor = || String::from_utf8(poo(&home, &["doctor", "--text"]).stdout).unwrap();
    assert!(doctor().contains("✓ Claude Code: skill current, MCP optional"));
    std::fs::write(&file, stub.replace("POO_INTEGRATION_VERSION=", "POO_INTEGRATION_VERSION=0")).unwrap();
    assert!(doctor().contains("✗ Claude Code: skill outdated"));
    assert!(install().status.success());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), stub);
    assert!(poo(&home, &["integration", "uninstall", "claude"]).status.success());
    assert!(!file.exists());

    let handwritten = "---\nname: poo\n---\n# Notes\n<!-- managed by poo; example -->\n";
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, handwritten).unwrap();
    assert!(poo(&home, &["integration", "uninstall", "claude"]).status.success());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), handwritten);
    let _ = std::fs::remove_dir_all(&home);
}
