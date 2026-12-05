// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
use super::*;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

fn chmod(path: &Path, args: &[&str]) {
    let output = std::process::Command::new("/bin/chmod")
        .args(args)
        .arg(path)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

fn acl_lines(path: &Path) -> String {
    let output = std::process::Command::new("/bin/ls")
        .arg("-le")
        .arg(path)
        .env("LC_ALL", "C")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .skip(1)
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn config_staging_preserves_extended_acl_xattrs_owner_and_mode() {
    let dir = tempfile::tempdir().unwrap();
    chmod(dir.path(), &["-N"]);
    let path = dir.path().join("source");
    let source = File::create(&path).unwrap();
    source
        .set_permissions(std::fs::Permissions::from_mode(0o640))
        .unwrap();
    chmod(&path, &["+a", "everyone allow read"]);
    let name = c"com.zynk.a2-config";
    let value = b"preserve\0binary";
    assert_eq!(
        unsafe {
            libc::fsetxattr(
                source.as_raw_fd(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
                0,
            )
        },
        0
    );
    let staging = dir.path().join("staging");
    let destination = create_config_temporary(&staging, true).unwrap();
    crate::platform::prepare_config_metadata(&source, &destination).unwrap();
    let original_acl = acl_lines(&path);
    assert!(
        original_acl.contains("everyone allow read"),
        "{original_acl}"
    );
    assert_eq!(acl_lines(&staging), original_acl);
    let mut actual = [0u8; 64];
    let length = unsafe {
        libc::fgetxattr(
            destination.as_raw_fd(),
            name.as_ptr(),
            actual.as_mut_ptr().cast(),
            actual.len(),
            0,
            0,
        )
    };
    assert_eq!(
        length,
        value.len() as isize,
        "{}",
        io::Error::last_os_error()
    );
    assert_eq!(&actual[..length as usize], value);
    let original = source.metadata().unwrap();
    let copied = destination.metadata().unwrap();
    assert_eq!(
        (copied.mode(), copied.uid(), copied.gid()),
        (original.mode(), original.uid(), original.gid())
    );
}

#[test]
fn config_staging_suppresses_inherited_acl_before_any_content() {
    let dir = tempfile::tempdir().unwrap();
    chmod(dir.path(), &["-N"]);
    let source = File::create(dir.path().join("source")).unwrap();
    source
        .set_permissions(std::fs::Permissions::from_mode(0o640))
        .unwrap();
    chmod(
        dir.path(),
        &["+a", "everyone allow read,file_inherit,directory_inherit"],
    );
    let normal = dir.path().join("normal");
    let _normal = create_config_temporary(&normal, false).unwrap();
    assert!(acl_lines(&normal).contains("everyone"));
    let staging = dir.path().join("staging");
    let destination = create_config_temporary(&staging, true).unwrap();
    assert!(!acl_lines(&staging).contains("everyone"));
    assert_eq!(destination.metadata().unwrap().mode() & 0o077, 0);
    crate::platform::prepare_config_metadata(&source, &destination).unwrap();
    assert!(!acl_lines(&staging).contains("everyone"));
    assert_eq!(destination.metadata().unwrap().mode() & 0o777, 0o640);
}
