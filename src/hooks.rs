//! Opt-in agent hooks: when a coding agent finishes in a linked worktree, clean that
//! worktree's build output (and optionally the worktree once its work landed).

use crate::agent::{read_config, read_json, write_atomic, write_configs};
use crate::clean::{self, CleanOptions};
use crate::config::state_dir;
use crate::model::{ActionKind, RiskLevel};
use crate::ops::Ctx;
use crate::scan::ScanOptions;
use crate::providers::{git, prs::PrCache};
use crate::util::{freed_size, home, now, tilde, which};
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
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
    // Installers have always written a single quoted executable followed by
    // these exact arguments. A user's wrapper can mention the same command.
    let Some(cmd) = h.get("command").and_then(Value::as_str) else { return false };
    let Some((exe, args)) = cmd.rsplit_once(MARK) else { return false };
    let Some(agent) = args.strip_prefix(" --agent ") else { return false };
    if !matches!(agent, "claude" | "codex" | "antigravity" | "agy") {
        return false;
    }
    let Some(exe) = exe.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else { return false };
    let path = Path::new(exe);
    exe == "poo" || (!exe.contains('"') && path.is_absolute() && (path.ends_with("poo") || path.ends_with("poo.exe")))
        || cmd == command(agent)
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

fn has_ours(v: &Value, event: &str) -> bool {
    v.get("hooks").and_then(|h| h.get(event)).and_then(|e| e.as_array()).map_or(false, |entries| {
        entries.iter().any(|e| {
            e.get("hooks").and_then(|h| h.as_array()).map_or(false, |hs| {
                hs.iter().any(is_ours)
            })
        })
    })
}

fn remove_ours(v: &mut Value, event: &str) {
    if let Some(entries) = v.get_mut("hooks").and_then(|h| h.get_mut(event)).and_then(|e| e.as_array_mut()) {
        for e in entries.iter_mut() {
            if let Some(hs) = e.get_mut("hooks").and_then(|h| h.as_array_mut()) {
                hs.retain(|h| !is_ours(h));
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

fn add_ours(v: &mut Value, event: &str, command: String) -> Result<()> {
    if v.get("hooks").is_some_and(|h| !h.is_object()) || v.get("hooks").and_then(|h| h.get(event)).is_some_and(|e| !e.is_array()) {
        return Err(anyhow!("expected a JSON object for hooks and a list for hooks.{event}. Check the existing hook settings"));
    }
    remove_ours(v, event);
    if v.get("hooks").is_none() {
        v["hooks"] = json!({});
    }
    let hooks = v["hooks"].as_object_mut().unwrap();
    let entries = hooks.entry(event.to_string()).or_insert_with(|| json!([]));
    if let Some(arr) = entries.as_array_mut() {
        arr.push(json!({"hooks": [{"type": "command", "command": command, "timeout": 10}]}));
    }
    Ok(())
}

/// Prepare the Codex feature change before writing either file. Preserve comments and
/// verify that the only setting added is features.hooks. Never override an explicit opt-out.
fn codex_feature(path: &Path) -> Result<Option<String>> {
    let text = read_config(path)?;
    let mut config = text.parse::<toml::Table>().map_err(|_| anyhow!("{} is not valid TOML", path.display()))?;
    let manual = || anyhow!("set hooks = true under [features] in {} before installing the Codex hook", path.display());
    let features = config.entry("features").or_insert_with(|| toml::Value::Table(toml::Table::new())).as_table_mut().ok_or_else(manual)?;
    if let Some(enabled) = features.get("hooks") {
        return if enabled.as_bool() == Some(true) { Ok(None) } else { Err(manual()) };
    }
    features.insert("hooks".into(), toml::Value::Boolean(true));
    let mut at = 0;
    let mut header = "[features]\n";
    for line in text.split_inclusive('\n') {
        at += line.len();
        if line.split('#').next().unwrap_or_default().trim() == "[features]" {
            header = "";
            break;
        }
    }
    let sep = if at > 0 && !text[..at].ends_with('\n') { "\n" } else { "" };
    let new = format!("{}{sep}{header}hooks = true\n{}", &text[..at], &text[at..]);
    if new.parse::<toml::Table>().ok().as_ref() != Some(&config) {
        return Err(manual());
    }
    Ok(Some(new))
}

// Current Codex enables hooks by default. An installed handler is still
// removable from the app when the user has left this feature unspecified.
fn codex_hooks_enabled(path: &Path) -> bool {
    let Ok(text) = read_config(path) else { return false };
    let Ok(config) = text.parse::<toml::Table>() else { return false };
    config.get("features").is_none_or(|features| {
        features.as_table().is_some_and(|f| f.get("hooks").is_none_or(|v| v.as_bool() == Some(true)))
    })
}

fn command(agent: &str) -> String {
    let bin = crate::util::poo_command();
    #[cfg(unix)]
    let bin = bin.replace('\\', "\\\\").replace('"', "\\\"").replace('$', "\\$").replace('`', "\\`");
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
            installed: read_json(&ch).is_ok_and(|v| has_ours(&v, "Stop"))
                && codex_hooks_enabled(&codex_dir().join("config.toml")),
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
            add_ours(&mut v, "SessionEnd", command("claude"))?;
            write_atomic(&p, &(serde_json::to_string_pretty(&v)? + "\n"))?;
            Ok(format!("Claude Code: SessionEnd hook in {}", tilde(&p)))
        }
        "codex" => {
            let p = codex_dir().join("hooks.json");
            let mut v = read_json(&p)?;
            add_ours(&mut v, "Stop", command("codex"))?;
            let cfgp = codex_dir().join("config.toml");
            let hooks = serde_json::to_string_pretty(&v)? + "\n";
            if let Some(config) = codex_feature(&cfgp)? {
                write_configs(&[(&p, &hooks), (&cfgp, &config)])?;
            } else {
                write_atomic(&p, &hooks)?;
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
    if !p.try_exists()? && !p.is_symlink() {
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
    crate::util::append_log(&state_dir().join("hooks.log"), line);
}

/// How long a hook waits for another clean to finish before it gives up on its worktree.
const HOOK_WAIT: std::time::Duration = std::time::Duration::from_secs(15 * 60);

fn may_remove_worktree(ctx: &Ctx) -> bool {
    ctx.cfg.hooks.remove_landed_worktrees && ctx.cat.enabled_rules().any(|r| r.provider.as_deref() == Some("git-worktrees"))
}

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
    let mut ctx = Ctx::load()?;
    if !matches!(ctx.cfg.hooks.on_agent_done.as_str(), "landed" | "always") {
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
    let own = wt.as_deref().and_then(Checkout::read);
    if let Some(tree) = &own {
        let pending = Pending { tree: tree.clone(), remove: may_remove_worktree(&ctx), at: now() };
        let done = clean_if_landed(&mut ctx, agent, &pending, false)?;
        if !clean::read_only() {
            if done {
                let _ = std::fs::remove_file(tree.entry());
            } else if let Err(e) = pending.save() {
                log(&format!("{} {}: {}", agent, tilde(&tree.wt), e));
            }
        }
    }
    if !clean::read_only() && matches!(ctx.cfg.hooks.on_agent_done.as_str(), "landed" | "always") {
        recheck_one(&mut ctx, agent, own.as_ref())?;
    }
    Ok(())
}

/// A path can become a completely different checkout while we wait for a merge.
/// Remember the checkout, its registration and the work the agent actually finished.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Checkout {
    wt: PathBuf,
    repo: PathBuf,
    git_dir: PathBuf,
    head: String,
    branch: Option<String>,
    #[cfg(unix)]
    identity: (u64, u64),
}

impl Checkout {
    fn read(path: &Path) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        let wt = std::fs::canonicalize(path).ok()?;
        let dot = wt.join(".git");
        let md = std::fs::symlink_metadata(&dot).ok()?;
        if !md.is_file() {
            return None;
        }
        let git_dir = git::git_dir(&wt)?.canonicalize().ok()?;
        let back = std::fs::read_to_string(git_dir.join("gitdir")).ok()?;
        if git_dir.join(back.trim()).canonicalize().ok()? != dot {
            return None;
        }
        let common = std::fs::read_to_string(git_dir.join("commondir")).ok()?;
        let repo = git::repo_for_common(&git::resolve_common_dir(&git_dir, &common)?)?;
        let (head, branch) = git::checkout_head(&wt)?;
        Some(Self { wt, repo, git_dir, head, branch, #[cfg(unix)] identity: (md.dev(), md.ino()) })
    }

    fn entry(&self) -> PathBuf {
        state_dir().join("hook-worktrees").join(crate::util::short_hash(&self.wt.to_string_lossy()))
    }

    fn unchanged(&self) -> bool {
        Self::read(&self.wt).as_ref() == Some(self)
    }
}

#[derive(Serialize, Deserialize)]
struct Pending {
    tree: Checkout,
    remove: bool,
    at: i64,
}

impl Pending {
    fn save(&self) -> Result<()> {
        let path = self.tree.entry();
        std::fs::create_dir_all(path.parent().unwrap())?;
        crate::util::replace_file(&path, serde_json::to_vec(self)?)?;
        Ok(())
    }
}

/// Rotate one entry per stop, even if its PR is still open. Parallel hooks skip
/// entries already being retried. Never expand a previous hook's removal permission.
fn recheck_one(ctx: &mut Ctx, agent: &str, own: Option<&Checkout>) -> Result<()> {
    let Ok(dir) = std::fs::read_dir(state_dir().join("hook-worktrees")) else { return Ok(()) };
    let skip = own.map(Checkout::entry);
    let mut entries: Vec<_> = dir.flatten().filter_map(|e| {
        if !e.file_type().ok()?.is_file() || e.file_name().to_str()?.len() != 12 || skip.as_ref() == Some(&e.path()) {
            return None;
        }
        Some((e.metadata().ok()?.modified().ok()?, e.path()))
    }).collect();
    entries.sort_unstable();
    for (_, path) in entries {
        let Ok(file) = std::fs::File::open(&path) else { continue };
        if !crate::util::try_lock(&file) {
            continue;
        }
        let Ok(pending) = serde_json::from_reader::<_, Pending>((&file).take(32 * 1024)) else { continue };
        let tree = &pending.tree;
        if tree.entry() != path || !(0..60 * 86400).contains(&now().saturating_sub(pending.at)) {
            let _ = std::fs::remove_file(path);
            continue;
        }
        let _ = file.set_modified(std::time::SystemTime::now());
        if tree.wt.join(".git").try_exists().is_err() {
            continue;
        }
        if !tree.unchanged() || clean_if_landed(ctx, agent, &pending, true)? {
            // A new stop may have replaced this entry during the lookup.
            if std::fs::read(&path).ok() == serde_json::to_vec(&pending).ok() {
                let _ = std::fs::remove_file(path);
            }
        }
        break;
    }
    Ok(())
}

/// True when there is nothing left for this stop to retry.
fn clean_if_landed(ctx: &mut Ctx, agent: &str, pending: &Pending, recheck: bool) -> Result<bool> {
    let tree = &pending.tree;
    let wt = &tree.wt;
    let repo = &tree.repo;
    // A rebase or bisect can temporarily put HEAD on a landed commit.
    // Even the build output may belong to the operation still in progress.
    if let Err(e) = git::check_no_operation(wt) {
        if !recheck {
            log(&format!("{} {}: {}; left alone", agent, tilde(wt), e));
        }
        return Ok(false);
    }
    let remove = pending.remove && may_remove_worktree(ctx);
    let is_landed = |pr_lookup| {
        let prs = PrCache::load(pr_lookup);
        let default = git::default_branch(repo);
        let targets = default.as_ref().map(|d| git::default_targets(repo, d)).unwrap_or_default();
        let (found, _) = prs.landed(repo, &tree.head, default.as_deref(), &targets, tree.branch.as_deref());
        prs.save();
        found.is_some_and(|l| l.complete())
    };
    let always = !recheck && ctx.cfg.hooks.on_agent_done == "always" && agent == "claude";
    if !is_landed(ctx.cfg.scan.pr_lookup) && !always {
        if !recheck {
            log(&format!("{} {}: work not landed yet; left alone", agent, tilde(wt)));
        }
        return Ok(false);
    }
    // Agents often finish together (parallel sessions, a batch of worktrees), and only one
    // clean runs at a time. The next hook may be a long way off, so wait here:
    // this process is detached, and the agent is not waiting on it.
    let noted = std::cell::Cell::new(false);
    let waiting = |h: &crate::schedule::Holder| {
        if !noted.replace(true) {
            log(&format!("{} {}: waiting for {} to finish", agent, tilde(wt), h.describe()));
        }
    };
    let lock = crate::schedule::RunLock::acquire_wait(&format!("hook:{}", agent), HOOK_WAIT, &waiting, &|| false);
    let _lock = match lock {
        Ok(l) => l,
        Err(busy) => {
            log(&format!("{} {}: {}; skipped", agent, tilde(wt), busy.message()));
            return Ok(false);
        }
    };
    // Both the checkout and the user's rules can change during the wait. Honor
    // narrower permissions immediately, including turning hooks off altogether.
    ctx.reload()?;
    if !matches!(ctx.cfg.hooks.on_agent_done.as_str(), "landed" | "always") {
        return Ok(true);
    }
    let remove = remove && may_remove_worktree(ctx);
    if !tree.unchanged() {
        log(&format!("{} {}: new work arrived while waiting; left alone", agent, tilde(wt)));
        return Ok(true);
    }
    let landed = is_landed(ctx.cfg.scan.pr_lookup);
    if !(landed || always && ctx.cfg.hooks.on_agent_done == "always") {
        return Ok(false);
    }
    if recheck && (git::is_dirty(wt) != Some(false)
        || git::last_activity(wt).is_none_or(|t| now().saturating_sub(t) < ctx.cfg.scan.hot_minutes as i64 * 60)
        || crate::procs::try_list().is_none_or(|ps| !crate::procs::presence_inside(&ps, wt).is_empty())) {
        return Ok(false);
    }
    // Not at background priority, though nobody waits on it: it holds the clean lock.
    let report = crate::scan::scan(
        &ctx.cfg,
        &ctx.cat,
        &ScanOptions { roots: Some(vec![wt.clone()]), no_providers: true, roots_only: true, full: false, background: false, on_progress: None },
    );
    let prefix = format!("{}/", wt.to_string_lossy());
    if !tree.unchanged() {
        return Ok(true);
    }
    // An operation can also start during the lock wait or scan without a
    // change of branch or commit.
    if git::check_no_operation(wt).is_err() {
        return Ok(false);
    }
    let items: Vec<_> = report
        .items
        .iter()
        .filter(|i| i.path.starts_with(&prefix) || (i.path == wt.to_string_lossy() && i.action.kind == ActionKind::WorktreeRemove))
        .filter(|i| {
            if i.action.kind == ActionKind::WorktreeRemove {
                remove && landed && i.path == wt.to_string_lossy()
                    && i.meta.get("merged") == Some(&Value::Bool(true)) && i.meta.get("dirty") == Some(&Value::Bool(false))
            } else {
                i.project.as_deref().map(Path::new) == Some(wt) && i.bucket != "other"
                    && i.tier != crate::model::Tier::Protected && !i.report_only
            }
        })
        .cloned()
        .collect();
    let removal_pending = || remove && wt.join(".git").exists();
    if items.is_empty() {
        return Ok(!removal_pending());
    }
    // A Stop can end just one turn in a shared checkout. The immediate
    // exception for recent build output must never force a whole removal.
    let risk = if recheck || (remove && landed) { RiskLevel::Standard } else { RiskLevel::Force };
    let opts = CleanOptions::from_config(&ctx.cfg, risk, false, &format!("hook:{}", agent));
    let res = clean::clean(&items, &ctx.cat, &opts);
    if res.dry_run {
        log(&format!("{} {}: dry run would free {} ({} eligible, {} skipped)", agent, tilde(wt), freed_size(res.freed_bytes, res.frees), res.cleaned, res.skipped));
        return Ok(false);
    }
    if !recheck || res.cleaned > 0 || res.failed > 0 {
        log(&format!("{} {}: freed {} ({} cleaned, {} skipped)", agent, tilde(wt), freed_size(res.freed_bytes, res.frees), res.cleaned, res.skipped));
    }
    if let Some(mut cached) = crate::scan::load_report() {
        crate::ops::forget_cleaned(ctx, &mut cached, &res);
    }
    if ctx.cfg.hooks.notify && res.freed_bytes > 0 {
        let label = wt.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let why = if landed { "its work landed".to_string() } else { "the agent session ended".to_string() };
        crate::schedule::notify("poo", &format!("Freed {} of build output in {} ({}).", freed_size(res.freed_bytes, res.frees), label, why));
    }
    Ok(res.skipped == 0 && res.failed == 0 && !removal_pending())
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
        let exe = if cfg!(windows) { r"C:\Program Files\poo\poo.exe" } else { "/opt/Local Tools/poo" };
        let installed = format!("\"{exe}\" hook agent-done --agent antigravity");
        ag_add_ours(&mut v, "Stop", installed.clone()).unwrap();
        ag_add_ours(&mut v, "Stop", installed).unwrap();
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
