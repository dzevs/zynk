use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

#[cfg(target_os = "linux")]
pub(crate) mod fd_pressure;

pub(crate) struct TestTempDir {
    _owner: tempfile::TempDir,
    path: PathBuf,
}

impl TestTempDir {
    pub(crate) fn new() -> Self {
        let owner = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        // Keep tempfile's cleanup ownership, but do not pass its lexical
        // path (such as Darwin's /var alias) to the service under test.
        let path = owner.path().canonicalize().unwrap();
        Self {
            _owner: owner,
            path,
        }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}
