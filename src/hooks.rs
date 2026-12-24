//! Opt-in agent hooks: when a coding agent finishes in a linked worktree, clean that
//! worktree's build output (and optionally the worktree once its work landed).

use crate::clean::{self, CleanOptions};
use crate::config::state_dir;
use crate::model::{ActionKind, RiskLevel};
use crate::ops::Ctx;
use crate::scan::ScanOptions;
use crate::util::{bytes, home, now, tilde, which};
use anyhow::{anyhow, Context, Result};
use serde::Serialize;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const MARK: &str = " hook agent-done";

#[derive(Debug, Clone, Serialize)]
pub struct HookTarget {
    pub id: &'static str,
    pub name: &'static str,
    pub detected: bool,
    pub installed: bool,
    pub event: &'static str,
    pub file: String,
}

fn claude_settings() -> PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from).unwrap_or_else(|| home().join(".claude")).join("settings.json")
}

fn codex_dir() -> PathBuf {
    std::env::var_os("CODEX_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".codex"))
}

/// Antigravity's personal hooks file, read by both the App and the CLI (agy).
fn antigravity_hooks() -> PathBuf {
    home().join(".gemini/config/hooks.json")
}

/// The named hook poo owns in Antigravity's hooks.json.
const AG_NAME: &str = "poo";

fn is_ours(h: &Value) -> bool {
    h.get("command").and_then(|c| c.as_str()).is_some_and(|c| c.contains(MARK))
}

/// Antigravity's hooks.json maps hook names to events, and a `Stop` event holds its handlers
/// directly (no matcher). A hook switched off with `"enabled": false` does not count.
fn ag_has_ours(v: &Value, event: &str) -> bool {
    v.as_object().is_some_and(|root| {
        root.values().any(|hook| {
            hook.get("enabled").and_then(|e| e.as_bool()) != Some(false)
                && hook.get(event).and_then(|e| e.as_array()).is_some_and(|hs| hs.iter().any(is_ours))
        })
    })
}

/// Takes poo's handlers out of every named hook (someone may have moved them), and drops
/// poo's own entry once it holds no events. Other hooks are left as they are.
fn ag_remove_ours(v: &mut Value, event: &str) {
    let Some(root) = v.as_object_mut() else { return };
    for hook in root.values_mut() {
        let Some(obj) = hook.as_object_mut() else { continue };
        if let Some(hs) = obj.get_mut(event).and_then(|e| e.as_array_mut()) {
            hs.retain(|h| !is_ours(h));
            if hs.is_empty() {
                obj.remove(event);
            }
        }
    }
    if root.get(AG_NAME).and_then(|h| h.as_object()).is_some_and(|o| o.keys().all(|k| k == "enabled")) {
        root.remove(AG_NAME);
    }
}

/// Adds poo's handler to its named hook, keeping any other handlers there. Checks first and
/// changes nothing when it cannot: a group switched off with `"enabled": false` is switched
/// back on only when poo's hook is all it holds, since enabling it would also turn on
/// handlers poo did not write.
fn ag_add_ours(v: &mut Value, event: &str, command: String) -> Result<()> {
    let root = v.as_object().ok_or_else(|| anyhow!("Antigravity's hooks.json is not a JSON object"))?;
    if let Some(hook) = root.get(AG_NAME) {
        let obj = hook.as_object().ok_or_else(|| anyhow!("Antigravity's hooks.json has a `{}` entry poo did not write; rename it first", AG_NAME))?;
        if obj.get(event).is_some_and(|e| !e.is_array()) {
            return Err(anyhow!("Antigravity's hooks.json has a `{}.{}` that is not a list of handlers; fix or rename it first", AG_NAME, event));
        }
        let only_ours = obj.iter().all(|(k, e)| k == "enabled" || e.as_array().is_some_and(|hs| hs.iter().all(is_ours)));
        if obj.get("enabled").and_then(|e| e.as_bool()) == Some(false) && !only_ours {
            return Err(anyhow!(
                "the `{}` hook in Antigravity's hooks.json is switched off and holds handlers poo did not write; switch it on or move those handlers to another hook, then install again",
                AG_NAME
            ));
        }
    }
    ag_remove_ours(v, event);
    let root = v.as_object_mut().unwrap();
    let hook = root.entry(AG_NAME).or_insert_with(|| json!({})).as_object_mut().unwrap();
    // Only poo's own handlers were left in a switched-off group, and installing is a yes.
    if hook.get("enabled").and_then(|e| e.as_bool()) == Some(false) {
        hook.remove("enabled");
    }
    let handlers = hook.entry(event).or_insert_with(|| json!([]));
    handlers.as_array_mut().unwrap().push(json!({"type": "command", "command": command, "timeout": 10}));
    Ok(())
}

fn read_json(p: &Path) -> Result<Value> {
    match std::fs::read_to_string(p) {
        Ok(t) if !t.trim().is_empty() => serde_json::from_str(&t).with_context(|| format!("{} is not valid JSON", p.display())),
        _ => Ok(json!({})),
    }
}

fn write_atomic(p: &Path, text: &str) -> Result<()> {
    let real = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    std::fs::create_dir_all(real.parent().unwrap())?;
    let tmp = real.with_file_name(format!(".poo-hooks-{}.tmp", std::process::id()));
    std::fs::write(&tmp, text)?;
    if let Ok(md) = std::fs::metadata(&real) {
        let _ = std::fs::set_permissions(&tmp, md.permissions());
    }
    std::fs::rename(tmp, real)?;
    Ok(())
}

fn has_ours(v: &Value, event: &str) -> bool {
    v.get("hooks").and_then(|h| h.get(event)).and_then(|e| e.as_array()).map_or(false, |entries| {
        entries.iter().any(|e| {
            e.get("hooks").and_then(|h| h.as_array()).map_or(false, |hs| {
                hs.iter().any(|h| h.get("command").and_then(|c| c.as_str()).map_or(false, |c| c.contains(MARK)))
            })
        })
    })
}

fn remove_ours(v: &mut Value, event: &str) {
    if let Some(entries) = v.get_mut("hooks").and_then(|h| h.get_mut(event)).and_then(|e| e.as_array_mut()) {
        for e in entries.iter_mut() {
            if let Some(hs) = e.get_mut("hooks").and_then(|h| h.as_array_mut()) {
                hs.retain(|h| !h.get("command").and_then(|c| c.as_str()).map_or(false, |c| c.contains(MARK)));
            }
        }
        entries.retain(|e| e.get("hooks").and_then(|h| h.as_array()).map_or(true, |hs| !hs.is_empty()));
    }
    // Leave no empty event arrays behind.
    if let Some(h) = v.get_mut("hooks").and_then(|h| h.as_object_mut()) {
        if h.get(event).and_then(|e| e.as_array()).map_or(false, |a| a.is_empty()) {
            h.remove(event);
        }
    }
}

fn add_ours(v: &mut Value, event: &str, command: String) {
    remove_ours(v, event);
    if !v.get("hooks").map_or(false, |h| h.is_object()) {
        v["hooks"] = json!({});
    }
    let hooks = v["hooks"].as_object_mut().unwrap();
    let entries = hooks.entry(event.to_string()).or_insert_with(|| json!([]));
    if let Some(arr) = entries.as_array_mut() {
        arr.push(json!({"hooks": [{"type": "command", "command": command, "timeout": 10}]}));
    }
}

fn command(agent: &str) -> String {
    let bin = std::env::current_exe()
        .ok()
        .and_then(|p| std::fs::canonicalize(p).ok())
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|| "poo".into());
    format!("\"{}\"{} --agent {}", bin, MARK, agent)
}

pub fn status() -> Vec<HookTarget> {
    let cs = claude_settings();
    let ch = codex_dir().join("hooks.json");
    vec![
        HookTarget {
            id: "claude",
            name: "Claude Code",
            detected: cs.parent().map_or(false, |p| p.is_dir()) || which("claude").is_some(),
            installed: read_json(&cs).map_or(false, |v| has_ours(&v, "SessionEnd")),
            event: "SessionEnd",
            file: tilde(&cs),
        },
        HookTarget {
            id: "codex",
            name: "Codex",
            detected: codex_dir().is_dir() || which("codex").is_some(),
            installed: read_json(&ch).map_or(false, |v| has_ours(&v, "Stop")),
            event: "Stop",
            file: tilde(&ch),
        },
        HookTarget {
            id: "antigravity",
            name: "Antigravity",
            detected: ["config", "antigravity", "antigravity-cli"].iter().any(|d| home().join(".gemini").join(d).is_dir()) || which("agy").is_some(),
            installed: read_json(&antigravity_hooks()).is_ok_and(|v| ag_has_ours(&v, "Stop")),
            event: "Stop",
            file: tilde(&antigravity_hooks()),
        },
    ]
}

pub fn install(id: &str) -> Result<String> {
    if crate::clean::read_only() {
        return Ok(format!("POO_READ_ONLY set: would install the {} hook; nothing was written", id));
    }
    match crate::agent::canonical_id(id) {
        "claude" => {
            let p = claude_settings();
            let mut v = read_json(&p)?;
            add_ours(&mut v, "SessionEnd", command("claude"));
            write_atomic(&p, &(serde_json::to_string_pretty(&v)? + "\n"))?;
            Ok(format!("Claude Code: SessionEnd hook in {}", tilde(&p)))
        }
        "codex" => {
            let p = codex_dir().join("hooks.json");
            let mut v = read_json(&p)?;
            add_ours(&mut v, "Stop", command("codex"));
            write_atomic(&p, &(serde_json::to_string_pretty(&v)? + "\n"))?;
            // Codex runs hooks only with the feature on.
            let cfgp = codex_dir().join("config.toml");
            let text = std::fs::read_to_string(&cfgp).unwrap_or_default();
            if !text.lines().any(|l| l.trim_start().starts_with("hooks") && l.contains("true")) {
                let new = if let Some(i) = text.find("[features]") {
                    let insert_at = i + "[features]".len();
                    format!("{}\nhooks = true{}", &text[..insert_at], &text[insert_at..])
                } else {
                    format!("{}{}[features]\nhooks = true\n", text, if text.is_empty() || text.ends_with('\n') { "" } else { "\n" })
                };
                write_atomic(&cfgp, &new)?;
            }
            Ok(format!("Codex: Stop hook in {} (features.hooks on in config.toml)", tilde(&p)))
        }
        "antigravity" => {
            let p = antigravity_hooks();
            let mut v = read_json(&p)?;
            ag_add_ours(&mut v, "Stop", command("antigravity"))?;
            write_atomic(&p, &(serde_json::to_string_pretty(&v)? + "\n"))?;
            Ok(format!("Antigravity: Stop hook in {} (App and CLI)", tilde(&p)))
        }
        _ => Err(anyhow!("unknown agent `{}` (claude, codex, antigravity)", id)),
    }
}

pub fn uninstall(id: &str) -> Result<String> {
    if crate::clean::read_only() {
        return Ok(format!("POO_READ_ONLY set: would remove the {} hook; nothing was written", id));
    }
    let id = crate::agent::canonical_id(id);
    let (p, event) = match id {
        "claude" => (claude_settings(), "SessionEnd"),
        "codex" => (codex_dir().join("hooks.json"), "Stop"),
        "antigravity" => (antigravity_hooks(), "Stop"),
        _ => return Err(anyhow!("unknown agent `{}`", id)),
    };
    if !p.exists() {
        return Ok(format!("{}: nothing installed", id));
    }
    let mut v = read_json(&p)?;
    if id == "antigravity" {
        ag_remove_ours(&mut v, event);
    } else {
        remove_ours(&mut v, event);
    }
    write_atomic(&p, &(serde_json::to_string_pretty(&v)? + "\n"))?;
    Ok(format!("{}: removed poo's {} hook from {}", id, event, tilde(&p)))
}

fn log(line: &str) {
    let p = state_dir().join("hooks.log");
    let _ = std::fs::create_dir_all(state_dir());
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
        let _ = writeln!(f, "{} {}", crate::util::iso8601(now()), line);
    }
}

/// How long a hook waits for another clean to finish before leaving the worktree for a later hook.
const HOOK_WAIT: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// Called by the agent. Returns at once; the work happens in a detached poo.
pub fn agent_done(agent: &str, cwd: Option<String>, detached: bool) -> Result<()> {
    // Hooks written as `--agent agy` (the id from #20) get the same handling as `antigravity`.
    let agent = crate::agent::canonical_id(agent);
    if !detached {
        let mut input = String::new();
        let _ = std::io::stdin().read_to_string(&mut input);
        let payload: Value = serde_json::from_str(&input).unwrap_or(json!({}));
        if agent == "antigravity" {
            // Antigravity reads a JSON answer from a Stop hook; anything but "continue" lets
            // the agent stop. Answer first, so no path below can leave it waiting.
            println!("{}", json!({"decision": "stop"}));
            let _ = std::io::stdout().flush();
            // Background commands still running: the agent is not done in this checkout.
            if payload.get("fullyIdle").and_then(|v| v.as_bool()) == Some(false) {
                return Ok(());
            }
        }
        let dir = cwd
            .or_else(|| payload.get("cwd").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(String::from))
            // Antigravity leaves cwd empty without a workspace; its first workspace folder then.
            .or_else(|| payload.get("workspacePaths").and_then(|v| v.get(0)).and_then(|v| v.as_str()).map(String::from))
            .unwrap_or_default();
        if dir.is_empty() {
            return Ok(());
        }
        let exe = std::env::current_exe()?;
        std::process::Command::new(exe)
            .args(["hook", "agent-done", "--agent", agent, "--cwd", &dir, "--detached"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        return Ok(());
    }
    let ctx = Ctx::load()?;
    if ctx.cfg.hooks.on_agent_done == "off" {
        return Ok(());
    }
    let cwd = PathBuf::from(cwd.unwrap_or_default());
    // Innermost checkout; only linked worktrees (a .git file), never a main checkout.
    let mut wt = None;
    let mut cur = Some(cwd.as_path());
    while let Some(d) = cur {
        let g = d.join(".git");
        if g.is_file() {
            wt = Some(d.to_path_buf());
            break;
        }
        if g.is_dir() {
            break;
        }
        cur = d.parent();
    }
    let own = wt.map(|wt| std::fs::canonicalize(&wt).unwrap_or(wt));
    if let Some(wt) = &own {
        let saved = clean_if_landed(&ctx, agent, wt, false).and_then(|forget| {
            if clean::read_only() {
                return Ok(());
            }
            if !forget {
                return write_atomic(&entry(wt), &wt.to_string_lossy());
            }
            let _ = std::fs::remove_file(entry(wt));
            Ok(())
        });
        if let Err(e) = saved {
            log(&format!("{} {}: {}", agent, tilde(wt), e));
        }
    }
    if !clean::read_only() {
        recheck_one(&ctx, agent, own.as_deref());
    }
    Ok(())
}

fn entry(wt: &Path) -> PathBuf {
    state_dir().join("hook-worktrees").join(crate::util::short_hash(&wt.to_string_lossy()))
}

fn recheck_one(ctx: &Ctx, agent: &str, own: Option<&Path>) {
    let Ok(dir) = std::fs::read_dir(state_dir().join("hook-worktrees")) else { return };
    let skip = own.map(entry);
    let mut pending: Vec<_> = dir.flatten().filter_map(|e| {
        if e.file_name().to_string_lossy().starts_with('.') || skip.as_ref() == Some(&e.path()) {
            return None;
        }
        Some((e.metadata().ok()?.modified().ok()?, e.path()))
    }).collect();
    pending.sort_unstable();
    for (_, path) in pending {
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        let wt = Path::new(&text);
        match std::fs::metadata(wt.join(".git")) {
            Ok(md) if md.is_file() && !crate::providers::git::git_dir(wt)
                .is_some_and(|g| g.is_dir() && !g.join("commondir").exists()) => {}
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => continue,
            _ => {
                let _ = std::fs::remove_file(path);
                continue;
            }
        }
        // Move it to the back before trying, even if the clean fails.
        let _ = std::fs::File::open(&path).and_then(|f| f.set_modified(std::time::SystemTime::now()));
        match clean_if_landed(ctx, agent, wt, true) {
            Ok(true) => { let _ = std::fs::remove_file(path); }
            Ok(false) => {}
            Err(e) => log(&format!("{} {}: {}", agent, tilde(wt), e)),
        }
        break;
    }
}

fn clean_if_landed(ctx: &Ctx, agent: &str, wt: &Path, recheck: bool) -> Result<bool> {
    let wt = wt.to_path_buf();
    let repo = crate::providers::git::git_dir(&wt)
        .and_then(|gd| std::fs::read_to_string(gd.join("commondir")).ok().map(|c| {
            let c = PathBuf::from(c.trim());
            if c.is_absolute() { c } else { gd.join(c) }
        }))
        .and_then(|c| std::fs::canonicalize(c).ok())
        .and_then(|c| c.parent().map(|p| p.to_path_buf()))
        .ok_or_else(|| anyhow!("could not find the repository of {}", wt.display()))?;
    let default = crate::providers::git::default_branch(&repo).unwrap_or_else(|| "main".into());
    // The worktree's HEAD: `HEAD` in the main checkout is that checkout's branch, usually
    // the default branch itself, which is always landed.
    let is_landed = || {
        let head = crate::providers::git::git(&wt, &["rev-parse", "HEAD"], 5).unwrap_or_default();
        !head.trim().is_empty() && crate::providers::git::is_merged(&repo, head.trim(), &default)
    };
    // Codex fires Stop after every turn, so only landed work is cleaned for it.
    let allowed = |landed: bool| landed || (!recheck && ctx.cfg.hooks.on_agent_done == "always" && agent == "claude");
    if !allowed(is_landed()) {
        if !recheck {
            log(&format!("{} {}: work not landed yet; left alone", agent, tilde(&wt)));
        }
        return Ok(false);
    }
    // Agents often finish together (parallel sessions, a batch of worktrees), and only one
    // clean runs at a time. The next hook may be a long way off, so wait here:
    // this process is detached, and the agent is not waiting on it.
    let noted = std::cell::Cell::new(false);
    let waiting = |h: &crate::schedule::Holder| {
        if !noted.replace(true) {
            log(&format!("{} {}: waiting for {} to finish", agent, tilde(&wt), h.describe()));
        }
    };
    let lock = crate::schedule::RunLock::acquire_wait(&format!("hook:{}", agent), HOOK_WAIT, &waiting, &|| false);
    let _lock = match lock {
        Ok(l) => l,
        Err(busy) => {
            log(&format!("{} {}: {}; skipped", agent, tilde(&wt), busy.message()));
            return Ok(false);
        }
    };
    // The wait can be long enough for a new session to start in this worktree and commit
    // work that has not landed, so decide again now that nothing else is cleaning.
    let landed = is_landed();
    if !allowed(landed) {
        log(&format!("{} {}: new work arrived while waiting; left alone", agent, tilde(&wt)));
        return Ok(false);
    }
    // Not at background priority, though nobody waits on it: it holds the clean lock.
    let report = crate::scan::scan(
        &ctx.cfg,
        &ctx.cat,
        &ScanOptions { roots: Some(vec![wt.clone()]), no_providers: true, roots_only: true, full: false, background: false, on_progress: None },
    );
    let prefix = format!("{}/", wt.to_string_lossy());
    let artifacts: Vec<PathBuf> = report.items.iter().filter(|i| i.path.starts_with(&prefix)).map(|i| PathBuf::from(&i.path)).collect();
    if recheck && crate::providers::git::dirty_state(&wt, &artifacts).map_or(true, |d| d.is_dirty()) {
        return Ok(false);
    }
    let items: Vec<_> = report
        .items
        .iter()
        .filter(|i| i.path.starts_with(&prefix) || (i.path == wt.to_string_lossy() && i.action.kind == ActionKind::WorktreeRemove))
        .filter(|i| {
            if i.action.kind == ActionKind::WorktreeRemove {
                ctx.cfg.hooks.remove_landed_worktrees && landed && !i.risks.iter().any(|r| r.tag == "dirty")
            } else {
                i.bucket != "other" && i.tier != crate::model::Tier::Protected
            }
        })
        .cloned()
        .collect();
    let removal_pending = || ctx.cfg.hooks.remove_landed_worktrees && wt.join(".git").exists();
    if items.is_empty() {
        return Ok(!removal_pending());
    }
    // Another worktree may still be in use.
    let risk = if recheck { RiskLevel::Standard } else { RiskLevel::Force };
    let opts = CleanOptions::from_config(&ctx.cfg, risk, false, &format!("hook:{}", agent));
    let res = clean::clean(&items, &ctx.cat, &opts);
    let label = wt.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    if !recheck || res.cleaned > 0 || res.failed > 0 {
        log(&format!("{} {}: freed {} ({} cleaned, {} skipped)", agent, tilde(&wt), bytes(res.freed_bytes), res.cleaned, res.skipped));
    }
    if let Some(mut cached) = crate::scan::load_report() {
        crate::ops::forget_cleaned(&ctx, &mut cached, &res);
    }
    if ctx.cfg.hooks.notify && res.freed_bytes > 0 {
        let why = if landed { format!("its work is in {}", default.trim_start_matches("origin/")) } else { "the agent session ended".to_string() };
        crate::schedule::notify("poo", &format!("Freed {} of build output in {} ({}).", bytes(res.freed_bytes), label, why));
    }
    Ok(!res.dry_run && res.skipped == 0 && res.failed == 0 && !removal_pending())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn antigravity_hook_sits_beside_other_hooks() {
        let mut v = json!({
            "notify": {"Stop": [{"type": "command", "command": "/usr/local/bin/notify Stop"}]},
            "lint": {"PostToolUse": [{"matcher": "run_command", "hooks": [{"command": "./lint.sh"}]}]}
        });
        assert!(!ag_has_ours(&v, "Stop"));
        ag_add_ours(&mut v, "Stop", "\"/opt/poo\" hook agent-done --agent antigravity".into()).unwrap();
        ag_add_ours(&mut v, "Stop", "\"/opt/poo\" hook agent-done --agent antigravity".into()).unwrap();
        assert!(ag_has_ours(&v, "Stop"));
        assert_eq!(v["poo"]["Stop"].as_array().unwrap().len(), 1, "installing twice keeps one handler");
        // Switched off in Antigravity: not installed as far as status goes.
        v["poo"]["enabled"] = false.into();
        assert!(!ag_has_ours(&v, "Stop"));
        ag_remove_ours(&mut v, "Stop");
        assert!(v.get("poo").is_none(), "poo's entry goes once empty");
        assert_eq!(v["notify"]["Stop"].as_array().unwrap().len(), 1);
        assert_eq!(v["lint"]["PostToolUse"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn antigravity_hook_refuses_a_poo_entry_it_did_not_write() {
        let mut v = json!({"poo": "something else"});
        assert!(ag_add_ours(&mut v, "Stop", "x hook agent-done".into()).is_err());
        assert_eq!(v["poo"], "something else");
        let mut v = json!({"poo": {"Stop": "not a list"}});
        assert!(ag_add_ours(&mut v, "Stop", "x hook agent-done".into()).is_err());
        assert_eq!(v["poo"]["Stop"], "not a list");
        let mut arr = json!([1, 2]);
        assert!(ag_add_ours(&mut arr, "Stop", "x hook agent-done".into()).is_err());
    }
}
