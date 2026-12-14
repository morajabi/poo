# Machine profiles

A versioned profile carries selected poo configuration to another machine. Preview it first:

```toml
version = 1
integrations = ["codex"]
agent_hooks = ["codex"]

[vars]
dev = "~/dev"

[config]
roots = ["${dev}"]

[config.safety]
keep = ["${dev}/important"]

[[config.schedule]]
id = "weekly"
plan = "stale"
every = "7d"
```

Run `poo profile apply profile.toml --dry-run` to see changes, local values being replaced, missing folders and tools, and scheduler status. Override a variable with `--var dev=/path/to/dev`. Missing roots and undetected integrations are skipped. Existing edited skills and installed integrations and hooks are left alone. `[config.setup]` is specific to the current machine and cannot be included.

Run `poo profile apply profile.toml` to confirm and apply. `--yes` confirms without a prompt; agents must ask the user first. A repeated application reports nothing to change. Do not put secrets in profiles: free-text fields such as project notes are copied as written. Backup secret references use the native `config.backup` format and require a poo version that supports those fields; versions without that support reject them. Use `$${` for a literal `${`.

Schedules are written to the config but the scheduler is not installed or started. Use `poo schedule install` separately. If already loaded, it can read the new schedules and clean at its next tick.

After applying, poo prints undo instructions. Restore the protected prior config copy (or remove the newly created config) and follow the component-specific instructions. `poo schedule uninstall` stops the scheduler; restoring the config removes the profile's schedule changes.
