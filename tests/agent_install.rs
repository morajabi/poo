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
    poo_at(home, Path::new(env!("CARGO_BIN_EXE_poo")))
}

fn poo_at(home: &Path, exe: &Path) -> Command {
    let mut cmd = Command::new(exe);
    cmd
        .env_clear()
        .env("PATH", format!("{}/stubs:/usr/bin:/bin:/usr/sbin:/sbin", home.display()))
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
    // doctor checks the scheduler, which must never query the host manager.
    std::fs::create_dir(home.join("stubs")).unwrap();
    for tool in ["launchctl", "systemctl"] {
        let stub = home.join("stubs").join(tool);
        std::fs::write(&stub, "#!/bin/sh\nexit 3\n").unwrap();
        std::fs::set_permissions(stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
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
    fs::write(&file, "---\nname: poo\n---\n<!-- managed by poo; example -->\n").unwrap();
    check(&file);
    fs::remove_file(&file).unwrap();
    fs::hard_link(&source, &file).unwrap();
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

#[test]
fn homebrew_installs_save_the_prefix_link_only_for_the_active_version() {
    use std::fs;

    let (home, bin) = home_with_claude("homebrew", "exit 0");
    fs::create_dir(home.join(".cursor")).unwrap();
    let launchctl = bin.join("launchctl");
    fs::write(&launchctl, "#!/bin/sh\ntest \"$1\" = bootstrap\n").unwrap();
    fs::set_permissions(&launchctl, fs::Permissions::from_mode(0o755)).unwrap();

    let cellar = home.join("brew/Cellar/poo/0.1.26/bin/poo");
    let link = home.join("brew/bin/poo");
    fs::create_dir_all(cellar.parent().unwrap()).unwrap();
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    fs::copy(env!("CARGO_BIN_EXE_poo"), &cellar).unwrap();
    std::os::unix::fs::symlink("../Cellar/poo/0.1.26/bin/poo", &link).unwrap();

    let path = format!("{}:/usr/bin:/bin", bin.display());
    let install = |exe: &Path, args: &[&str]| {
        let out = poo_at(&home, exe).env("PATH", &path).args(args).output().unwrap();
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

    let codex = &["integration", "install", "codex", "--mcp-only", "--yes"];
    let config = home.join(".codex/config.toml");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(&config, "# My custom settings\n[features]\nhooks = true\n").unwrap();
    install(&inactive, codex);
    let before = fs::read_to_string(&config).unwrap();
    assert!(before.contains(inactive.to_str().unwrap()));
    fs::remove_file(&inactive).unwrap();
    install(&link, codex);
    let after = before.replace(inactive.to_str().unwrap(), link.to_str().unwrap());
    assert_eq!(fs::read_to_string(&config).unwrap(), after);
    install(&link, codex);
    assert_eq!(fs::read_to_string(&config).unwrap(), after);
    let manual = before.replace("# managed by poo", "# custom");
    fs::write(&config, &manual).unwrap();
    install(&link, codex);
    assert_eq!(fs::read_to_string(&config).unwrap(), manual);
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn an_unrecognized_skill_or_broken_link_is_not_a_free_slot() {
    use std::fs;
    use std::os::unix::fs::symlink;
    let (home, _) = home_with_claude("occupied", "exit 0");
    let dir = home.join(".claude/skills/poo");
    let file = dir.join("SKILL.md");
    let install = || poo(&home, &["integration", "install", "claude", "--skill-only", "-y"]);
    fs::create_dir_all(&dir).unwrap();
    let content = "---\nname: personal\n---\nname: poo\n";
    fs::write(&file, content).unwrap();
    assert!(!install().status.success());
    assert_eq!(fs::read_to_string(&file).unwrap(), content);
    fs::remove_file(&file).unwrap();
    symlink("missing.md", &file).unwrap();
    assert!(!install().status.success());
    assert!(file.is_symlink());
    fs::remove_file(&file).unwrap();
    fs::remove_dir(&dir).unwrap();
    let external = home.join("managed");
    fs::create_dir(&external).unwrap();
    symlink(&external, &dir).unwrap();
    assert!(!install().status.success());
    assert!(!file.exists());
    fs::remove_dir_all(&home).unwrap();
}

#[test]
fn an_unreadable_config_or_wrong_shape_is_not_an_empty_config() {
    use std::fs;
    use std::os::unix::fs::symlink;
    let (home, _) = home_with_claude("unreadable", "exit 0");
    for (name, args, wrong) in [
        (".cursor/mcp.json", &["integration", "install", "cursor", "--mcp-only", "-y"][..], r#"{"mcpServers":[]}"#),
        (".claude/settings.json", &["hooks", "install", "claude", "-y"], r#"{"hooks":{"SessionEnd":{}}}"#),
        (".codex/hooks.json", &["hooks", "install", "codex", "-y"], r#"{"hooks":"custom"}"#),
    ] {
        let path = home.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        for bytes in [b"\xffsecret".as_slice(), b"[]", wrong.as_bytes()] {
            fs::write(&path, bytes).unwrap();
            let out = poo(&home, args);
            assert!(!out.status.success(), "replaced {name}: {out:?}");
            assert!(!String::from_utf8_lossy(&out.stderr).contains("panicked"), "{out:?}");
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
        fs::write(&path, b"\xffsecret").unwrap();
        assert!(!poo(&home, &[args[0], "uninstall", args[2]]).status.success());
        assert_eq!(fs::read(&path).unwrap(), b"\xffsecret");
        fs::remove_file(&path).unwrap();
        symlink("missing", &path).unwrap();
        assert!(!poo(&home, args).status.success());
        assert_eq!(fs::read_link(path).unwrap(), Path::new("missing"));
    }
    assert!(!home.join(".codex/config.toml").exists());
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn codex_hook_preserves_settings_and_respects_an_explicit_opt_out() {
    use std::fs;
    let (home, _) = home_with_claude("codex-hook", "exit 0");
    let dir = home.join(".codex");
    let config = dir.join("config.toml");
    let hooks = dir.join("hooks.json");
    fs::create_dir_all(&dir).unwrap();
    let original = r#"{"hooks":{"Stop":[{"hooks":[{"command":"echo mine"}]}]}}"#;
    fs::write(&hooks, original).unwrap();
    let install = || poo(&home, &["hooks", "install", "codex", "-y"]);
    for before in [
        b"[features]\nhooks = false # my preference\n".as_slice(),
        b"[features\n",
        b"\xffsecret",
        b"features = { custom = true }\n",
    ] {
        fs::write(&config, before).unwrap();
        let out = install();
        assert!(!out.status.success(), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("config.toml"), "{out:?}");
        assert_eq!(fs::read(&config).unwrap(), before);
        assert_eq!(fs::read_to_string(&hooks).unwrap(), original);
    }
    let header = "# [features] is mentioned here\n[features] # keep this\n";
    let suffix = "hooks_extra = true\n[other]\nhooks = false\n";
    fs::write(&config, format!("{header}{suffix}")).unwrap();
    fs::hard_link(&config, dir.join("second")).unwrap();
    assert!(!install().status.success());
    assert_eq!(fs::read_to_string(&hooks).unwrap(), original);
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 3);
    fs::remove_file(dir.join("second")).unwrap();
    for _ in 0..2 {
        let out = install();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(fs::read_to_string(&config).unwrap(), format!("{header}hooks = true\n{suffix}"));
        let saved = fs::read_to_string(&hooks).unwrap();
        assert!(saved.contains("echo mine"));
        assert_eq!(saved.matches("hook agent-done").count(), 1);
    }
    fs::write(&config, "# [features] appears only in this comment").unwrap();
    assert!(install().status.success());
    assert_eq!(fs::read_to_string(&config).unwrap(), "# [features] appears only in this comment\n[features]\nhooks = true\n");
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn valid_linked_agent_settings_keep_the_link_and_private_mode() {
    use std::fs;
    use std::os::unix::fs::symlink;
    let (home, _) = home_with_claude("config-link", "exit 0");
    let file = home.join("dotfile");
    let link = home.join(".claude/settings.json");
    fs::write(&file, r#"{"keep":"value"}"#).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    symlink(&file, &link).unwrap();
    assert!(poo(&home, &["hooks", "install", "claude", "-y"]).status.success());
    assert_eq!(fs::read_link(&link).unwrap(), file);
    let settings = fs::read_to_string(&file).unwrap();
    assert!(settings.contains("hook agent-done") && settings.contains("value"));
    assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    fs::hard_link(&file, home.join("second")).unwrap();
    assert!(!poo(&home, &["hooks", "uninstall", "claude"]).status.success());
    assert_eq!(fs::read_to_string(&file).unwrap(), settings);
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn codex_defaults_to_enabled_and_keeps_user_commands_mentioning_the_hook() {
    use std::fs;
    let (home, _) = home_with_claude("codex-default", "exit 0");
    let dir = home.join(".codex");
    fs::create_dir(&dir).unwrap();
    let hooks = dir.join("hooks.json");
    let config = dir.join("config.toml");
    let custom = serde_json::json!([
        {"command": "echo 'poo hook agent-done --agent codex'"},
        {"command": "\"/usr/bin/notify\" && \"/opt/bin/poo\" hook agent-done --agent codex"},
        {"command": "\"/opt/bin/poo\" hook agent-done --agent codex | tee session.log"}
    ]);
    fs::write(&hooks, serde_json::json!({"hooks":{"Stop":[{"hooks":custom}]}}).to_string()).unwrap();
    let installed = || {
        let out = poo(&home, &["hooks", "status", "--json"]);
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        v["targets"].as_array().unwrap().iter().find(|t| t["id"] == "codex").unwrap()["installed"].as_bool().unwrap()
    };
    assert!(!installed());
    assert!(poo(&home, &["hooks", "install", "codex", "-y"]).status.success());
    assert!(installed());
    fs::remove_file(&config).unwrap();
    assert!(installed());
    fs::write(&config, "[features]\nhooks = false\n").unwrap();
    assert!(!installed());
    assert!(poo(&home, &["hooks", "uninstall", "codex"]).status.success());
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(hooks).unwrap()).unwrap();
    assert_eq!(saved["hooks"]["Stop"], serde_json::json!([{"hooks":custom}]));
    fs::remove_dir_all(home).unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn codex_rolls_back_hooks_if_the_config_rename_fails() {
    use std::fs;
    let (home, _) = home_with_claude("codex-rollback", "exit 0");
    let dir = home.join(".codex");
    fs::create_dir(&dir).unwrap();
    let config = dir.join("config.toml");
    let hooks = dir.join("hooks.json");
    fs::write(&config, "[features]\n").unwrap();
    let original = r#"{"hooks":{"Stop":[{"hooks":[{"command":"echo mine"}]}]}}"#;
    // Both temporary files can be created, but the second rename is denied.
    for existing in [false, true] {
        if existing {
            fs::write(&hooks, original).unwrap();
        }
        let flag = |name| assert!(Command::new("/usr/bin/chflags").arg(name).arg(&config).status().unwrap().success());
        flag("uchg");
        let out = poo(&home, &["hooks", "install", "codex", "-y"]);
        flag("nouchg");
        assert!(!out.status.success());
        assert_eq!(fs::read_to_string(&config).unwrap(), "[features]\n");
        assert_eq!(fs::read_to_string(&hooks).ok().as_deref(), existing.then_some(original));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), if existing { 2 } else { 1 });
    }
    fs::remove_dir_all(home).unwrap();
}
