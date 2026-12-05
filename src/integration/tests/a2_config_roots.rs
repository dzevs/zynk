// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
use super::*;

pub(super) struct ConfigRootEnv(Vec<(&'static str, Option<std::ffi::OsString>)>);

impl ConfigRootEnv {
    pub(super) fn save() -> Self {
        Self(
            [
                "HOME",
                "OPENCODE_CONFIG_DIR",
                "XDG_CONFIG_HOME",
                "XDG_STATE_HOME",
                PI_CODING_AGENT_DIR_ENV_VAR,
                OMP_CONFIG_DIR_ENV_VAR,
                CLAUDE_CONFIG_DIR_ENV_VAR,
                CODEX_HOME_ENV_VAR,
                COPILOT_HOME_ENV_VAR,
                KIMI_CODE_HOME_ENV_VAR,
                QODERCLI_CONFIG_DIR_ENV_VAR,
                QWEN_HOME_ENV_VAR,
                CURSOR_CONFIG_DIR_ENV_VAR,
                ANTIGRAVITY_CLI_CONFIG_DIR_ENV_VAR,
                GROK_CONFIG_DIR_ENV_VAR,
                GROK_HOME_ENV_VAR,
                HERMES_HOME_ENV_VAR,
                "LETTA_CONFIG_DIR",
            ]
            .into_iter()
            .map(|key| (key, std::env::var_os(key)))
            .collect(),
        )
    }
}

impl Drop for ConfigRootEnv {
    fn drop(&mut self) {
        for (key, value) in &self.0 {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

#[test]
fn opencode_and_kilo_roots_follow_explicit_xdg_and_home_precedence() {
    let _lock = integration_env_lock();
    let _env = ConfigRootEnv::save();
    let base = tempfile::tempdir().unwrap();
    let home = base.path().join("home");
    let xdg = base.path().join("xdg");
    let custom = base.path().join("custom");
    std::env::set_var("HOME", &home);
    std::env::remove_var("OPENCODE_CONFIG_DIR");
    std::env::remove_var("XDG_CONFIG_HOME");

    assert_eq!(opencode_dir().unwrap(), home.join(".config/opencode"));
    assert_eq!(kilo_dir().unwrap(), home.join(".config/kilo"));
    std::env::set_var("XDG_CONFIG_HOME", "");
    std::env::set_var("OPENCODE_CONFIG_DIR", "");
    assert_eq!(opencode_dir().unwrap(), home.join(".config/opencode"));
    assert_eq!(kilo_dir().unwrap(), home.join(".config/kilo"));

    std::env::set_var("XDG_CONFIG_HOME", &xdg);
    assert_eq!(opencode_dir().unwrap(), xdg.join("opencode"));
    assert_eq!(kilo_dir().unwrap(), xdg.join("kilo"));
    std::env::set_var("OPENCODE_CONFIG_DIR", &custom);
    assert_eq!(opencode_dir().unwrap(), custom);
    assert_eq!(kilo_dir().unwrap(), xdg.join("kilo"));
    std::env::remove_var("XDG_CONFIG_HOME");
    assert_eq!(opencode_dir().unwrap(), custom);

    std::env::set_var("OPENCODE_CONFIG_DIR", "~/literal-opencode");
    assert_eq!(opencode_dir().unwrap(), PathBuf::from("~/literal-opencode"));
    std::env::remove_var("OPENCODE_CONFIG_DIR");
    std::env::set_var("XDG_CONFIG_HOME", "~/literal-xdg");
    assert_eq!(
        opencode_dir().unwrap(),
        PathBuf::from("~/literal-xdg/opencode")
    );
    assert_eq!(kilo_dir().unwrap(), PathBuf::from("~/literal-xdg/kilo"));
}

#[test]
fn opencode_and_kilo_install_status_and_remove_use_the_selected_xdg_root() {
    let _lock = integration_env_lock();
    let _env = ConfigRootEnv::save();
    let base = tempfile::tempdir().unwrap();
    clear_integration_path_env();
    std::env::remove_var("OPENCODE_CONFIG_DIR");
    let home = base.path().join("home");
    let xdg = base.path().join("xdg");
    fs::create_dir_all(xdg.join("opencode")).unwrap();
    fs::create_dir_all(xdg.join("kilo")).unwrap();
    std::env::set_var("HOME", &home);
    std::env::set_var("XDG_CONFIG_HOME", &xdg);
    std::env::set_var("XDG_STATE_HOME", base.path().join("state"));

    let opencode = install_opencode().unwrap();
    let kilo = install_kilo().unwrap();
    assert_eq!(
        opencode.plugin_path,
        xdg.join("opencode/plugins")
            .join(OPENCODE_PLUGIN_INSTALL_NAME)
    );
    assert_eq!(
        kilo.plugin_path,
        xdg.join("kilo/plugin").join(KILO_PLUGIN_INSTALL_NAME)
    );
    assert!(opencode.plugin_path.is_file());
    assert!(opencode.tui_plugin_path.is_file());
    assert!(kilo.plugin_path.is_file());
    assert!(
        !home.exists(),
        "install must not create or move the old HOME tree"
    );

    let statuses = installed_integration_statuses();
    for (target, path) in [
        (
            crate::api::schema::IntegrationTarget::Opencode,
            &opencode.plugin_path,
        ),
        (
            crate::api::schema::IntegrationTarget::Kilo,
            &kilo.plugin_path,
        ),
    ] {
        let status = statuses
            .iter()
            .find(|status| status.target == target)
            .unwrap();
        assert_eq!(&status.path, path);
        assert_eq!(status.state, IntegrationStatusKind::Current);
    }
    let removed_opencode = uninstall_opencode().unwrap();
    let removed_kilo = uninstall_kilo().unwrap();
    assert_eq!(removed_opencode.plugin_path, opencode.plugin_path);
    assert_eq!(removed_kilo.plugin_path, kilo.plugin_path);
    assert!(removed_opencode.removed_plugin);
    assert!(removed_kilo.removed_plugin);
}

#[test]
fn opencode_explicit_root_controls_install_status_and_remove_without_home_writes() {
    let _lock = integration_env_lock();
    let _env = ConfigRootEnv::save();
    let base = tempfile::tempdir().unwrap();
    clear_integration_path_env();
    let home = base.path().join("home");
    let xdg = base.path().join("xdg");
    let custom = base.path().join("custom-opencode");
    fs::create_dir_all(&custom).unwrap();
    fs::write(custom.join("user-plugin.js"), "// untouched user plugin\n").unwrap();
    std::env::set_var("HOME", &home);
    std::env::set_var("XDG_CONFIG_HOME", &xdg);
    std::env::set_var("OPENCODE_CONFIG_DIR", &custom);

    let installed = install_opencode().unwrap();
    assert_eq!(
        installed.plugin_path,
        custom.join("plugins").join(OPENCODE_PLUGIN_INSTALL_NAME)
    );
    let statuses = installed_integration_statuses();
    let status = statuses
        .iter()
        .find(|status| status.target == crate::api::schema::IntegrationTarget::Opencode)
        .unwrap();
    assert_eq!(status.path, installed.plugin_path);
    assert_eq!(status.state, IntegrationStatusKind::Current);
    let removed = uninstall_opencode().unwrap();
    assert_eq!(removed.plugin_path, installed.plugin_path);
    assert!(removed.removed_plugin);
    assert_eq!(
        fs::read_to_string(custom.join("user-plugin.js")).unwrap(),
        "// untouched user plugin\n"
    );
    assert!(!home.exists());
    assert!(!xdg.exists());
}
