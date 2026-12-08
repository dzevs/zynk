// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
use super::*;
use std::io::Read;

#[test]
fn a2_r5_droid_absent_exact_cotarget_refuses_before_assets() {
    assert_droid_target_roles("Preferences.json", false, false);
}

#[test]
fn a2_r5_droid_dangling_case_aliases_are_fenced_before_assets() {
    assert_droid_target_roles("preferences.json", false, true);
}

#[test]
fn a2_r5_droid_separate_dangling_targets_keep_the_new_hook() {
    assert_droid_target_roles("Separate.json", false, false);
}

#[test]
fn a2_r5_droid_existing_cotarget_refuses_instead_of_removing_the_new_hook() {
    assert_droid_target_roles("Preferences.json", true, false);
}

fn assert_droid_target_roles(second_name: &str, existing: bool, case_variant: bool) {
    let _lock = integration_env_lock();
    let _env = super::a2_config_roots::ConfigRootEnv::save();
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join(".factory");
    fs::create_dir(&config).unwrap();
    std::env::set_var("HOME", root.path());
    let target = config.join("Preferences.json");
    fs::write(&target, b"{}").unwrap();
    let case_insensitive = config.join("preferences.json").exists();
    if !existing {
        fs::remove_file(&target).unwrap();
    }
    let settings = config.join("settings.json");
    let legacy = config.join("hooks.json");
    std::os::unix::fs::symlink("Preferences.json", &settings).unwrap();
    std::os::unix::fs::symlink(second_name, &legacy).unwrap();
    let aliases = second_name == "Preferences.json" || (case_variant && case_insensitive);
    let result = install_droid();
    if aliases {
        assert!(
            !config.join("hooks").exists(),
            "a co-target reached managed asset publication"
        );
        assert!(result.is_err(), "Droid admitted conflicting config roles");
        let error = result.err().unwrap().to_string();
        assert!(
            error.contains("alias")
                && error.contains("settings.json")
                && error.contains("hooks.json"),
            "{error}"
        );
        if existing {
            assert_eq!(fs::read(&target).unwrap(), b"{}");
        } else {
            assert!(!target.exists(), "a co-target was published before refusal");
        }
    } else {
        let installed = result.unwrap();
        let value: Value = serde_json::from_slice(&fs::read(&target).unwrap()).unwrap();
        assert!(value["hooks"]["SessionStart"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .contains(DROID_HOOK_INSTALL_NAME));
        assert_eq!(
            fs::read_to_string(&installed.hook_path).unwrap(),
            DROID_HOOK_ASSET
        );
        assert!(!config.join(second_name).exists());
        uninstall_droid().unwrap();
        let value: Value = serde_json::from_slice(&fs::read(&target).unwrap()).unwrap();
        assert!(value.get("hooks").is_none() || value["hooks"].as_object().unwrap().is_empty());
    }
    assert_eq!(
        fs::read_link(settings).unwrap(),
        Path::new("Preferences.json")
    );
    assert_eq!(fs::read_link(legacy).unwrap(), Path::new(second_name));
}

const LIMITED_CHILD: &str = "ZYNK_TEST_A2_CONFIG_WRITE_LIMIT";

pub(super) fn expected_config_lock_name(_target: &Path) -> String {
    ".zynk-config.lock".into()
}

pub(super) fn assert_private_empty_config_lock(path: &Path) {
    use std::os::unix::fs::MetadataExt;
    let metadata = fs::symlink_metadata(path).unwrap();
    assert!(metadata.is_file());
    assert_eq!(metadata.nlink(), 1);
    assert_eq!(metadata.mode() & 0o7777, 0o600);
    assert_eq!(
        metadata.uid(),
        fs::metadata(path.parent().unwrap()).unwrap().uid()
    );
    assert_eq!(metadata.len(), 0);
}

#[test]
fn a2_config_read_binding_refuses_an_in_place_edit_before_prepare() {
    assert_edit_between_read_and_prepare_is_preserved(false);
}

#[test]
fn a2_config_read_binding_refuses_a_replacement_before_prepare() {
    assert_edit_between_read_and_prepare_is_preserved(true);
}

fn assert_edit_between_read_and_prepare_is_preserved(replace: bool) {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    for linked in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let target = dir
            .path()
            .join(if linked { "real.json" } else { "tui.jsonc" });
        let entry = dir.path().join("tui.jsonc");
        fs::write(&target, b"{\"theme\":\"old\"}\n").unwrap();
        if linked {
            std::os::unix::fs::symlink("real.json", &entry).unwrap();
        }
        let (ready, release) =
            crate::integration::config_file::test_publish_gate::hold_next(&entry);
        let path = dir.path().to_path_buf();
        let a = std::thread::spawn(move || {
            crate::integration::opencode_config::add_tui_plugin(&path, "./A.js")
        });
        ready
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        let newer = b"{\"theme\":\"new-editor-value\"}\n";
        if replace {
            let staged = dir.path().join("external-editor");
            fs::write(&staged, newer).unwrap();
            fs::rename(staged, &target).unwrap();
        } else {
            fs::write(&target, newer).unwrap();
        }
        fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
        let metadata = fs::metadata(&target).unwrap();
        let identity = (
            metadata.dev(),
            metadata.ino(),
            metadata.mode(),
            metadata.uid(),
            metadata.gid(),
        );
        release.send(()).unwrap();
        let result = a.join().unwrap();
        let actual = fs::read(&target).unwrap();
        let metadata = fs::metadata(&target).unwrap();
        assert!(
            result.is_err(),
            "an edit after the read was lost: {actual:?}"
        );
        assert_eq!(actual, newer, "newer user bytes were overwritten");
        assert_eq!(
            (
                metadata.dev(),
                metadata.ino(),
                metadata.mode(),
                metadata.uid(),
                metadata.gid()
            ),
            identity
        );
        if linked {
            assert_eq!(fs::read_link(&entry).unwrap(), Path::new("real.json"));
        }
    }
}

#[test]
fn a2_config_cooperating_read_modify_publish_is_serialized() {
    for linked in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let target = dir
            .path()
            .join(if linked { "real.json" } else { "tui.jsonc" });
        let entry = dir.path().join("tui.jsonc");
        fs::write(&target, b"{\"theme\":\"keep\"}\n").unwrap();
        if linked {
            std::os::unix::fs::symlink("real.json", &entry).unwrap();
        }
        let (ready, release) =
            crate::integration::config_file::test_publish_gate::hold_next(&entry);
        let path = dir.path().to_path_buf();
        let a = std::thread::spawn(move || {
            crate::integration::opencode_config::add_tui_plugin(&path, "./A.js")
        });
        ready
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        let b = crate::integration::opencode_config::add_tui_plugin(dir.path(), "./B.js");
        release.send(()).unwrap();
        a.join().unwrap().unwrap();
        assert!(
            b.is_err(),
            "a competing edit bypassed the held read/modify/publish lease"
        );
        assert_eq!(b.unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        // A new operation after the lease is released reads A's committed configuration.
        crate::integration::opencode_config::add_tui_plugin(dir.path(), "./B.js").unwrap();
        let current: serde_json::Value =
            serde_json::from_slice(&fs::read(&target).unwrap()).unwrap();
        assert_eq!(current["theme"], "keep");
        let plugins = current["plugin"].as_array().unwrap();
        assert!(plugins.iter().any(|entry| entry == "./A.js"));
        assert!(plugins.iter().any(|entry| entry == "./B.js"));
        if linked {
            assert_eq!(fs::read_link(&entry).unwrap(), Path::new("real.json"));
        }
    }
}

#[test]
fn failed_real_opencode_registration_keeps_last_good_configs() {
    if let Some(dir) = std::env::var_os(LIMITED_CHILD) {
        let dir = PathBuf::from(dir);
        let limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // Only this exec'd child loses file writes. Pipes and the parent are unaffected.
        assert_ne!(
            unsafe { libc::signal(libc::SIGXFSZ, libc::SIG_IGN) },
            libc::SIG_ERR
        );
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_FSIZE, &limit) }, 0);
        let tui = crate::integration::opencode_config::add_tui_plugin(&dir, "./new-tui.js");
        let cli = crate::integration::opencode_config::add_cli_plugin(&dir, "./new-v2");
        for result in [tui.map(|_| ()), cli.map(|_| ())] {
            assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EFBIG));
        }
        println!("both registration writes reached EFBIG");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let original = b"{\"theme\":\"keep\"}\n";
    for name in ["tui.jsonc", "cli.json"] {
        fs::write(dir.path().join(name), original).unwrap();
    }
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    for key in std::env::vars_os().map(|(key, _)| key) {
        if key.to_string_lossy().starts_with("ZYNK_") {
            command.env_remove(key);
        }
    }
    let output = command.args([
        "--exact",
        "integration::tests::a2_config_publication::failed_real_opencode_registration_keeps_last_good_configs",
        "--nocapture", "--test-threads", "1",
    ])
    .env(LIMITED_CHILD, dir.path())
    .output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("both registration writes reached EFBIG")
    );
    let actual: Vec<_> = ["tui.jsonc", "cli.json"]
        .into_iter()
        .map(|name| (name, fs::read(dir.path().join(name)).unwrap()))
        .collect();
    assert!(
        actual.iter().all(|(_, bytes)| bytes == original),
        "last-good bytes lost: {actual:?}"
    );
    let mut expected = vec!["cli.json".to_string(), "tui.jsonc".to_string()];
    for name in ["cli.json", "tui.jsonc"] {
        let lock = expected_config_lock_name(&dir.path().join(name));
        assert_private_empty_config_lock(&dir.path().join(&lock));
        expected.push(lock);
    }
    expected.sort();
    expected.dedup();
    let mut actual: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    actual.sort();
    assert_eq!(
        actual, expected,
        "only stable leases may remain, never staging files"
    );
}

#[test]
fn real_config_publication_replaces_the_inode_and_preserves_a_symlink_chain() {
    for linked in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("preferences.json");
        let config = dir.path().join("tui.jsonc");
        let original = b"{\"theme\":\"keep\"}\n";
        if linked {
            fs::write(&target, original).unwrap();
            std::os::unix::fs::symlink("preferences.json", dir.path().join("link")).unwrap();
            std::os::unix::fs::symlink("link", &config).unwrap();
        } else {
            fs::write(&config, original).unwrap();
        }
        let mut reader = fs::File::open(&config).unwrap();
        crate::integration::opencode_config::add_tui_plugin(dir.path(), "./new-tui.js").unwrap();
        let mut prior = Vec::new();
        reader.read_to_end(&mut prior).unwrap();
        assert_eq!(
            prior, original,
            "a held old inode must not be rewritten; linked={linked}"
        );
        let current = fs::read_to_string(&config).unwrap();
        assert!(current.contains("./new-tui.js"));
        assert!(current.contains("keep"));
        if linked {
            assert_eq!(fs::read_link(config).unwrap(), Path::new("link"));
            assert_eq!(
                fs::read_link(dir.path().join("link")).unwrap(),
                Path::new("preferences.json")
            );
        }
    }
}

#[test]
fn hard_linked_configs_refuse_install_and_uninstall_before_mutation() {
    let _lock = integration_env_lock();
    let _env = a2_config_roots::ConfigRootEnv::save();
    type Operation = fn() -> std::io::Result<()>;
    type Dir = fn() -> std::io::Result<PathBuf>;
    let cases: &[(&str, Dir, &str, Operation, Operation)] = &[
        (
            "claude",
            claude_dir,
            "settings.json",
            || install_claude().map(drop),
            || uninstall_claude().map(drop),
        ),
        (
            "codex-hooks",
            codex_dir,
            "hooks.json",
            || install_codex().map(drop),
            || uninstall_codex().map(drop),
        ),
        (
            "codex-config",
            codex_dir,
            "config.toml",
            || install_codex().map(drop),
            || uninstall_codex().map(drop),
        ),
        (
            "kimi",
            kimi_dir,
            "config.toml",
            || install_kimi().map(drop),
            || uninstall_kimi().map(drop),
        ),
        (
            "copilot",
            copilot_dir,
            "settings.json",
            || install_copilot().map(drop),
            || uninstall_copilot().map(drop),
        ),
        (
            "devin",
            devin_dir,
            "config.json",
            || install_devin().map(drop),
            || uninstall_devin().map(drop),
        ),
        (
            "droid-settings",
            droid_dir,
            "settings.json",
            || install_droid().map(drop),
            || uninstall_droid().map(drop),
        ),
        (
            "droid-hooks",
            droid_dir,
            "hooks.json",
            || install_droid().map(drop),
            || uninstall_droid().map(drop),
        ),
        (
            "opencode-tui",
            opencode_dir,
            "tui.jsonc",
            || install_opencode().map(drop),
            || uninstall_opencode().map(drop),
        ),
        (
            "opencode-json",
            opencode_dir,
            "tui.json",
            || install_opencode().map(drop),
            || uninstall_opencode().map(drop),
        ),
        (
            "opencode-cli",
            opencode_dir,
            "cli.json",
            || install_opencode().map(drop),
            || uninstall_opencode().map(drop),
        ),
        (
            "hermes",
            hermes_dir,
            "config.yaml",
            || install_hermes().map(drop),
            || uninstall_hermes().map(drop),
        ),
        (
            "qodercli",
            qodercli_dir,
            "settings.json",
            || install_qodercli().map(drop),
            || uninstall_qodercli().map(drop),
        ),
        (
            "qwen",
            qwen_dir,
            "settings.json",
            || install_qwen().map(drop),
            || uninstall_qwen().map(drop),
        ),
        (
            "cursor",
            cursor_dir,
            "hooks.json",
            || install_cursor().map(drop),
            || uninstall_cursor().map(drop),
        ),
        (
            "mastracode",
            mastracode_dir,
            "hooks.json",
            || install_mastracode().map(drop),
            || uninstall_mastracode().map(drop),
        ),
        (
            "antigravity",
            antigravity_cli_dir,
            "hooks.json",
            || install_antigravity_cli().map(drop),
            || uninstall_antigravity_cli().map(drop),
        ),
    ];
    let mut failures = Vec::new();
    for (label, resolve, name, install, uninstall) in cases {
        for (phase, operation) in [("install", install), ("uninstall", uninstall)] {
            let base = tempfile::tempdir().unwrap();
            clear_integration_path_env();
            std::env::set_var("HOME", base.path().join("home"));
            std::env::set_var("XDG_STATE_HOME", base.path().join("state"));
            let dir = resolve().unwrap();
            fs::create_dir_all(&dir).unwrap();
            let original = match Path::new(name).extension().and_then(|s| s.to_str()) {
                Some("toml") => "user_setting = true\n",
                Some("yaml") => "user_setting: true\n",
                _ => "{\"user_setting\":true}\n",
            };
            let config = dir.join(name);
            let alias = base.path().join("alias");
            fs::write(&config, original).unwrap();
            fs::hard_link(&config, &alias).unwrap();
            let result = operation();
            if !result
                .as_ref()
                .is_err_and(|error| error.to_string().contains("multiple hard links"))
            {
                failures.push(format!("{label}/{phase}: {result:?}"));
            }
            if fs::read_to_string(&config).unwrap() != original
                || fs::read_to_string(alias).unwrap() != original
            {
                failures.push(format!("{label}/{phase}: shared config changed"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn config_preflight_obeys_kernel_write_access_before_touching_managed_assets() {
    use std::os::unix::fs::PermissionsExt;
    let _lock = integration_env_lock();
    let _env = a2_config_roots::ConfigRootEnv::save();
    let base = tempfile::tempdir().unwrap();
    clear_integration_path_env();
    std::env::set_var(CLAUDE_CONFIG_DIR_ENV_VAR, base.path());
    let config = base.path().join("settings.json");
    fs::write(&config, "{}\n").unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o444)).unwrap();
    let hook = base.path().join("hooks").join(CLAUDE_HOOK_INSTALL_NAME);
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(&hook, b"prior managed asset").unwrap();
    let kernel_access = fs::OpenOptions::new().read(true).write(true).open(&config);
    let result = install_claude();
    match kernel_access {
        Err(error) => {
            assert_eq!(result.unwrap_err().kind(), error.kind());
            assert_eq!(fs::read(&config).unwrap(), b"{}\n");
            assert_eq!(fs::read(&hook).unwrap(), b"prior managed asset");
        }
        // A privileged test account can legitimately write mode 0444. Do not invent denial.
        Ok(_) => {
            result.unwrap();
        }
    }
}
