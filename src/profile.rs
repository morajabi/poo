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
    version: u32,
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
    if let Some(projects) = value
        .get_mut("config")
        .and_then(|c| c.get_mut("projects"))
        .and_then(Value::as_table_mut)
    {
        let old = std::mem::take(projects);
        for (key, val) in old {
            let mut expanded = Value::String(key);
            substitute(&mut expanded, &vars)?;
            let key = expanded.as_str().unwrap().to_owned();
            if projects.insert(key, val).is_some() {
                bail!("duplicate project after variable expansion");
            }
        }
    }
    substitute(&mut value, &vars)?;
    let p: Profile = value
        .try_into()
        .map_err(|_| anyhow!("invalid profile fields"))?;
    if p.version != 1 {
        bail!("profile was made for a newer poo (unsupported version)");
    }
    if p.config.contains_key("setup") {
        bail!("config.setup is machine-specific and cannot be in a profile");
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
            for (_, x) in t.iter_mut() {
                substitute(x, vars)?;
            }
        }
        _ => {}
    }
    Ok(())
}

#[derive(Serialize)]
pub struct Change {
    pub key: String,
    #[serde(skip)]
    segments: Vec<String>,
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
    pub note: Option<String>,
    #[serde(skip)]
    pub config: Config,
    #[serde(skip)]
    steps: Vec<Step>,
}
#[derive(Clone)]
struct Step {
    id: String,
    kind: &'static str,
    path: Option<String>,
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
        (a, b) => *a = b,
    }
}
fn diffs(
    old: Option<&Value>,
    new: &Value,
    defaults: Option<&Value>,
    key: &[String],
    out: &mut Vec<Change>,
) {
    if let Value::Table(t) = new {
        if !t.is_empty() {
            for (k, v) in t {
                diffs(
                    old.and_then(|x| x.get(k)),
                    v,
                    defaults.and_then(|x| x.get(k)),
                    &[key, &[k.clone()]].concat(),
                    out,
                );
            }
            return;
        }
    }
    if old != Some(new) {
        out.push(Change {
            key: key.join("."),
            segments: key.to_vec(),
            action: if old == defaults { "sets" } else { "replaces" }.into(),
            old: old.cloned(),
            new: new.clone(),
        });
    }
}

fn claude_available() -> bool {
    if std::env::var_os("POO_ISOLATED").is_some() {
        return std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .any(|p| p.join("claude").is_file());
    }
    util::which("claude").is_some()
}

fn codex_hook_conflict() -> bool {
    let path = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| util::home().join(".codex"))
        .join("config.toml");
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    if text.trim().is_empty() {
        return false;
    }
    match text.parse::<toml::Table>() {
        Ok(t) => {
            let feature = t.get("features").and_then(|f| f.get("hooks"));
            t.get("features").is_some_and(|f| !f.is_table())
                || feature.is_some_and(|v| v.as_bool() != Some(true))
                || (feature.is_none() && text.lines().any(|l| l.trim_start().starts_with("hooks") && l.contains("true")))
        },
        Err(_) => true,
    }
}

pub fn plan(cfg: &Config, mut profile: Profile, cat: &Catalog) -> Result<Plan> {
    let mut missing = vec![];
    let mut left_alone = vec![];
    let mut steps = vec![];
    if let Some(Value::Array(roots)) = profile.config.get_mut("roots") {
        roots.retain(|v| {
            if let Some(s) = v.as_str() {
                if !util::expand(s).is_dir() {
                    missing.push(format!("root: {}", s));
                    return false;
                }
            }
            true
        });
        // A missing root must not remove an existing one.
        if roots.is_empty() && !missing.is_empty() {
            profile.config.remove("roots");
        }
    }
    if let Some(schedules) = profile.config.remove("schedule") {
        let incoming: Vec<Schedule> = schedules
            .try_into()
            .map_err(|_| anyhow!("invalid config section: schedule"))?;
        let mut merged = cfg.schedule.clone();
        for s in incoming {
            schedule::validate(&s, cat).map_err(|_| anyhow!("invalid config section: schedule"))?;
            merged.retain(|x| x.id != s.id);
            merged.push(s);
        }
        profile
            .config
            .insert("schedule".into(), Value::try_from(merged)?);
    }
    let old = Value::try_from(cfg)?;
    fn union(incoming: Option<&mut Value>, existing: Option<&Value>) {
        if let (Some(Value::Array(incoming)), Some(Value::Array(existing))) = (incoming, existing) {
            let mut values = existing.clone();
            for item in incoming.iter() {
                if !values.contains(item) { values.push(item.clone()); }
            }
            *incoming = values;
        }
    }
    union(profile.config.get_mut("roots"), old.get("roots"));
    if let Some(safety) = profile.config.get_mut("safety").and_then(Value::as_table_mut) {
        for key in ["keep", "check_first"] {
            union(safety.get_mut(key), old.get("safety").and_then(|v| v.get(key)));
        }
    }
    let defaults = Value::try_from(Config::default())?;
    // Validate sections in isolation so serde diagnostics never reveal supplied values.
    for (k, v) in &profile.config {
        let mut candidate = old.clone();
        let mut single = toml::Table::new();
        single.insert(k.clone(), v.clone());
        merge(&mut candidate, Value::Table(single));
        let _: Config = candidate
            .try_into()
            .map_err(|_| anyhow!("invalid config section: {}", k))?;
    }
    let mut effective = old.clone();
    merge(&mut effective, Value::Table(profile.config.clone()));
    let next: Config = effective
        .clone()
        .try_into()
        .map_err(|_| anyhow!("invalid config section"))?;
    ops::check_config(cfg, &next, cat).map_err(|_| anyhow!("invalid config values"))?;
    let mut changes = vec![];
    diffs(Some(&old), &effective, Some(&defaults), &[], &mut changes);
    // A default explicitly present in config.toml is still a local value.
    if let Ok(text) = std::fs::read_to_string(config::config_path()) {
        if let Ok(written) = text.parse::<Value>() {
            for change in &mut changes {
                let mut value = Some(&written);
                for part in &change.segments {
                    value = value.and_then(|v| v.get(part));
                }
                if value.is_some() {
                    change.action = "replaces".into();
                }
            }
        }
    }
    let agents = agent::status();
    let targets = hooks::status();
    for id in profile
        .integrations
        .into_iter()
        .map(|s| agent::canonical_id(&s).to_string())
        .collect::<BTreeSet<_>>()
    {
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
                });
            } else if !t.skill_current {
                left_alone.push(format!("{} skill differs, left alone; refresh with poo integration install {} --skill-only", id, id));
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
            });
        }
    }
    for id in profile
        .agent_hooks
        .into_iter()
        .map(|s| agent::canonical_id(&s).to_string())
        .collect::<BTreeSet<_>>()
    {
        let t = targets
            .iter()
            .find(|t| t.id == id)
            .ok_or_else(|| anyhow!("unknown hook: {}", id))?;
        if !t.detected {
            missing.push(format!("hook: {}", id));
        } else if !t.installed && id == "codex" && codex_hook_conflict() {
            left_alone.push(
                "codex hook: incompatible features.hooks setting or unreadable config; left alone"
                    .into(),
            );
        } else if !t.installed {
            steps.push(Step {
                id,
                kind: "hook",
                path: Some(t.file.clone()),
            });
        }
    }
    for s in &steps {
        changes.push(Change {
            key: format!("{}.{}", s.kind, s.id),
            segments: vec![],
            action: "install".into(),
            old: None,
            new: Value::String(s.path.clone().unwrap_or_default()),
        });
    }
    let installed = schedule::agent_installed();
    let loaded = std::env::var_os("POO_NO_LAUNCHD").is_none() && schedule::agent_loaded();
    let scheduler = if installed && schedule::agent_conflict().is_some() {
        "installed for another config or unavailable; check poo schedule status"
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
    let note = changes.iter().any(|c| c.action != "install").then(|| ops::retier_hint().to_string());
    Ok(Plan {
        changes,
        missing,
        left_alone,
        scheduler,
        undo,
        note,
        config: next,
        steps,
    })
}

#[derive(Serialize)]
pub struct Outcome {
    pub plan: Plan,
    pub completed: Vec<String>,
    pub undo: Vec<String>,
    pub errors: Vec<String>,
}
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}
fn step_undo(s: &Step) -> String {
    match s.kind {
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
        });
    }
    if config_changed {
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
        let result = match s.kind {
            "skill" => agent::install(&s.id, true, false).map(|_| ()),
            "mcp" => agent::install(&s.id, false, true).map(|_| ()),
            _ => hooks::install(&s.id).map(|_| ()),
        };
        let present = if s.kind == "hook" {
            hooks::status().iter().any(|t| t.id == s.id && t.installed)
        } else {
            agent::status().iter().any(|t| {
                t.id == s.id
                    && if s.kind == "skill" {
                        t.skill_installed
                    } else {
                        t.mcp_registered
                    }
            })
        };
        if present {
            undo.push(step_undo(s));
            if result.is_ok() {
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
    Ok(Outcome {
        plan,
        completed,
        undo,
        errors,
    })
}
