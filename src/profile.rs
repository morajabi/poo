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
    vars: BTreeMap<String, String>,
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
    key: &str,
    out: &mut Vec<Change>,
) {
    if let Value::Table(t) = new {
        if !t.is_empty() {
            for (k, v) in t {
                diffs(
                    old.and_then(|x| x.get(k)),
                    v,
                    defaults.and_then(|x| x.get(k)),
                    &if key.is_empty() {
                        k.clone()
                    } else {
                        format!("{}.{}", key, k)
                    },
                    out,
                );
            }
            return;
        }
    }
    if old != Some(new) {
        out.push(Change {
            key: key.into(),
            action: if old == defaults { "sets" } else { "replaces" }.into(),
            old: old.cloned(),
            new: new.clone(),
        });
    }
}

pub fn plan(cfg: &Config, mut profile: Profile, cat: &Catalog) -> Result<Plan> {
    let _ = &profile.vars;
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
    diffs(Some(&old), &effective, Some(&defaults), "", &mut changes);
    // A default explicitly present in config.toml is still a local value.
    if let Ok(text) = std::fs::read_to_string(config::config_path()) {
        if let Ok(written) = text.parse::<Value>() {
            for change in &mut changes {
                let mut value = Some(&written);
                for part in change.key.split('.') {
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
        if t.mcp_config.is_some() && !t.mcp_registered {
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
            action: "install".into(),
            old: None,
            new: Value::String(s.path.clone().unwrap_or_default()),
        });
    }
    let installed = schedule::agent_installed();
    let loaded = std::env::var_os("POO_NO_LAUNCHD").is_none() && schedule::agent_loaded();
    let scheduler = if loaded {
        "loaded; schedules can clean at the next 15-minute tick"
    } else if installed {
        "installed, not loaded"
    } else {
        "not installed"
    }
    .into();
    Ok(Plan {
        changes,
        missing,
        left_alone,
        scheduler,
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
pub fn apply(plan: Plan) -> Result<Outcome> {
    let config_changed = plan.changes.iter().any(|c| c.action != "install");
    let mut undo = vec![];
    let mut completed = vec![];
    let mut errors = vec![];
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
    let mut installed: BTreeMap<String, Vec<Step>> = BTreeMap::new();
    for s in &plan.steps {
        let result = match s.kind {
            "skill" => agent::install(&s.id, true, false).map(|_| ()),
            "mcp" => agent::install(&s.id, false, true).map(|_| ()),
            _ => hooks::install(&s.id).map(|_| ()),
        };
        match result {
            Ok(()) => {
                completed.push(format!("{} {}", s.kind, s.id));
                installed.entry(s.id.clone()).or_default().push(s.clone());
            }
            Err(e) => errors.push(format!("{} {}: {}", s.kind, s.id, e)),
        }
    }
    for (id, steps) in installed {
        let skill = steps.iter().find(|s| s.kind == "skill");
        let mcp = steps.iter().find(|s| s.kind == "mcp");
        if skill.is_some() && mcp.is_some() {
            undo.push(format!("poo integration uninstall {}", id));
        } else if let Some(s) = skill {
            undo.push(format!("remove {}", s.path.as_deref().unwrap_or("skill")));
        } else if let Some(s) = mcp {
            undo.push(format!(
                "edit {} and remove the poo MCP entry{}",
                s.path.as_deref().unwrap_or("agent configuration"),
                if id == "codex" {
                    " [mcp_servers.poo]"
                } else {
                    ""
                }
            ));
        }
        if steps.iter().any(|s| s.kind == "hook") {
            undo.push(format!(
                "poo hooks uninstall {}{}",
                id,
                if id == "codex" {
                    " (leaves features.hooks = true in Codex config)"
                } else {
                    ""
                }
            ));
        }
    }
    if !completed.is_empty() {
        undo.push("poo schedule uninstall (if you installed it; schedules remain until config is restored)".into());
    }
    Ok(Outcome {
        plan,
        completed,
        undo,
        errors,
    })
}
