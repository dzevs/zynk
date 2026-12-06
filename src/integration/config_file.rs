// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
//! Atomic publication of user integration configuration, not managed assets or registry files.
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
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

pub(super) fn write_config(path: &Path, contents: impl AsRef<[u8]>) -> io::Result<()> {
    Replacement::prepare(path, contents.as_ref())?.commit()
}

// Undo a new configuration publication without removing a supported symbolic link.
pub(super) fn remove_config_target(path: &Path) -> io::Result<()> {
    fs::remove_file(resolve_target(path)?)
}

struct Replacement {
    target: PathBuf,
    temporary: tempfile::NamedTempFile,
    original: Option<crate::platform::ConfigTargetIdentity>,
}

impl Replacement {
    fn prepare(path: &Path, contents: &[u8]) -> io::Result<Self> {
        Self::prepare_with_write(path, |file| file.write_all(contents))
    }

    fn prepare_with_write(
        path: &Path,
        write: impl FnOnce(&mut fs::File) -> io::Result<()>,
    ) -> io::Result<Self> {
        let target = resolve_target(path)?;
        let source = crate::platform::open_config_target(&target)?;
        let original = source
            .as_ref()
            .map(crate::platform::config_target_identity)
            .transpose()?;
        let mut temporary = tempfile::Builder::new()
            .prefix(".zynk-config-")
            .suffix(".tmp")
            .make_in(parent(&target), |path| {
                crate::platform::create_config_temporary(path, source.is_some())
            })?;
        if let Some(source) = &source {
            crate::platform::prepare_config_metadata(source, temporary.as_file())?;
        }
        write(temporary.as_file_mut())?;
        if let Some(source) = &source {
            crate::platform::finish_config_metadata(source, temporary.as_file())?;
        }
        temporary.as_file().sync_all()?;
        Ok(Self {
            target,
            temporary,
            original,
        })
    }

    fn commit(self) -> io::Result<()> {
        let current = crate::platform::open_config_target(&self.target)?;
        if current
            .as_ref()
            .map(crate::platform::config_target_identity)
            .transpose()?
            != self.original
        {
            return Err(io::Error::other(format!(
                "cannot update {}: config changed during preparation; retry with the current file",
                self.target.display()
            )));
        }
        self.temporary
            .persist(&self.target)
            .map(|_| ())
            .map_err(|error| error.error)
    }
}
