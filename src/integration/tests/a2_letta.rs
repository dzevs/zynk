// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
use super::*;
use crate::agent_resume::{self, AgentSessionRef, AgentSessionRefKind};

struct LettaEnv(Vec<(&'static str, Option<std::ffi::OsString>)>);

impl LettaEnv {
    fn isolate(home: &Path) -> Self {
        let saved = ["HOME", "LETTA_CONFIG_DIR", "LETTA_HOME"]
            .into_iter()
            .map(|key| (key, std::env::var_os(key)))
            .collect();
        std::env::set_var("HOME", home);
        std::env::remove_var("LETTA_CONFIG_DIR");
        std::env::remove_var("LETTA_HOME");
        Self(saved)
    }
}

impl Drop for LettaEnv {
    fn drop(&mut self) {
        for (key, value) in &self.0 {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

fn target() -> crate::api::schema::IntegrationTarget {
    serde_json::from_value(json!("letta")).expect("explicit Letta wire target")
}

#[test]
fn a2_letta_session_selectors_resume_only_the_known_binary() {
    for (id, expected) in [
        ("conv-1", vec!["letta", "--conversation", "conv-1"]),
        (
            "default:agent-1",
            vec!["letta", "--conversation", "default", "--agent", "agent-1"],
        ),
    ] {
        let session = agent_resume::session_ref_from_report(
            "zynk:letta",
            "letta",
            Some(id.into()),
            Some("/ignored/command".into()),
        )
        .expect("valid Letta selector");
        let reported = vec!["/untrusted/binary".into(), "--unsafe".into()];
        let plan = agent_resume::plan("zynk:letta", "letta", &session, Some(&reported)).unwrap();
        assert_eq!(plan.argv, expected);
        let saved = agent_resume::session_ref_from_snapshot(
            "zynk:letta",
            "letta",
            AgentSessionRefKind::Id,
            id,
        )
        .unwrap();
        assert_eq!(
            agent_resume::plan(&saved.source, &saved.agent, &saved.session_ref, None)
                .unwrap()
                .argv,
            expected
        );
    }
    assert!(agent_resume::is_reserved_native_state_source(
        "zynk:letta",
        "letta"
    ));
    assert!(!crate::detect::full_lifecycle_hook_authority(
        "zynk:letta",
        "letta"
    ));
    assert!(!crate::detect::session_identity_only_integration(
        "zynk:letta",
        "letta"
    ));
}

#[test]
fn a2_letta_invalid_selectors_cannot_enter_reports_snapshots_or_resume() {
    for id in [
        "",
        "default",
        "default:",
        "default:-agent",
        "default:a:b",
        "-option",
        "a b",
        "a/b",
        "a\nb",
    ] {
        assert!(
            agent_resume::session_ref_from_report("zynk:letta", "letta", Some(id.into()), None)
                .is_none(),
            "{id:?}"
        );
        assert!(
            agent_resume::session_ref_from_snapshot(
                "zynk:letta",
                "letta",
                AgentSessionRefKind::Id,
                id
            )
            .is_none(),
            "{id:?}"
        );
        let raw = AgentSessionRef {
            kind: AgentSessionRefKind::Id,
            value: id.into(),
        };
        assert!(
            agent_resume::plan("zynk:letta", "letta", &raw, None).is_none(),
            "{id:?}"
        );
    }
    assert!(
        agent_resume::session_ref_from_report("other", "letta", Some("conv-1".into()), None)
            .is_none()
    );
    assert!(agent_resume::session_ref_from_snapshot(
        "zynk:letta",
        "letta",
        AgentSessionRefKind::Path,
        "/some/file"
    )
    .is_none());
    let codex = AgentSessionRef::id("old-codex").unwrap();
    assert_eq!(
        agent_resume::plan("zynk:codex", "codex", &codex, None)
            .unwrap()
            .argv,
        ["codex", "--no-daemon", "resume", "old-codex"]
    );
}

#[test]
fn a2_letta_explicit_install_status_and_uninstall_preserve_other_settings() {
    let _lock = integration_env_lock();
    let home = tempfile::tempdir().unwrap();
    let _env = LettaEnv::isolate(home.path());
    let root = home.path().join(".letta");
    fs::create_dir(&root).unwrap();
    let settings = root.join("settings.json");
    fs::write(&settings, r#"{"model":"keep","hooks":{"Stop":[{"hooks":[{"type":"command","command":"custom"}]}],"SessionStart":[{"hooks":[{"type":"command","command":"other"}]}]}}"#).unwrap();
    let target = target();
    assert!(crate::integration::install_target(target)
        .unwrap()
        .iter()
        .any(|m| m.contains("letta")));
    let first = fs::read(&settings).unwrap();
    crate::integration::install_target(target).unwrap();
    assert_eq!(fs::read(&settings).unwrap(), first);
    let parsed: Value = serde_json::from_slice(&first).unwrap();
    assert_eq!(parsed["model"], "keep");
    assert_eq!(parsed["hooks"]["Stop"][0]["hooks"][0]["command"], "custom");
    let entries = parsed["hooks"]["SessionStart"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    let owned = &entries[1]["hooks"][0];
    assert_eq!(owned["type"], "command");
    assert_eq!(owned["timeout"], 10_000);
    assert_eq!(owned["quiet"], true);
    assert!(owned["command"]
        .as_str()
        .unwrap()
        .contains("zynk-agent-session.sh"));
    let status = installed_integration_statuses()
        .into_iter()
        .find(|s| s.target == target)
        .unwrap();
    assert_eq!(status.state, IntegrationStatusKind::Current);
    assert!(fs::read_to_string(&status.path)
        .unwrap()
        .contains("ZYNK_INTEGRATION_VERSION=1"));
    let mut broken = parsed.clone();
    broken["hooks"]["SessionStart"][1]["hooks"][0]["quiet"] = json!(false);
    fs::write(&settings, broken.to_string()).unwrap();
    assert_eq!(
        installed_integration_statuses()
            .into_iter()
            .find(|s| s.target == target)
            .unwrap()
            .state,
        IntegrationStatusKind::Outdated
    );
    crate::integration::install_target(target).unwrap();
    assert!(crate::integration::uninstall_target(target).unwrap()[1].starts_with("removed "));
    assert!(crate::integration::uninstall_target(target).unwrap()[1].starts_with("no "));
    let parsed: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    assert_eq!(
        parsed["hooks"]["SessionStart"],
        json!([{"hooks":[{"type":"command","command":"other"}]}])
    );
    assert_eq!(parsed["hooks"]["Stop"][0]["hooks"][0]["command"], "custom");
    assert!(!status.path.exists());
}

#[test]
fn a2_letta_settings_override_is_absolute_and_not_the_state_home() {
    let _lock = integration_env_lock();
    let home = tempfile::tempdir().unwrap();
    let _env = LettaEnv::isolate(home.path());
    let root = home.path().join("configuration");
    let state = home.path().join("state");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&state).unwrap();
    std::env::set_var("LETTA_HOME", &state);
    std::env::set_var(
        "LETTA_CONFIG_DIR",
        format!("  {}/child/../  ", root.display()),
    );
    crate::integration::install_target(target()).unwrap();
    assert!(root.join("settings.json").is_file());
    assert!(!state.join("settings.json").exists());
    let status = installed_integration_statuses()
        .into_iter()
        .find(|s| s.target == target())
        .unwrap();
    assert_eq!(status.path, root.join("hooks/zynk-agent-session.sh"));
    std::env::set_var("LETTA_CONFIG_DIR", "relative");
    let err = crate::integration::install_target(target()).unwrap_err();
    assert!(
        err.to_string()
            .contains("LETTA_CONFIG_DIR must be absolute"),
        "{err}"
    );
    assert!(!home.path().join(".letta").exists());
}

#[test]
fn a2_letta_invalid_or_hard_linked_settings_refuse_before_asset_mutation() {
    let _lock = integration_env_lock();
    let home = tempfile::tempdir().unwrap();
    let _env = LettaEnv::isolate(home.path());
    let root = home.path().join(".letta");
    fs::create_dir(&root).unwrap();
    let config = root.join("settings.json");
    for value in [
        "invalid",
        "[]",
        r#"{"hooks":false}"#,
        r#"{"hooks":{"SessionStart":false}}"#,
    ] {
        fs::write(&config, value).unwrap();
        assert!(crate::integration::install_target(target()).is_err());
        assert_eq!(fs::read_to_string(&config).unwrap(), value);
        assert!(!root.join("hooks").exists());
    }
    fs::write(&config, "{}").unwrap();
    fs::hard_link(&config, root.join("other.json")).unwrap();
    let err = crate::integration::install_target(target()).unwrap_err();
    assert!(err.to_string().contains("hard link"), "{err}");
    assert_eq!(fs::read_to_string(&config).unwrap(), "{}");
    assert!(!root.join("hooks").exists());
}

#[test]
fn a2_letta_failed_asset_publication_rolls_back_config_through_supported_symlinks() {
    let _lock = integration_env_lock();
    for linked in [false, true] {
        for existed in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let _env = LettaEnv::isolate(home.path());
            let root = home.path().join(".letta");
            fs::create_dir(&root).unwrap();
            let settings = root.join("settings.json");
            let target = if linked {
                root.join("preferences.json")
            } else {
                settings.clone()
            };
            if linked {
                std::os::unix::fs::symlink("preferences.json", &settings).unwrap();
            }
            let original = b"{\"model\":\"last-good\"}\n";
            if existed {
                fs::write(&target, original).unwrap();
            }
            // The real final asset rename fails after the valid config was published.
            let hook = root.join("hooks/zynk-agent-session.sh");
            fs::create_dir_all(&hook).unwrap();
            assert!(crate::integration::install_target(self::target()).is_err());
            if existed {
                assert_eq!(fs::read(&target).unwrap(), original);
            } else {
                assert!(!target.exists());
            }
            if linked {
                assert_eq!(
                    fs::read_link(&settings).unwrap(),
                    Path::new("preferences.json")
                );
            }
            assert!(hook.is_dir());
            assert_eq!(fs::read_dir(root.join("hooks")).unwrap().count(), 1);
            let lock = super::a2_config_publication::expected_config_lock_name(&target);
            super::a2_config_publication::assert_private_empty_config_lock(&root.join(&lock));
            let mut expected = std::collections::BTreeSet::from(["hooks".to_string(), lock]);
            if linked {
                expected.insert("settings.json".to_string());
            }
            if existed {
                expected.insert(target.file_name().unwrap().to_str().unwrap().to_string());
            }
            let actual = fs::read_dir(&root)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect::<std::collections::BTreeSet<_>>();
            assert_eq!(
                actual, expected,
                "rollback left unexpected files or staging"
            );
        }
    }
}

#[test]
fn a2_letta_successful_install_preserves_symlink_and_mode() {
    use std::os::unix::fs::PermissionsExt;
    let _lock = integration_env_lock();
    let home = tempfile::tempdir().unwrap();
    let _env = LettaEnv::isolate(home.path());
    let root = home.path().join(".letta");
    fs::create_dir(&root).unwrap();
    let actual = root.join("preferences.json");
    fs::write(&actual, "{\"model\":\"keep\"}").unwrap();
    fs::set_permissions(&actual, fs::Permissions::from_mode(0o640)).unwrap();
    std::os::unix::fs::symlink("preferences.json", root.join("settings.json")).unwrap();
    crate::integration::install_target(target()).unwrap();
    assert_eq!(
        fs::read_link(root.join("settings.json")).unwrap(),
        Path::new("preferences.json")
    );
    assert_eq!(
        fs::metadata(&actual).unwrap().permissions().mode() & 0o777,
        0o640
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&actual).unwrap()).unwrap()["model"],
        "keep"
    );
    crate::integration::uninstall_target(target()).unwrap();
    assert_eq!(
        fs::read_link(root.join("settings.json")).unwrap(),
        Path::new("preferences.json")
    );
    assert_eq!(
        fs::metadata(&actual).unwrap().permissions().mode() & 0o777,
        0o640
    );
}
