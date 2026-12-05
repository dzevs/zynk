// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
use std::{
    fs,
    io::{self, Write},
    path::{Component, Path, PathBuf},
};

use serde_json::{json, Value};

use super::{
    command::hook_command,
    config_edit::{ensure_hooks_object, hooks_object_if_present, remove_hook_commands},
    config_file::{check_config_targets, remove_config_target, write_config},
    file_ops::{make_executable, remove_file_if_exists},
    LETTA_HOOK_ASSET, LETTA_HOOK_INSTALL_NAME,
};

pub(super) fn config_dir() -> io::Result<PathBuf> {
    // Letta's settings-path.ts: LETTA_HOME relocates state, not global settings.
    let value = match std::env::var("LETTA_CONFIG_DIR") {
        Ok(value) => value,
        Err(std::env::VarError::NotPresent) => String::new(),
        Err(error) => return Err(io::Error::new(io::ErrorKind::InvalidInput, error)),
    };
    let value = value.trim();
    if value.is_empty() {
        return Ok(crate::config_dir::home_dir()?.join(".letta"));
    }
    let path = Path::new(value);
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "LETTA_CONFIG_DIR must be absolute",
        ));
    }
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                normalized.pop();
            }
            Component::CurDir => {}
            other => normalized.push(other),
        }
    }
    Ok(normalized)
}

fn session_hook(path: &Path) -> Value {
    json!({"hooks":[{"type":"command", "command":hook_command(path, Some("session")), "timeout":10_000, "quiet":true}]})
}

fn read_settings(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn parse_settings(path: &Path, contents: Option<&[u8]>) -> io::Result<Value> {
    contents.map_or_else(
        || Ok(json!({})),
        |bytes| {
            serde_json::from_slice(bytes).map_err(|error| {
                io::Error::other(format!("failed to parse {}: {error}", path.display()))
            })
        },
    )
}

pub(super) fn install() -> io::Result<(PathBuf, PathBuf)> {
    let dir = config_dir()?;
    if !dir.is_dir() {
        return Err(io::Error::other(format!(
            "letta code config directory not found at {}. install letta code first",
            dir.display()
        )));
    }
    let settings_path = dir.join("settings.json");
    check_config_targets(&dir, &["settings.json"])?;
    let original = read_settings(&settings_path)?;
    let mut settings = parse_settings(&settings_path, original.as_deref())?;
    let hook_path = dir.join("hooks").join(LETTA_HOOK_INSTALL_NAME);
    let hooks = ensure_hooks_object(
        &mut settings,
        &settings_path,
        "letta settings",
        "letta settings hooks",
    )?;
    remove_hook_commands(hooks, "SessionStart", &hook_path, Some("session"))?;
    let entries = hooks
        .entry("SessionStart")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or_else(|| io::Error::other("hook entries for SessionStart must be an array"))?;
    entries.push(session_hook(&hook_path));
    let contents = serde_json::to_vec_pretty(&settings)?;

    let hooks_dir = dir.join("hooks");
    fs::create_dir_all(&hooks_dir)?;
    let mut temporary = tempfile::Builder::new()
        .prefix(".zynk-letta-")
        .suffix(".tmp")
        .tempfile_in(&hooks_dir)?;
    temporary.write_all(LETTA_HOOK_ASSET.as_bytes())?;
    make_executable(temporary.path())?;
    temporary.as_file().sync_all()?;
    write_config(&settings_path, contents)?;
    if let Err(error) = temporary.persist(&hook_path) {
        // A two-file install is not a crash transaction; rollback errors stay explicit.
        let rollback = match original {
            Some(bytes) => write_config(&settings_path, bytes),
            None => remove_config_target(&settings_path),
        };
        return Err(match rollback {
            Ok(()) => error.error,
            Err(rollback) => io::Error::other(format!(
                "{error}; restoring Letta settings also failed: {rollback}"
            )),
        });
    }
    Ok((hook_path, settings_path))
}

pub(super) fn uninstall() -> io::Result<Vec<String>> {
    let dir = config_dir()?;
    check_config_targets(&dir, &["settings.json"])?;
    let settings_path = dir.join("settings.json");
    let hook_path = dir.join("hooks").join(LETTA_HOOK_INSTALL_NAME);
    let mut updated = false;
    if let Some(bytes) = read_settings(&settings_path)? {
        let mut settings = parse_settings(&settings_path, Some(&bytes))?;
        if let Some(hooks) = hooks_object_if_present(
            &mut settings,
            &settings_path,
            "letta settings",
            "letta settings hooks",
        )? {
            if remove_hook_commands(hooks, "SessionStart", &hook_path, Some("session"))? {
                write_config(&settings_path, serde_json::to_vec_pretty(&settings)?)?;
                updated = true;
            }
        }
    }
    let removed = remove_file_if_exists(&hook_path)?;
    Ok(vec![
        format!(
            "{} letta hook at {}",
            if removed { "removed" } else { "no" },
            hook_path.display()
        ),
        format!(
            "{} owned Letta SessionStart entries in {}",
            if updated { "removed" } else { "no" },
            settings_path.display()
        ),
    ])
}

pub(super) fn is_configured(hook_path: &Path) -> bool {
    hook_path
        .parent()
        .and_then(Path::parent)
        .and_then(|dir| fs::read(dir.join("settings.json")).ok())
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|settings| {
            settings
                .get("hooks")?
                .get("SessionStart")?
                .as_array()
                .cloned()
        })
        .is_some_and(|entries| entries.contains(&session_hook(hook_path)))
}
