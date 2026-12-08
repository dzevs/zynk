// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
//! Atomic publication of user integration configuration, not managed assets or registry files.
use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

#[cfg(test)]
mod tests;

pub(super) fn check_config_targets(dir: &Path, names: &[&str]) -> io::Result<()> {
    for name in names {
        check_config_target(&dir.join(name))?;
    }
    Ok(())
}

pub(super) fn check_config_target(path: &Path) -> io::Result<()> {
    // Removing an absent integration remains idempotent, including an absent config directory.
    if matches!(fs::symlink_metadata(path), Err(error) if error.kind() == io::ErrorKind::NotFound)
        && !parent(path).is_dir()
    {
        return Ok(());
    }
    // Exercise metadata preservation and private staging before managed assets can change.
    drop(Replacement::prepare(path, &[])?);
    Ok(())
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn resolve_target(path: &Path) -> io::Result<PathBuf> {
    let mut current = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    for _ in 0..40 {
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                let link = fs::read_link(&current)?;
                current = if link.is_absolute() {
                    link
                } else {
                    parent(&current).join(link)
                };
            }
            Ok(metadata) if !metadata.is_file() => {
                return Err(io::Error::other(format!(
                    "cannot update {}: config is not a regular file",
                    path.display()
                )))
            }
            Ok(_) => return Ok(current),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(current),
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other(format!(
        "cannot update {}: too many symbolic links",
        path.display()
    )))
}

#[cfg(test)]
fn write_config(path: &Path, contents: impl AsRef<[u8]>) -> io::Result<()> {
    ConfigEdit::open(path)?.write(contents)
}

fn resolved_target(path: &Path) -> io::Result<PathBuf> {
    let target = resolve_target(path)?;
    let name = target
        .file_name()
        .ok_or_else(|| io::Error::other("config target has no file name"))?;
    if name == ".zynk-config.lock" {
        return Err(io::Error::other(
            "the private config edit lease is not a config target",
        ));
    }
    match parent(&target).canonicalize() {
        Ok(parent) => Ok(parent.join(name)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(target),
        Err(error) => Err(error),
    }
}

#[derive(Clone, PartialEq, Eq)]
struct ConfigVersion {
    identity: crate::platform::ConfigTargetIdentity,
    bytes: Vec<u8>,
}

struct ConfigSource {
    file: fs::File,
    version: ConfigVersion,
}

fn read_source(path: &Path) -> io::Result<Option<ConfigSource>> {
    let Some(mut file) = crate::platform::open_config_target(path)? else {
        return Ok(None);
    };
    let identity = crate::platform::config_target_identity(&file)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    if identity != crate::platform::config_target_identity(&file)? {
        return Err(io::Error::other(
            "config changed while it was read; retry with the current file",
        ));
    }
    Ok(Some(ConfigSource {
        file,
        version: ConfigVersion { identity, bytes },
    }))
}

fn same_target(left: &Path, right: &Path) -> io::Result<bool> {
    if left == right {
        return Ok(true);
    }
    Ok(match (read_source(left)?, read_source(right)?) {
        (Some(left), Some(right)) => left.version == right.version,
        _ => false,
    })
}

fn absent_targets_alias(left: &ConfigEdit, right: &ConfigEdit) -> io::Result<bool> {
    if left.target == right.target {
        return Ok(true);
    }
    if !matches!((&left._lock, &right._lock), (Some(a), Some(b)) if Arc::ptr_eq(a, b)) {
        return Ok(false);
    }
    // Ask this directory's filesystem, not a Unicode/case heuristic. The nonce
    // owns a private prefix; neither actual config target is created or removed.
    let nonce = tempfile::Builder::new()
        .prefix(".zynk-config-names-")
        .make_in(parent(&left.target), |path| {
            crate::platform::create_config_temporary(path, true)
        })?;
    let mut prefix = nonce.path().file_name().unwrap().to_os_string();
    prefix.push("-");
    let probe = tempfile::Builder::new()
        .prefix(&prefix)
        .rand_bytes(0)
        .suffix(left.target.file_name().unwrap())
        .make_in(parent(&left.target), |path| {
            crate::platform::create_config_temporary(path, true)
        })?;
    let mut other = prefix;
    other.push(right.target.file_name().unwrap());
    let Some(other) = crate::platform::open_config_target(&parent(&left.target).join(other))?
    else {
        return Ok(false);
    };
    Ok(crate::platform::config_target_identity(probe.as_file())?
        == crate::platform::config_target_identity(&other)?)
}

fn config_alias_error(left: &Path, right: &Path) -> io::Error {
    io::Error::other(format!(
        "config paths {} and {} alias the same target; use distinct targets for these config roles",
        left.display(),
        right.display()
    ))
}

pub(super) struct ConfigEdit {
    path: PathBuf,
    target: PathBuf,
    source: Option<ConfigSource>,
    _lock: Option<Arc<crate::platform::ConfigEditLock>>,
}

impl ConfigEdit {
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        Self::open_with_leases(path, &[])
    }

    fn open_with_leases(
        path: &Path,
        held: &[Arc<crate::platform::ConfigEditLock>],
    ) -> io::Result<Self> {
        let target = resolved_target(path)?;
        match fs::metadata(parent(&target)) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Err(io::Error::other("config parent is not a directory")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Self {
                    path: path.to_path_buf(),
                    target,
                    source: None,
                    _lock: None,
                });
            }
            Err(error) => return Err(error),
        }
        // A directory lease also covers absent names and case-insensitive aliases.
        let lock =
            crate::platform::lock_config_edit(&parent(&target).join(".zynk-config.lock"), held)?;
        let source = read_source(&target)?;
        if let Some(source) = &source {
            if lock.is_file(&source.file)? {
                return Err(io::Error::other(
                    "the private config edit lease is not a config target",
                ));
            }
        }
        Ok(Self {
            path: path.to_path_buf(),
            target,
            source,
            _lock: Some(lock),
        })
    }

    pub(super) fn original_bytes(&self) -> Option<&[u8]> {
        self.source
            .as_ref()
            .map(|source| source.version.bytes.as_slice())
    }

    pub(super) fn read_to_string(&self) -> io::Result<String> {
        let bytes = self
            .original_bytes()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "config does not exist"))?;
        String::from_utf8(bytes.to_vec())
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }

    pub(super) fn write(&mut self, contents: impl AsRef<[u8]>) -> io::Result<()> {
        self.write_at(&self.path.clone(), contents.as_ref())
    }

    fn write_at(&mut self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        if self._lock.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "config parent was unavailable when editing began; retry",
            ));
        }
        #[cfg(test)]
        test_publish_gate::before_publish(path);
        let replacement =
            Replacement::prepare_from_source(path, &self.target, self.source.as_ref(), |file| {
                file.write_all(bytes)
            })?;
        let file = replacement.publish()?;
        let identity = crate::platform::config_target_identity(&file).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("config was replaced but its final identity could not be read: {error}"),
            )
        })?;
        self.source = Some(ConfigSource {
            file,
            version: ConfigVersion {
                identity,
                bytes: bytes.to_vec(),
            },
        });
        Ok(())
    }

    pub(super) fn remove(&mut self) -> io::Result<()> {
        if self._lock.is_none()
            || !same_target(&resolved_target(&self.path)?, &self.target)?
            || read_source(&self.target)?
                .as_ref()
                .map(|source| &source.version)
                != self.source.as_ref().map(|source| &source.version)
        {
            return Err(io::Error::other(
                "config changed during preparation; retry with the current file",
            ));
        }
        fs::remove_file(&self.target)?;
        self.source = None;
        Ok(())
    }
}

/// Keep every cooperating read/modify/write in one lease, including multi-file installers.
pub(super) struct ConfigEdits {
    aliases: Vec<(PathBuf, usize)>,
    edits: Vec<ConfigEdit>,
}

impl ConfigEdits {
    pub(super) fn open(directory: &Path, names: &[&str]) -> io::Result<Self> {
        check_config_targets(directory, names)?;
        let mut aliases = Vec::new();
        let mut edits: Vec<ConfigEdit> = Vec::new();
        for name in names {
            let path = directory.join(name);
            let held: Vec<_> = edits.iter().filter_map(|edit| edit._lock.clone()).collect();
            let next = ConfigEdit::open_with_leases(&path, &held)?;
            let mut existing = None;
            for (index, edit) in edits.iter().enumerate() {
                if edit.source.is_none() && next.source.is_none() {
                    let aliases = absent_targets_alias(edit, &next).map_err(|error| {
                        io::Error::new(error.kind(), format!(
                            "cannot establish distinct config targets {} and {}: {error}; use accessible, distinct targets before retrying",
                            edit.path.display(), path.display()
                        ))
                    })?;
                    if aliases {
                        return Err(config_alias_error(&edit.path, &path));
                    }
                }
                if same_target(&edit.target, &next.target)? {
                    existing = Some(index);
                    break;
                }
            }
            let index = if let Some(index) = existing {
                index
            } else {
                edits.push(next);
                edits.len() - 1
            };
            aliases.push((path, index));
        }
        Ok(Self { aliases, edits })
    }

    pub(super) fn open_distinct(directory: &Path, names: &[&str]) -> io::Result<Self> {
        let group = Self::open(directory, names)?;
        for (position, (path, index)) in group.aliases.iter().enumerate() {
            if let Some((other, _)) = group.aliases[..position]
                .iter()
                .find(|(_, previous)| previous == index)
            {
                return Err(config_alias_error(other, path));
            }
        }
        Ok(group)
    }

    fn index(&self, path: &Path) -> io::Result<usize> {
        self.aliases
            .iter()
            .find(|(alias, _)| alias == path)
            .map(|(_, index)| *index)
            .ok_or_else(|| io::Error::other("config path was not prepared for editing"))
    }

    pub(super) fn read_to_string(&self, path: &Path) -> io::Result<String> {
        self.edits[self.index(path)?].read_to_string()
    }

    pub(super) fn write(&mut self, path: &Path, contents: impl AsRef<[u8]>) -> io::Result<()> {
        let index = self.index(path)?;
        self.edits[index].write_at(path, contents.as_ref())
    }
}

struct Replacement {
    path: PathBuf,
    target: PathBuf,
    temporary: tempfile::NamedTempFile,
    original: Option<ConfigVersion>,
}

impl Replacement {
    fn prepare(path: &Path, contents: &[u8]) -> io::Result<Self> {
        Self::prepare_with_write(path, |file| file.write_all(contents))
    }

    fn prepare_with_write(
        path: &Path,
        write: impl FnOnce(&mut fs::File) -> io::Result<()>,
    ) -> io::Result<Self> {
        let target = resolved_target(path)?;
        let source = read_source(&target)?;
        Self::prepare_from_source(path, &target, source.as_ref(), write)
    }

    fn prepare_from_source(
        path: &Path,
        target: &Path,
        source: Option<&ConfigSource>,
        write: impl FnOnce(&mut fs::File) -> io::Result<()>,
    ) -> io::Result<Self> {
        let original = source.map(|source| source.version.clone());
        let source = source.map(|source| &source.file);
        let mut temporary = tempfile::Builder::new()
            .prefix(".zynk-config-")
            .suffix(".tmp")
            .make_in(parent(target), |path| {
                crate::platform::create_config_temporary(path, source.is_some())
            })?;
        if let Some(source) = source {
            crate::platform::prepare_config_metadata(source, temporary.as_file())?;
        }
        write(temporary.as_file_mut())?;
        if let Some(source) = source {
            crate::platform::finish_config_metadata(source, temporary.as_file())?;
        }
        temporary.as_file().sync_all()?;
        Ok(Self {
            path: path.to_path_buf(),
            target: target.to_path_buf(),
            temporary,
            original,
        })
    }

    #[cfg(test)]
    fn commit(self) -> io::Result<()> {
        self.publish().map(drop)
    }

    fn publish(self) -> io::Result<fs::File> {
        if !same_target(&resolved_target(&self.path)?, &self.target)?
            || read_source(&self.target)?
                .as_ref()
                .map(|source| &source.version)
                != self.original.as_ref()
        {
            return Err(io::Error::other(format!(
                "cannot update {}: config changed during preparation; retry with the current file",
                self.target.display()
            )));
        }
        self.temporary
            .persist(&self.target)
            .map_err(|error| error.error)
    }
}

#[cfg(test)]
pub(super) mod test_publish_gate {
    use std::path::{Path, PathBuf};
    use std::sync::{mpsc, Mutex};
    struct Gate {
        path: PathBuf,
        ready: mpsc::Sender<()>,
        release: mpsc::Receiver<()>,
    }
    static GATES: Mutex<Vec<Gate>> = Mutex::new(Vec::new());

    pub(crate) fn hold_next(path: &Path) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (ready, observed) = mpsc::channel();
        let (release, held) = mpsc::channel();
        GATES.lock().unwrap().push(Gate {
            path: path.to_path_buf(),
            ready,
            release: held,
        });
        (observed, release)
    }

    pub(super) fn before_publish(path: &Path) {
        let gate = {
            let mut gates = GATES.lock().unwrap();
            gates
                .iter()
                .position(|gate| gate.path == path)
                .map(|index| gates.remove(index))
        };
        if let Some(gate) = gate {
            gate.ready.send(()).unwrap();
            gate.release.recv().unwrap();
        }
    }
}
