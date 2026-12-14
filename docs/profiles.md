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

Run `poo profile apply profile.toml --dry-run` to see changes, local values being replaced, missing folders and tools, and scheduler status. Override a variable with `--var dev=/path/to/dev`. Missing roots and undetected integrations are skipped. Existing edited skills and installed integrations and hooks are left alone. Machine-specific sections (`setup`, `telemetry`, `updates`, `menubar`, `app`, and `hints`) cannot be included.

Run `poo profile apply profile.toml` to confirm and apply. `--yes` confirms without a prompt; agents must ask the user first. A repeated application reports nothing to change. Variable values passed with `--var` are plain text and may be saved in config. Do not put secrets in profiles: free-text fields such as project notes are copied as written. `[config.backup]` accepts exactly the native `BackupConfig` fields. This version has no backup secret reference fields and rejects them; support depends on a future native `BackupConfig` change. Use `$${` for a literal `${`.

Schedules are written to the config but the scheduler is not installed or started. Use `poo schedule install` separately. If already loaded, it can read the new schedules and clean at its next tick.

Saving rewrites `config.toml` without comments or local formatting; the backup preserves the original bytes. After applying, poo prints undo instructions. Restore the protected prior config copy (or remove the newly created config) and follow the component-specific instructions. `poo schedule uninstall` stops the scheduler; restoring the config removes the profile's schedule changes.

Profile lists merge additively: scalar entries are added and schedules or buckets with the same ID are replaced; local entries are never removed by a profile, even by an empty list. Scalars are replaced. Remove local entries separately with `poo roots rm`, `poo schedule rm`, `poo config rm <key> <entry>`, or `poo bucket rm <id>`. Detected roots are inferred when no roots are configured. Adding profile roots replaces that detected set for scanning; the preview lists detected roots that will stop being walked. Only explicitly configured roots are trusted configured roots; use `poo roots add` to retain a detected root explicitly.
