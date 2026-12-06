// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
use super::*;

const V2_SPEC: &str = "./zynk-opencode";

fn fixture() -> (tempfile::TempDir, PathBuf) {
    let base = tempfile::tempdir().unwrap();
    clear_integration_path_env();
    let home = base.path().join("home");
    let dir = home.join(".config/opencode");
    fs::create_dir_all(&dir).unwrap();
    std::env::set_var("HOME", home);
    std::env::set_var("XDG_STATE_HOME", base.path().join("state"));
    (base, dir)
}

fn cli(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path.join("cli.json")).unwrap()).unwrap()
}

fn status(plugin: &Path) -> IntegrationStatusKind {
    integration_status_at(
        crate::api::schema::IntegrationTarget::Opencode,
        plugin.to_path_buf(),
        OPENCODE_INTEGRATION_VERSION,
    )
    .state
}

#[test]
fn fresh_v2_install_preserves_absent_cli_and_writes_the_bundled_wrapper() {
    let _lock = integration_env_lock();
    let _env = a2_config_roots::ConfigRootEnv::save();
    let (_base, dir) = fixture();
    let installed = install_opencode().unwrap();
    assert!(
        !dir.join("cli.json").exists(),
        "do not suppress V2's first-start import"
    );
    assert_eq!(
        fs::read_to_string(dir.join("zynk-opencode/tui.js")).unwrap(),
        include_str!("../assets/opencode/tui.js")
    );
    assert_eq!(
        status(&installed.plugin_path),
        IntegrationStatusKind::Current
    );
    let messages = install_target(crate::api::schema::IntegrationTarget::Opencode).unwrap();
    assert!(
        messages
            .iter()
            .any(|line| line.contains("start opencode2 once")),
        "{messages:?}"
    );
}

#[test]
fn v2_cleanup_preserves_legacy_plugin_only_cli_and_user_comments() {
    let _lock = integration_env_lock();
    let _env = a2_config_roots::ConfigRootEnv::save();
    for comment in [false, true] {
        let (_base, dir) = fixture();
        let text = format!(
            "{{\n{}\"plugins\":[\"{V2_SPEC}\"]\n}}\n",
            if comment { "// user note\n" } else { "" }
        );
        fs::write(dir.join("cli.json"), text).unwrap();
        install_opencode().unwrap();
        uninstall_opencode().unwrap();
        if comment {
            assert!(fs::read_to_string(dir.join("cli.json"))
                .unwrap()
                .contains("// user note"));
        } else {
            assert_eq!(cli(&dir), json!({}), "origin was never recorded");
        }
    }
}

fn empty_user_cli_round_trip(linked: bool) {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let _lock = integration_env_lock();
    let _env = a2_config_roots::ConfigRootEnv::save();
    let (_base, dir) = fixture();
    let path = dir.join("cli.json");
    let target = if linked {
        dir.join("preferences")
    } else {
        path.clone()
    };
    fs::write(&target, "{}\n").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
    if linked {
        std::os::unix::fs::symlink("preferences", &path).unwrap();
    }
    let link_inode = linked.then(|| fs::symlink_metadata(&path).unwrap().ino());
    install_opencode().unwrap();
    assert_eq!(cli(&dir), json!({"plugins":[V2_SPEC]}));
    uninstall_opencode().unwrap();
    assert!(target.is_file(), "pre-existing target was removed");
    assert_eq!(cli(&dir), json!({}));
    assert_eq!(fs::metadata(&target).unwrap().mode() & 0o7777, 0o640);
    if let Some(inode) = link_inode {
        assert_eq!(fs::symlink_metadata(&path).unwrap().ino(), inode);
        assert_eq!(fs::read_link(&path).unwrap(), PathBuf::from("preferences"));
    }
}

#[test]
fn v2_empty_user_cli_regular_file_survives_uninstall() {
    empty_user_cli_round_trip(false);
}

#[test]
fn v2_empty_user_cli_symlink_and_target_survive_uninstall() {
    empty_user_cli_round_trip(true);
}

#[test]
fn v2_cli_reuses_each_entry_shape_and_uninstalls_only_the_managed_entry() {
    let _lock = integration_env_lock();
    let _env = a2_config_roots::ConfigRootEnv::save();
    for entry in [
        json!(V2_SPEC),
        json!([V2_SPEC, {"custom":true}]),
        json!({"package":V2_SPEC,"options":{"custom":true}}),
    ] {
        let (_base, dir) = fixture();
        let path = dir.join("cli.json");
        let original = format!(
            "{{\n  // keep comment\n  \"theme\":\"user\",\n  \"plugins\":[{entry},\"other\"]\n}}\n"
        );
        fs::write(&path, &original).unwrap();
        install_opencode().unwrap();
        install_opencode().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        uninstall_opencode().unwrap();
        let text = fs::read_to_string(path).unwrap();
        assert!(text.contains("// keep comment"));
        let value = jsonc_parser::cst::CstRootNode::parse(&text, &Default::default())
            .unwrap()
            .value()
            .and_then(|node| node.to_serde_value())
            .unwrap();
        assert_eq!(value, json!({"theme":"user","plugins":["other"]}));
        assert!(!dir.join("zynk-opencode").exists());
    }
}

#[test]
fn invalid_v2_cli_refuses_before_any_owned_asset_or_tui_config_changes() {
    let _lock = integration_env_lock();
    let _env = a2_config_roots::ConfigRootEnv::save();
    for invalid in [r#"{"plugins":{}}"#, "{", "[]"] {
        let (_base, dir) = fixture();
        let plugin = dir.join("plugins").join(OPENCODE_PLUGIN_INSTALL_NAME);
        fs::create_dir_all(plugin.parent().unwrap()).unwrap();
        fs::write(&plugin, "previous integration").unwrap();
        fs::write(dir.join("cli.json"), invalid).unwrap();
        let error = install_opencode().unwrap_err().to_string();
        assert!(error.contains("cli.json"), "{error}");
        assert_eq!(fs::read_to_string(plugin).unwrap(), "previous integration");
        assert_eq!(fs::read_to_string(dir.join("cli.json")).unwrap(), invalid);
        assert!(!dir.join("tui.jsonc").exists());
        assert!(!dir.join("zynk-opencode").exists());
    }
}

#[test]
fn v2_registration_keeps_v1_migration_sources_and_resumes_after_app_migration() {
    let _lock = integration_env_lock();
    let _env = a2_config_roots::ConfigRootEnv::save();
    for source in ["tui.json", "state/kv.json", "home-state/kv.json"] {
        let (base, dir) = fixture();
        let path = match source {
            "tui.json" => dir.join("tui.json"),
            "state/kv.json" => base.path().join("state/opencode/kv.json"),
            _ => {
                std::env::remove_var("XDG_STATE_HOME");
                base.path().join("home/.local/state/opencode/kv.json")
            }
        };
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "{\"theme\":\"legacy\"}").unwrap();
        let messages = install_target(crate::api::schema::IntegrationTarget::Opencode).unwrap();
        assert!(!dir.join("cli.json").exists());
        assert!(dir.join("zynk-opencode/tui.js").is_file());
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"theme\":\"legacy\"}");
        assert!(
            messages
                .iter()
                .any(|line| line.contains("start opencode2 once")),
            "{messages:?}"
        );
        fs::write(
            dir.join("cli.json"),
            "{\"theme\":\"migrated\",\"plugins\":[\"other\"]}",
        )
        .unwrap();
        install_opencode().unwrap();
        assert_eq!(
            cli(&dir),
            json!({"theme":"migrated","plugins":["other",V2_SPEC]})
        );
    }
}

#[test]
fn v2_status_requires_the_current_wrapper_and_cli_registration() {
    let _lock = integration_env_lock();
    let _env = a2_config_roots::ConfigRootEnv::save();
    let (_base, dir) = fixture();
    fs::write(dir.join("cli.json"), "{}").unwrap();
    let installed = install_opencode().unwrap();
    let wrapper = dir.join("zynk-opencode/tui.js");
    assert!(wrapper.is_file());
    assert_eq!(
        status(&installed.plugin_path),
        IntegrationStatusKind::Current
    );
    fs::remove_file(&wrapper).unwrap();
    assert_eq!(
        status(&installed.plugin_path),
        IntegrationStatusKind::Outdated
    );
    install_opencode().unwrap();
    fs::write(&wrapper, "// ZYNK_INTEGRATION_VERSION=1\n").unwrap();
    assert_eq!(
        status(&installed.plugin_path),
        IntegrationStatusKind::Outdated
    );
    install_opencode().unwrap();
    fs::write(dir.join("cli.json"), "{\"plugins\":[\"other\"]}").unwrap();
    assert_eq!(
        status(&installed.plugin_path),
        IntegrationStatusKind::Outdated
    );
    install_opencode().unwrap();
    assert_eq!(
        status(&installed.plugin_path),
        IntegrationStatusKind::Current
    );
}

#[test]
fn v2_cleanup_still_attempts_valid_cli_after_a_tui_parse_error() {
    let _lock = integration_env_lock();
    let _env = a2_config_roots::ConfigRootEnv::save();
    let (_base, dir) = fixture();
    fs::write(
        dir.join("cli.json"),
        json!({"plugins":[V2_SPEC,"other"]}).to_string(),
    )
    .unwrap();
    install_opencode().unwrap();
    fs::write(dir.join("tui.jsonc"), "{\"plugin\":").unwrap();
    let error = uninstall_opencode().unwrap_err().to_string();
    assert!(error.contains("tui.jsonc"), "{error}");
    assert_eq!(cli(&dir), json!({"plugins":["other"]}));
    assert!(!dir.join("zynk-opencode").exists());
}

#[test]
fn v2_cleanup_preserves_unrelated_files_even_inside_the_plugin_directory() {
    let _lock = integration_env_lock();
    let _env = a2_config_roots::ConfigRootEnv::save();
    let (_base, dir) = fixture();
    install_opencode().unwrap();
    let plugin_dir = dir.join("zynk-opencode");
    fs::create_dir_all(&plugin_dir).unwrap();
    fs::write(
        plugin_dir.join("tui.js"),
        include_str!("../assets/opencode/tui.js"),
    )
    .unwrap();
    fs::write(plugin_dir.join("user.txt"), "keep").unwrap();
    uninstall_opencode().unwrap();
    assert!(!plugin_dir.join("tui.js").exists());
    assert_eq!(
        fs::read_to_string(plugin_dir.join("user.txt")).unwrap(),
        "keep"
    );
}
