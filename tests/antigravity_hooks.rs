//! Antigravity's hook and agent context as the `poo` binary meets them (#34): installing
//! into a `poo` group someone already uses, a group switched off, hooks written as
//! `--agent agy`, and `ANTIGRAVITY_AGENT` on its own. Each test gets a throwaway HOME, so
//! nothing touches the real ~/.gemini.
#![cfg(unix)]

use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn home(name: &str) -> PathBuf {
    let h = std::env::temp_dir().join(format!("poo-ag-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&h);
    std::fs::create_dir_all(h.join(".gemini/config")).unwrap();
    h
}

/// `poo` in `home`, with none of the variables that make it think an agent is asking.
fn poo(home: &Path, args: &[&str], env: &[(&str, &str)], stdin: &str) -> std::process::Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_poo"));
    c.args(args)
        .env("HOME", home)
        .env("POO_HOME", home.join(".poo"))
        .env("POO_ISOLATED", "1")
        .env("POO_NO_UPDATE_CHECK", "1")
        .env("POO_NO_TELEMETRY", "1");
    for k in ["POO_AGENT", "CLAUDECODE", "CODEX_THREAD_ID", "CODEX_SANDBOX", "ANTIGRAVITY_AGENT", "ANTIGRAVITY_CONVERSATION_ID", "AI_AGENT"] {
        c.env_remove(k);
    }
    for (k, v) in env {
        c.env(k, v);
    }
    let mut child = c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
    child.wait_with_output().unwrap()
}

fn hooks_file(home: &Path) -> PathBuf {
    home.join(".gemini/config/hooks.json")
}

fn installed(home: &Path) -> bool {
    let o = poo(home, &["hooks", "status", "--json"], &[], "");
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    v["targets"].as_array().unwrap().iter().find(|t| t["id"] == "antigravity").unwrap()["installed"].as_bool().unwrap()
}

fn is_poo(h: &Value) -> bool {
    h["command"].as_str().is_some_and(|c| c.contains(" hook agent-done --agent antigravity"))
}

/// #9: the user's own handler in a group named `poo` survives an install, and a second
/// install still leaves one poo handler.
#[test]
fn install_keeps_other_handlers_in_poos_group() {
    let home = home("keep");
    let other = json!({"type": "command", "command": "/usr/local/bin/notify Stop"});
    std::fs::write(hooks_file(&home), json!({"poo": {"Stop": [other.clone()]}}).to_string()).unwrap();
    for _ in 0..2 {
        let o = poo(&home, &["hooks", "install", "agy", "--yes"], &[], "");
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    }
    let v: Value = serde_json::from_str(&std::fs::read_to_string(hooks_file(&home)).unwrap()).unwrap();
    let stop = v["poo"]["Stop"].as_array().unwrap();
    assert!(stop.contains(&other), "the other Stop handler is gone: {}", v);
    assert_eq!(stop.iter().filter(|h| is_poo(h)).count(), 1, "{}", v);
    assert!(installed(&home));
    let _ = std::fs::remove_dir_all(&home);
}

/// #10: install and status agree on a group switched off with `"enabled": false`. A group
/// that held only poo's hook is switched back on; one that also holds handlers poo did not
/// write is refused (enabling it would turn those on too), and the file is left as it was.
#[test]
fn install_into_a_disabled_group_agrees_with_status() {
    let home = home("disabled");
    let ours = json!({"type": "command", "command": "\"/opt/poo\" hook agent-done --agent antigravity", "timeout": 10});
    for before in [json!({"poo": {"enabled": false}}), json!({"poo": {"enabled": false, "Stop": [ours]}})] {
        std::fs::write(hooks_file(&home), before.to_string()).unwrap();
        assert!(!installed(&home));
        let o = poo(&home, &["hooks", "install", "antigravity", "--yes"], &[], "");
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let v: Value = serde_json::from_str(&std::fs::read_to_string(hooks_file(&home)).unwrap()).unwrap();
        assert_ne!(v["poo"]["enabled"], false, "{} -> {}", before, v);
        assert!(installed(&home), "install said Ok but status says not installed: {} -> {}", before, v);
    }

    let before = json!({"poo": {"enabled": false, "Stop": [{"type": "command", "command": "/usr/local/bin/notify Stop"}]}}).to_string();
    std::fs::write(hooks_file(&home), &before).unwrap();
    let o = poo(&home, &["hooks", "install", "antigravity", "--yes", "--text"], &[], "");
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(!o.status.success(), "install into a disabled group with other handlers said Ok");
    assert!(err.contains("switched off"), "{}", err);
    assert_eq!(std::fs::read_to_string(hooks_file(&home)).unwrap(), before, "a refused install changed the file");
    assert!(!installed(&home));
    let _ = std::fs::remove_dir_all(&home);
}

/// #12: `ANTIGRAVITY_AGENT` alone marks an agent asking, so the approval gate applies.
#[test]
fn antigravity_agent_alone_needs_approval() {
    let home = home("gate");
    let o = poo(&home, &["hooks", "install", "antigravity", "--json"], &[("ANTIGRAVITY_AGENT", "1")], "");
    assert_eq!(o.status.code(), Some(5), "stdout: {} stderr: {}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    let e: Value = serde_json::from_slice(&o.stderr).unwrap();
    assert_eq!(e["error"]["kind"], "needs_approval");
    assert!(!hooks_file(&home).exists(), "a gated install wrote the hooks file");
    let _ = std::fs::remove_dir_all(&home);
}

/// #14: hooks written as `--agent agy` answer Antigravity like `--agent antigravity` ones,
/// and leave a session that is not idle alone.
#[test]
fn agy_hook_answers_like_antigravity() {
    let home = home("agy");
    let payload = json!({"fullyIdle": false, "cwd": home.to_string_lossy()}).to_string();
    for agent in ["antigravity", "agy"] {
        let o = poo(&home, &["hook", "agent-done", "--agent", agent], &[], &payload);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let out: Value = serde_json::from_slice(&o.stdout).unwrap_or_else(|_| panic!("--agent {} printed {:?}", agent, String::from_utf8_lossy(&o.stdout)));
        assert_eq!(out, json!({"decision": "stop"}), "--agent {}", agent);
    }
    let _ = std::fs::remove_dir_all(&home);
}
