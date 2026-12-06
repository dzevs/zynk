// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use jsonc_parser::cst::{CstInputValue, CstNode, CstRootNode};
use jsonc_parser::ParseOptions;
use serde_json::Value;

use super::config_file::{check_config_target, check_config_targets, ConfigEdit};

const TUI_CONFIG_NAME: &str = "tui.jsonc";

pub(crate) fn tui_config_path(config_dir: &Path) -> PathBuf {
    config_dir.join(TUI_CONFIG_NAME)
}

fn tui_config_paths(config_dir: &Path) -> [PathBuf; 2] {
    [tui_config_path(config_dir), config_dir.join("tui.json")]
}

pub(crate) fn validate_tui_plugin_config(config_dir: &Path) -> io::Result<()> {
    check_config_targets(config_dir, &["tui.jsonc", "tui.json", "cli.json"])?;
    for path in tui_config_paths(config_dir) {
        validate_plugin_config_at(&path, "plugin")?;
    }
    validate_plugin_config_at(&config_dir.join("cli.json"), "plugins")
}

fn validate_plugin_config_at(config_path: &Path, key: &str) -> io::Result<()> {
    if !config_path.is_file() {
        return Ok(());
    }

    let content = fs::read_to_string(config_path)?;
    let root = parse_root(&content, config_path)?;
    let object = root_object(&root, config_path)?;
    if object
        .get(key)
        .is_some_and(|property| property.array_value().is_none())
    {
        return Err(invalid_plugin_list(config_path));
    }
    Ok(())
}

pub(crate) fn add_tui_plugin(config_dir: &Path, plugin_spec: &str) -> io::Result<PathBuf> {
    check_config_targets(config_dir, &["tui.jsonc", "tui.json"])?;
    if let Some(path) = tui_config_paths(config_dir)
        .into_iter()
        .find(|path| tui_plugin_is_configured_at(path, plugin_spec))
    {
        return Ok(path);
    }
    let config_path = tui_config_path(config_dir);
    add_plugin(config_path, "plugin", plugin_spec)
}

pub(crate) fn add_cli_plugin(config_dir: &Path, plugin_spec: &str) -> io::Result<Option<PathBuf>> {
    let path = config_dir.join("cli.json");
    check_config_target(&path)?;
    // OpenCode owns first-start import, even if its V1 state does not exist yet.
    if !path.is_file() {
        return Ok(None);
    }
    add_plugin(path, "plugins", plugin_spec).map(Some)
}

fn add_plugin(config_path: PathBuf, key: &str, plugin_spec: &str) -> io::Result<PathBuf> {
    let mut edit = ConfigEdit::open(&config_path)?;
    let content = if config_path.is_file() {
        edit.read_to_string()?
    } else {
        "{}\n".to_string()
    };
    let root = parse_root(&content, &config_path)?;
    let object = root_object(&root, &config_path)?;

    match object.get(key) {
        Some(property) => {
            let plugins = property
                .array_value()
                .ok_or_else(|| invalid_plugin_list(&config_path))?;
            if plugins.elements().iter().any(|entry| {
                entry
                    .to_serde_value()
                    .is_some_and(|entry| plugin_entry_matches(&entry, plugin_spec, key))
            }) {
                return Ok(config_path);
            }
            plugins.append(CstInputValue::String(plugin_spec.to_string()));
        }
        None => {
            object.append(
                key,
                CstInputValue::Array(vec![CstInputValue::String(plugin_spec.to_string())]),
            );
        }
    }

    edit.write(root.to_string())?;
    Ok(config_path)
}

pub(crate) fn remove_tui_plugin(config_dir: &Path, plugin_spec: &str) -> io::Result<Vec<PathBuf>> {
    let mut updated = Vec::new();
    let mut errors = Vec::new();
    for path in tui_config_paths(config_dir) {
        match remove_plugin_at(&path, "plugin", plugin_spec) {
            Ok(true) => updated.push(path),
            Ok(false) => {}
            Err(error) => errors.push(error.to_string()),
        }
    }
    if errors.is_empty() {
        Ok(updated)
    } else {
        Err(io::Error::other(errors.join("; ")))
    }
}

pub(crate) fn remove_cli_plugin(config_dir: &Path, plugin_spec: &str) -> io::Result<bool> {
    remove_plugin_at(&config_dir.join("cli.json"), "plugins", plugin_spec)
}

fn remove_plugin_at(config_path: &Path, key: &str, plugin_spec: &str) -> io::Result<bool> {
    check_config_target(config_path)?;
    if !config_path.is_file() {
        return Ok(false);
    }

    let mut edit = ConfigEdit::open(config_path)?;
    let content = edit.read_to_string()?;
    let root = parse_root(&content, config_path)?;
    let object = root_object(&root, config_path)?;
    let preserve_comments = root.children().iter().any(contains_comments);
    let Some(property) = object.get(key) else {
        return Ok(false);
    };
    let plugins = property
        .array_value()
        .ok_or_else(|| invalid_plugin_list(config_path))?;
    let mut removed = false;
    for entry in plugins.elements() {
        if entry
            .to_serde_value()
            .is_some_and(|entry| plugin_entry_matches(&entry, plugin_spec, key))
        {
            entry.remove();
            removed = true;
        }
    }
    if !removed {
        return Ok(false);
    }
    if plugins.elements().is_empty() {
        property.remove();
    }

    if key == "plugins" && object.properties().is_empty() && !preserve_comments {
        edit.remove()?;
    } else {
        edit.write(root.to_string())?;
    }
    Ok(true)
}

fn contains_comments(node: &CstNode) -> bool {
    node.as_comment().is_some() || node.children().iter().any(contains_comments)
}

pub(crate) fn tui_plugin_is_configured(config_dir: &Path, plugin_spec: &str) -> bool {
    tui_config_paths(config_dir)
        .iter()
        .any(|path| tui_plugin_is_configured_at(path, plugin_spec))
}

fn tui_plugin_is_configured_at(config_path: &Path, plugin_spec: &str) -> bool {
    plugin_is_configured_at(config_path, "plugin", plugin_spec)
}

pub(crate) fn cli_plugin_is_configured(config_dir: &Path, plugin_spec: &str) -> bool {
    plugin_is_configured_at(&config_dir.join("cli.json"), "plugins", plugin_spec)
}

fn plugin_is_configured_at(config_path: &Path, key: &str, plugin_spec: &str) -> bool {
    let Ok(content) = fs::read_to_string(config_path) else {
        return false;
    };
    let Ok(root) = parse_root(&content, config_path) else {
        return false;
    };
    let Ok(object) = root_object(&root, config_path) else {
        return false;
    };
    object
        .get(key)
        .and_then(|property| property.array_value())
        .is_some_and(|plugins| {
            plugins.elements().iter().any(|entry| {
                entry
                    .to_serde_value()
                    .is_some_and(|entry| plugin_entry_matches(&entry, plugin_spec, key))
            })
        })
}

fn parse_root(content: &str, path: &Path) -> io::Result<CstRootNode> {
    CstRootNode::parse(content, &jsonc_parse_options()).map_err(|err| {
        io::Error::other(format!(
            "failed to parse OpenCode TUI config at {}: {err}",
            path.display()
        ))
    })
}

fn root_object(root: &CstRootNode, path: &Path) -> io::Result<jsonc_parser::cst::CstObject> {
    root.value()
        .and_then(|value| value.as_object())
        .ok_or_else(|| invalid_root(path))
}

fn jsonc_parse_options() -> ParseOptions {
    ParseOptions {
        allow_comments: true,
        allow_loose_object_property_names: false,
        allow_trailing_commas: true,
        allow_missing_commas: false,
        allow_single_quoted_strings: false,
        allow_hexadecimal_numbers: false,
        allow_unary_plus_numbers: false,
    }
}

fn plugin_entry_matches(entry: &Value, plugin_spec: &str, key: &str) -> bool {
    entry.as_str() == Some(plugin_spec)
        || (key == "plugins" && entry.get("package").and_then(Value::as_str) == Some(plugin_spec))
        || entry
            .as_array()
            .and_then(|parts| parts.first())
            .and_then(Value::as_str)
            == Some(plugin_spec)
}

fn invalid_root(path: &Path) -> io::Error {
    io::Error::other(format!(
        "OpenCode TUI config at {} must be a JSON object",
        path.display()
    ))
}

fn invalid_plugin_list(path: &Path) -> io::Error {
    io::Error::other(format!(
        "OpenCode TUI config plugin list at {} must be an array",
        path.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn unique_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "zynk-opencode-config-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock should be after epoch")
                .as_nanos()
        ));
        fs::create_dir_all(&dir).expect("temporary config directory should be created");
        dir
    }

    fn parse_config(path: &Path) -> Value {
        let content = fs::read_to_string(path).unwrap();
        parse_root(&content, path)
            .unwrap()
            .value()
            .and_then(|value| value.to_serde_value())
            .unwrap()
    }

    #[test]
    fn add_and_remove_tui_plugin_preserves_jsonc_config() {
        let dir = unique_dir();
        let config_path = dir.join(TUI_CONFIG_NAME);
        fs::write(
            &config_path,
            concat!(
                "{\n",
                "  // Keep this comment.\n",
                "  \"theme\": \"system\",\n",
                "  \"plugin\": [\"example\", [\"configured\", {\"enabled\": true}]],\n",
                "}\n",
            ),
        )
        .unwrap();

        add_tui_plugin(&dir, "./zynk-tui-state.js").unwrap();
        add_tui_plugin(&dir, "./zynk-tui-state.js").unwrap();
        let installed_content = fs::read_to_string(&config_path).unwrap();
        assert!(installed_content.contains("// Keep this comment."));
        let installed = parse_config(&config_path);
        assert_eq!(installed["theme"], "system");
        assert_eq!(
            installed["plugin"],
            json!([
                "example",
                ["configured", {"enabled": true}],
                "./zynk-tui-state.js"
            ])
        );

        assert_eq!(
            remove_tui_plugin(&dir, "./zynk-tui-state.js").unwrap(),
            vec![config_path.clone()]
        );
        let removed_content = fs::read_to_string(&config_path).unwrap();
        assert!(removed_content.contains("// Keep this comment."));
        let removed = parse_config(&config_path);
        assert_eq!(removed["theme"], "system");
        assert_eq!(
            removed["plugin"],
            json!(["example", ["configured", {"enabled": true}]])
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn managed_jsonc_leaves_opencode_migration_target_absent() {
        let dir = unique_dir();
        let legacy_config_path = dir.join("opencode.json");
        let legacy_config = "{\n  \"theme\": \"system\"\n}\n";
        fs::write(&legacy_config_path, legacy_config).unwrap();

        let config_path = add_tui_plugin(&dir, "./zynk-tui-state.js").unwrap();

        assert_eq!(config_path, dir.join("tui.jsonc"));
        assert!(!dir.join("tui.json").exists());
        assert_eq!(
            fs::read_to_string(legacy_config_path).unwrap(),
            legacy_config
        );
        assert_eq!(
            parse_config(&config_path),
            json!({ "plugin": ["./zynk-tui-state.js"] })
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn remove_tui_plugin_leaves_empty_managed_config() {
        let dir = unique_dir();
        let config_path = add_tui_plugin(&dir, "./zynk-tui-state.js").unwrap();

        assert_eq!(
            remove_tui_plugin(&dir, "./zynk-tui-state.js").unwrap(),
            vec![config_path.clone()]
        );
        assert!(config_path.is_file());
        assert_eq!(parse_config(&config_path), json!({}));

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn configured_tui_plugin_accepts_option_tuple() {
        let dir = unique_dir();
        fs::write(
            dir.join(TUI_CONFIG_NAME),
            r#"{"plugin":[["./zynk-tui-state.js",{"enabled":true}]]}"#,
        )
        .unwrap();

        assert!(tui_plugin_is_configured(&dir, "./zynk-tui-state.js"));
        assert_eq!(
            remove_tui_plugin(&dir, "./zynk-tui-state.js").unwrap(),
            vec![dir.join(TUI_CONFIG_NAME)]
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a2_tui_json_registration_is_current_for_strings_and_option_tuples() {
        for entry in [
            json!("./zynk-tui-session.js"),
            json!(["./zynk-tui-session.js", {"enabled": true}]),
        ] {
            let dir = tempfile::tempdir().unwrap();
            fs::write(
                dir.path().join("tui.json"),
                json!({"plugin":[entry]}).to_string(),
            )
            .unwrap();
            assert!(tui_plugin_is_configured(
                dir.path(),
                "./zynk-tui-session.js"
            ));
            assert!(!dir.path().join("tui.jsonc").exists());
        }
    }

    #[test]
    fn a2_tui_json_install_keeps_existing_options_without_a_jsonc_shadow() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tui.json");
        let content = "{\n  \"theme\": \"keep\",\n  \"plugin\": [[\"./zynk-tui-session.js\", {\"custom\": true}], \"user-plugin\"]\n}\n";
        fs::write(&path, content).unwrap();
        let selected = add_tui_plugin(dir.path(), "./zynk-tui-session.js").unwrap();
        assert_eq!(selected, path);
        assert_eq!(fs::read_to_string(&path).unwrap(), content);
        assert!(!dir.path().join("tui.jsonc").exists());
        assert_eq!(
            add_tui_plugin(dir.path(), "./zynk-tui-session.js").unwrap(),
            path
        );
    }

    #[test]
    fn a2_tui_json_uninstall_cleans_both_configs_and_preserves_user_preferences() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["tui.jsonc", "tui.json"] {
            fs::write(dir.path().join(name), json!({
                "theme":"keep", "plugin":["user-plugin", ["./zynk-tui-session.js", {"custom":true}]]
            }).to_string()).unwrap();
        }
        remove_tui_plugin(dir.path(), "./zynk-tui-session.js").unwrap();
        for name in ["tui.jsonc", "tui.json"] {
            let config = parse_config(&dir.path().join(name));
            assert_eq!(config["theme"], "keep");
            assert_eq!(config["plugin"], json!(["user-plugin"]), "{name}");
        }
    }

    #[test]
    fn a2_tui_json_preflight_checks_both_paths_before_installation() {
        for name in ["tui.json", "tui.jsonc"] {
            for invalid in ["{\"plugin\":", "{\"plugin\":{}}"] {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join(name);
                fs::write(&path, invalid).unwrap();
                let error = validate_tui_plugin_config(dir.path()).unwrap_err();
                assert!(error.to_string().contains(name), "{error}");
                assert_eq!(fs::read_to_string(path).unwrap(), invalid);
            }
        }
    }

    #[test]
    fn a2_tui_json_removal_attempts_a_valid_sibling_after_a_parse_failure() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("tui.jsonc"), "{\"plugin\":").unwrap();
        let json = dir.path().join("tui.json");
        fs::write(
            &json,
            json!({"theme":"keep", "plugin":["user-plugin","./zynk-tui-session.js"]}).to_string(),
        )
        .unwrap();
        let error = remove_tui_plugin(dir.path(), "./zynk-tui-session.js").unwrap_err();
        assert!(error.to_string().contains("tui.jsonc"), "{error}");
        let remaining = parse_config(&json);
        assert_eq!(remaining["theme"], "keep");
        assert_eq!(remaining["plugin"], json!(["user-plugin"]));
        assert_eq!(
            fs::read_to_string(dir.path().join("tui.jsonc")).unwrap(),
            "{\"plugin\":"
        );
    }
}
