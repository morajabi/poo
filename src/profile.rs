//! Preview and apply portable configuration without starting the scheduler.
use crate::{
    agent,
    catalog::Catalog,
    config::{self, Config, Schedule},
    hooks, ops, schedule, util,
};
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};
use toml::Value;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    #[serde(rename = "version")]
    _version: u32,
    #[serde(default)]
    integrations: Vec<String>,
    #[serde(default)]
    agent_hooks: Vec<String>,
    #[serde(default)]
    config: toml::Table,
}

pub fn load(path: &Path, overrides: &[String]) -> Result<Profile> {
    let text = std::fs::read_to_string(path).context("reading profile")?;
    let mut value: Value = text.parse::<Value>().map_err(|e| {
        let line = e
            .span()
            .map(|s| {
                text[..s.start.min(text.len())]
                    .bytes()
                    .filter(|b| *b == b'\n')
                    .count()
                    + 1
            })
            .unwrap_or(1);
        anyhow!("invalid profile TOML at line {}", line)
    })?;
    let table = value
        .as_table_mut()
        .ok_or_else(|| anyhow!("profile must be a table"))?;
    match table.get("version").and_then(Value::as_integer) {
        Some(1) => {}
        Some(_) => bail!("profile was made for a newer poo (unsupported version)"),
        None => bail!("profile version must be 1"),
    }
    let mut vars: BTreeMap<String, String> = table
        .get("vars")
        .cloned()
        .unwrap_or(Value::Table(Default::default()))
        .try_into()
        .map_err(|_| anyhow!("invalid vars section"))?;
    for entry in overrides {
        let (k, v) = entry
            .split_once('=')
            .filter(|(k, _)| !k.is_empty())
            .ok_or_else(|| anyhow!("--var needs name=value"))?;
        vars.insert(k.into(), v.into());
    }
    // Defaults are bindings, not profile fields to expand recursively.
    table.remove("vars");
    substitute(&mut value, &vars)?;
    let p: Profile = value.try_into().map_err(|_| anyhow!("invalid profile fields"))?;
    for section in ["setup", "telemetry", "updates", "menubar", "app", "hints"] {
        if p.config.contains_key(section) {
            bail!("config.{} is machine-specific and cannot be in a profile", section);
        }
    }
    Ok(p)
}

fn substitute(v: &mut Value, vars: &BTreeMap<String, String>) -> Result<()> {
    match v {
        Value::String(s) => {
            let mut result = String::new();
            let mut rest = s.as_str();
            while let Some(i) = rest.find("${") {
                if i > 0 && rest.as_bytes()[i - 1] == b'$' {
                    result.push_str(&rest[..i - 1]);
                    result.push_str("${");
                    rest = &rest[i + 2..];
                    continue;
                }
                result.push_str(&rest[..i]);
                let tail = &rest[i + 2..];
                let end = tail
                    .find('}')
                    .ok_or_else(|| anyhow!("unterminated variable"))?;
                let key = &tail[..end];
                result.push_str(
                    vars.get(key)
                        .ok_or_else(|| anyhow!("unresolved variable: {}", key))?,
                );
                rest = &tail[end + 1..];
            }
            result.push_str(rest);
            *s = result;
        }
        Value::Array(a) => {
            for x in a {
                substitute(x, vars)?;
            }
        }
        Value::Table(t) => {
            let old = std::mem::take(t);
            for (key, mut x) in old {
                let mut expanded = Value::String(key);
                substitute(&mut expanded, vars)?;
                substitute(&mut x, vars)?;
                if t.insert(expanded.as_str().unwrap().to_owned(), x).is_some() {
                    bail!("duplicate key after variable expansion");
                }
            }
        }
        _ => {}
    }
    Ok(())
}

#[derive(Serialize)]
pub struct Change {
    pub key: String,
    pub action: String,
    pub old: Option<Value>,
    pub new: Value,
}
#[derive(Serialize)]
pub struct Plan {
    pub changes: Vec<Change>,
    pub missing: Vec<String>,
    pub left_alone: Vec<String>,
    pub scheduler: String,
    pub undo: Vec<String>,
    #[serde(skip)]
    pub config: Config,
    #[serde(skip)]
    steps: Vec<Step>,
    #[serde(skip)]
    config_before: Option<Vec<u8>>,
}
#[derive(Clone)]
struct Step {
    id: String,
    kind: &'static str,
    path: Option<String>,
    existing_hook: bool,
}

fn merge(base: &mut Value, patch: Value) {
    match (base, patch) {
        (Value::Table(a), Value::Table(b)) => {
            for (k, v) in b {
                if let Some(x) = a.get_mut(&k) {
                    merge(x, v);
                } else {
                    a.insert(k, v);
                }
            }
        }
        (Value::Array(a), Value::Array(b)) => {
            for item in b {
                if let Some(id) = item.get("id").and_then(Value::as_str) {
                    if let Some(existing) = a.iter_mut().find(|x| x.get("id").and_then(Value::as_str) == Some(id)) {
                        *existing = item;
                    } else {
                        a.push(item);
                    }
                } else if !a.contains(&item) {
                    a.push(item);
                }
            }
        }
        (a, b) => *a = b,
    }
}
fn diffs(old: Option<&Value>, new: &Value, explicit: Option<&Value>, key: &[String], out: &mut Vec<Change>) {
    if old == Some(new) { return; }
    if let Value::Table(table) = new {
        if !table.is_empty() {
            for (k, v) in table {
                diffs(old.and_then(|x| x.get(k)), v, explicit.and_then(|x| x.get(k)), &[key, &[k.clone()]].concat(), out);
            }
            if let Some(Value::Table(previous)) = old {
                for (k, v) in previous {
                    if !table.contains_key(k) {
                        out.push(Change { key: [key, &[k.clone()]].concat().join("."), action: "removes".into(), old: Some(v.clone()), new: v.clone() });
                    }
                }
            }
            return;
        }
    }
    if let (Some(Value::Array(previous)), Value::Array(next)) = (old, new) {
        for item in next {
            if let Some(id) = item.get("id").and_then(Value::as_str) {
                if let Some(prior) = previous.iter().find(|v| v.get("id").and_then(Value::as_str) == Some(id)) {
                    diffs(Some(prior), item, Some(prior), &[key, &[id.to_owned()]].concat(), out);
                } else {
                    out.push(Change { key: key.join("."), action: "adds".into(), old: None, new: item.clone() });
                }
            } else if !previous.contains(item) {
                out.push(Change { key: key.join("."), action: "adds".into(), old: None, new: item.clone() });
            }
        }
        for item in previous {
            if item.get("id").is_none() && !next.contains(item) {
                out.push(Change { key: key.join("."), action: "removes".into(), old: Some(item.clone()), new: item.clone() });
            }
        }
        return;
    }
    out.push(Change {
        key: key.join("."),
        action: if explicit.is_some() { "replaces" } else { "sets" }.into(),
        old: old.cloned(), new: new.clone(),
    });
}

fn config_bytes() -> Result<Option<Vec<u8>>> {
    match std::fs::read(config::config_path()) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn claude_available() -> bool {
    if std::env::var_os("POO_ISOLATED").is_some() {
        return std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .any(|p| p.join("claude").is_file());
    }
    util::which("claude").is_some()
}

fn codex_config() -> Result<Option<String>> {
    let path = std::env::var_os("CODEX_HOME").map(PathBuf::from)
        .unwrap_or_else(|| util::home().join(".codex")).join("config.toml");
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}
fn codex_hooks_enabled() -> bool {
    codex_config().ok().flatten().and_then(|s| s.parse::<toml::Table>().ok())
        .and_then(|t| t.get("features").and_then(|f| f.get("hooks")).and_then(Value::as_bool)) == Some(true)
}
fn codex_hook_conflict() -> bool {
    let Ok(text) = codex_config() else { return true };
    let Some(text) = text else { return false };
    let Ok(table) = text.parse::<toml::Table>() else { return true };
    match table.get("features") {
        None => false,
        Some(Value::Table(features)) => match features.get("hooks") {
            Some(v) => v.as_bool() != Some(true),
            None => !text.lines().any(|l| l.trim() == "[features]"),
        },
        Some(_) => true,
    }
}
fn mcp_preflight(id: &str, path: &str) -> Result<()> {
    let text = match std::fs::read_to_string(util::expand(path)) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    if id == "codex" {
        let t: toml::Table = text.parse().context("invalid Codex TOML")?;
        if let Some(servers) = t.get("mcp_servers") {
            let servers = servers.as_table().ok_or_else(|| anyhow!("mcp_servers must be a table"))?;
            if servers.contains_key("poo") { bail!("poo MCP entry already exists"); }
            if !text.lines().any(|l| l.trim() == "[mcp_servers]" || l.trim().starts_with("[mcp_servers.")) {
                bail!("inline mcp_servers cannot be safely extended");
            }
        }
    } else {
        let v: serde_json::Value = serde_json::from_str(&text).context("invalid MCP JSON")?;
        let obj = v.as_object().ok_or_else(|| anyhow!("MCP config must be an object"))?;
        let key = if id == "opencode" { "mcp" } else { "mcpServers" };
        if obj.get(key).is_some_and(|v| !v.is_object()) { bail!("{} must be an object", key); }
    }
    Ok(())
}

pub fn plan(cfg: &Config, mut profile: Profile, cat: &Catalog) -> Result<Plan> {
    let config_before = config_bytes()?;
    let explicit: Option<Value> = config_before.as_deref().and_then(|b| std::str::from_utf8(b).ok()).and_then(|s| s.parse().ok());
    let mut missing = vec![];
    let mut left_alone = vec![];
    let mut steps = vec![];
    if let Some(Value::Array(roots)) = profile.config.get_mut("roots") {
        let mut known: Vec<_> = cfg.roots.iter().filter_map(|r| std::fs::canonicalize(util::expand(r)).ok()).collect();
        roots.retain_mut(|v| {
            if let Some(s) = v.as_str() {
                let path = util::expand(s);
                if !path.is_dir() {
                    missing.push(format!("root: {}", s));
                    return false;
                }
                if let Ok(canonical) = std::fs::canonicalize(path) {
                    if known.contains(&canonical) { return false; }
                    known.push(canonical.clone());
                    *v = Value::String(util::tilde(&canonical));
                }
            }
            true
        });
        // A missing root must not remove an existing one.
        if roots.is_empty() && !missing.is_empty() {
            profile.config.remove("roots");
        }
    }
    if cfg.roots.is_empty() && profile.config.get("roots").and_then(Value::as_array).is_some_and(|r| !r.is_empty()) {
        let (roots, _) = cfg.effective_roots();
        if !roots.is_empty() {
            left_alone.push(format!("detected roots will no longer be walked: {}; use poo roots add to retain them", roots.iter().map(|p| util::tilde(p)).collect::<Vec<_>>().join(", ")));
        }
    }
    let old = Value::try_from(cfg)?;
    let incoming_schedules: Vec<Schedule> = profile.config.get("schedule").cloned().map(Value::try_into).transpose().map_err(|_| anyhow!("invalid config.schedule"))?.unwrap_or_default();
    let mut effective = old.clone();
    merge(&mut effective, Value::Table(profile.config));
    let next: Config = effective.try_into().map_err(|e: toml::de::Error| {
        // Unknown field names are useful diagnostics; never echo arbitrary values.
        let message = e.message();
        if let Some(field) = message.strip_prefix("unknown field `").and_then(|s| s.split('`').next()) {
            if !field.is_empty() && field.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                return anyhow!("invalid config: unknown field {}", field);
            }
        }
        anyhow!("invalid config")
    })?;
    ops::check_config(cfg, &next, cat)?;
    let next_catalog = crate::catalog::load(&next);
    if let Some(error) = next_catalog.errors.iter().find(|e| !cat.errors.contains(e)) {
        bail!("invalid config: {}", error);
    }
    for item in &incoming_schedules {
        schedule::validate(item, &next_catalog).map_err(|e| anyhow!("invalid config.schedule {}: {}", item.id, e))?;
        for bucket in item.buckets.iter().chain(&item.exclude_buckets) {
            if !next_catalog.buckets.iter().any(|b| &b.id == bucket) {
                bail!("invalid config.schedule {}: unknown bucket {}", item.id, bucket);
            }
        }
    }
    let effective = Value::try_from(&next)?;
    let mut changes = vec![];
    diffs(Some(&old), &effective, explicit.as_ref(), &[], &mut changes);
    for id in profile
        .integrations
        .into_iter()
        .map(|s| agent::canonical_id(&s).to_string())
        .collect::<BTreeSet<_>>()
    {
        let agents = agent::status_for(Some(&id));
        let t = agents
            .iter()
            .find(|t| t.id == id)
            .ok_or_else(|| anyhow!("unknown integration: {}", id))?;
        if !t.detected {
            missing.push(format!("integration: {}", id));
            continue;
        }
        if let Some(path) = &t.skill_path {
            if !t.skill_installed && !util::expand(path).exists() {
                steps.push(Step {
                    id: id.clone(),
                    kind: "skill",
                    path: Some(path.clone()),
                    existing_hook: false,
                });
            } else if !t.skill_current {
                left_alone.push(format!("{} skill differs, left alone; refresh with poo integration install {} --skill-only", id, id));
            }
        }
        if t.mcp_config.is_some() && !t.mcp_registered && id != "claude" {
            if let Err(e) = mcp_preflight(&id, t.mcp_config.as_deref().unwrap()) {
                left_alone.push(format!("{} MCP: {}; left alone", id, e));
                continue;
            }
        }
        if t.mcp_config.is_some()
            && !t.mcp_registered
            && id == "claude"
            && !claude_available()
        {
            missing.push("claude CLI (needed for MCP)".into());
        } else if t.mcp_config.is_some() && !t.mcp_registered {
            steps.push(Step {
                id: id.clone(),
                kind: "mcp",
                path: t.mcp_config.clone(),
                existing_hook: false,
            });
        }
    }
    for id in profile
        .agent_hooks
        .into_iter()
        .map(|s| agent::canonical_id(&s).to_string())
        .collect::<BTreeSet<_>>()
    {
        let targets = hooks::status_for(Some(&id));
        let t = targets
            .iter()
            .find(|t| t.id == id)
            .ok_or_else(|| anyhow!("unknown hook: {}", id))?;
        if !t.detected {
            missing.push(format!("hook: {}", id));
        } else if id == "codex" && codex_hook_conflict() {
            left_alone.push(
                "codex hook: incompatible features.hooks setting or unreadable config; left alone"
                    .into(),
            );
        } else if !t.installed || (id == "codex" && !codex_hooks_enabled()) {
            steps.push(Step {
                id,
                kind: "hook",
                path: Some(t.file.clone()),
                existing_hook: t.installed,
            });
        }
    }
    for s in &steps {
        changes.push(Change {
            key: format!("{}.{}", s.kind, s.id),
            action: "install".into(),
            old: None,
            new: Value::String(s.path.clone().unwrap_or_default()),
        });
    }
    let installed = schedule::agent_installed();
    let loaded = std::env::var_os("POO_NO_LAUNCHD").is_none() && schedule::agent_loaded();
    let scheduler = if installed && schedule::agent_conflict().is_some() {
        "installed for another config or unavailable; check poo schedule ls"
    } else if loaded {
        "loaded; schedules can clean at the next 15-minute tick"
    } else if installed {
        "installed, not loaded"
    } else {
        "not installed"
    }
    .into();
    let mut undo = Vec::new();
    if changes.iter().any(|c| c.action != "install") {
        undo.push(
            "restore the protected config backup created on apply, or remove the new config".into(),
        );
    }
    for step in &steps {
        undo.push(step_undo(step));
    }
    Ok(Plan {
        changes,
        missing,
        left_alone,
        scheduler,
        undo,
        config: next,
        steps,
        config_before,
    })
}

#[derive(Serialize)]
pub struct Outcome {
    pub plan: Plan,
    pub completed: Vec<String>,
    pub undo: Vec<String>,
    pub errors: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<&'static str>,
}
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}
fn step_undo(s: &Step) -> String {
    match s.kind {
        "hook" if s.id == "codex" && s.existing_hook => "remove features.hooks = true from Codex config.toml".into(),
        "skill" => format!("remove {}", s.path.as_deref().unwrap_or("skill")),
        "mcp" => format!(
            "edit {} and remove the poo MCP entry{}",
            s.path.as_deref().unwrap_or("agent configuration"),
            if s.id == "codex" {
                " [mcp_servers.poo]"
            } else {
                ""
            }
        ),
        _ => format!(
            "poo hooks uninstall {}{}",
            s.id,
            if s.id == "codex" {
                " (also remove features.hooks = true if added by this install)"
            } else {
                ""
            }
        ),
    }
}
pub fn apply(plan: Plan) -> Result<Outcome> {
    let config_changed = plan.changes.iter().any(|c| c.action != "install");
    let mut undo = vec![];
    let mut completed = vec![];
    let mut errors = vec![];
    if crate::clean::read_only() {
        errors.push("POO_READ_ONLY set; nothing was written".into());
        return Ok(Outcome {
            plan,
            completed,
            undo,
            errors,
            note: None,
        });
    }
    if config_changed {
        if config_bytes()? != plan.config_before {
            bail!("config changed since the preview; reapply the profile to review the new changes");
        }
        let path = config::config_path();
        if path.exists() {
            use std::io::Write;
            use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
            let dir = config::state_dir().join("profile");
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dir)?;
            std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
            let mut n = util::now();
            let backup: PathBuf = loop {
                let p = dir.join(format!("before-{}.toml", n));
                match std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&p)
                {
                    Ok(mut f) => {
                        f.write_all(&std::fs::read(&path)?)?;
                        break p;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => n += 1,
                    Err(e) => return Err(e.into()),
                }
            };
            undo.push(format!(
                "cp {} {}",
                quote(&backup.to_string_lossy()),
                quote(&path.to_string_lossy())
            ));
        } else {
            undo.push(format!("rm {}", quote(&path.to_string_lossy())));
        }
        plan.config.save()?;
        completed.push("config".into());
    }
    for s in &plan.steps {
        if s.kind == "hook" && s.id == "codex" && codex_hook_conflict() {
            errors.push("hook codex: incompatible features.hooks setting; left alone".into());
            continue;
        }
        if s.kind == "mcp" {
            if let Err(e) = mcp_preflight(&s.id, s.path.as_deref().unwrap_or_default()) {
                errors.push(format!("mcp {}: {}", s.id, e));
                continue;
            }
        }
        let result = match s.kind {
            "skill" => agent::install(&s.id, true, false).map(|_| ()),
            "mcp" => agent::install(&s.id, false, true).map(|_| ()),
            _ => hooks::install(&s.id).map(|_| ()),
        };
        let present = if s.kind == "hook" {
            hooks::status_for(Some(&s.id)).iter().any(|t| t.installed) && (s.id != "codex" || codex_hooks_enabled())
        } else {
            agent::status_for(Some(&s.id)).iter().any(|t| {
                t.id == s.id
                    && if s.kind == "skill" {
                        t.skill_installed
                    } else {
                        t.mcp_registered
                    }
            })
        };
        if present || (s.kind == "hook" && hooks::status_for(Some(&s.id)).iter().any(|t| t.installed)) {
            undo.push(step_undo(s));
            if present && result.is_ok() {
                completed.push(format!("{} {}", s.kind, s.id));
            }
        }
        if result.is_err() || !present {
            errors.push(format!(
                "{} {}: installation failed or did not complete; inspect the target",
                s.kind, s.id
            ));
        }
    }
    let note = completed.iter().any(|s| s == "config").then(ops::retier_hint);
    Ok(Outcome {
        plan,
        completed,
        undo,
        errors,
        note,
    })
}
