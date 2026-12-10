//! A mod rule that names a `command` and no `action` runs that command when cleaned. Deleting
//! the folder instead would skip the tool's own cleanup (and whatever it keeps).

#[test]
fn a_rule_with_a_command_runs_it() {
    let base = std::env::temp_dir().join(format!("poo-modcmd-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("poo/config/mods")).unwrap();
    std::fs::create_dir_all(base.join("home")).unwrap();
    std::env::set_var("HOME", base.join("home"));
    std::env::set_var("POO_HOME", base.join("poo"));
    std::fs::write(
        base.join("poo/config/mods/team.toml"),
        r#"
[[rule]]
id = "team.fixtures"
name = "Fixture cache"
bucket = "caches"
kind = "provider"
provider = "exec"
params.command = ["list-fixtures"]
command = ["fixtures-tool", "evict", "{path}"]
cost = "rebuild"

[[rule]]
id = "team.plain"
name = "Plain cache"
bucket = "caches"
kind = "path"
paths = ["~/tools/plain"]
cost = "rebuild"
"#,
    )
    .unwrap();
    let cat = poo::catalog::load(&poo::config::Config::default());
    let fixtures = cat.rule("team.fixtures").expect("mod loads");
    assert_eq!(fixtures.action, poo::model::ActionKind::Command, "its own command runs, the folder is not deleted");
    assert_eq!(cat.rule("team.plain").unwrap().action, poo::model::ActionKind::Delete);
    let _ = std::fs::remove_dir_all(&base);
}
