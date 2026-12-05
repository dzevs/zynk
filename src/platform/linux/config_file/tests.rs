// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
use super::*;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

fn set(file: &File, name: &CStr, bytes: &[u8]) {
    assert_eq!(
        unsafe {
            libc::fsetxattr(
                file.as_raw_fd(),
                name.as_ptr(),
                bytes.as_ptr().cast(),
                bytes.len(),
                0,
            )
        },
        0,
        "{}",
        io::Error::last_os_error()
    );
}

fn read(file: &File, name: &CStr) -> Result<Vec<u8>, i32> {
    let mut bytes = [0u8; 512];
    let length = unsafe {
        libc::fgetxattr(
            file.as_raw_fd(),
            name.as_ptr(),
            bytes.as_mut_ptr().cast(),
            bytes.len(),
        )
    };
    if length < 0 {
        return Err(io::Error::last_os_error().raw_os_error().unwrap());
    }
    Ok(bytes[..length as usize].to_vec())
}

fn acl() -> Vec<u8> {
    // Linux UAPI posix_acl_xattr.h: LE version 2, then tag/perm/id entries.
    let mut bytes = 2u32.to_le_bytes().to_vec();
    for (tag, permission, id) in [
        (1u16, 6u16, u32::MAX),
        (2, 4, 65534),
        (4, 0, u32::MAX),
        (16, 4, u32::MAX),
        (32, 0, u32::MAX),
    ] {
        bytes.extend(tag.to_le_bytes());
        bytes.extend(permission.to_le_bytes());
        bytes.extend(id.to_le_bytes());
    }
    bytes
}

#[test]
fn config_staging_preserves_posix_acl_xattrs_owner_and_mode() {
    let dir = tempfile::tempdir().unwrap();
    let source = File::create(dir.path().join("source")).unwrap();
    let acl = acl();
    set(&source, c"system.posix_acl_access", &acl);
    set(&source, c"user.zynk.a2-config", b"preserve\0binary");
    let destination = create_config_temporary(&dir.path().join("staging"), true).unwrap();
    crate::platform::prepare_config_metadata(&source, &destination).unwrap();
    assert_eq!(read(&destination, c"system.posix_acl_access").unwrap(), acl);
    assert_eq!(
        read(&destination, c"user.zynk.a2-config").unwrap(),
        b"preserve\0binary"
    );
    let original = source.metadata().unwrap();
    let copied = destination.metadata().unwrap();
    assert_eq!(
        (copied.mode(), copied.uid(), copied.gid()),
        (original.mode(), original.uid(), original.gid())
    );
}

#[test]
fn config_staging_drops_inherited_grants_absent_on_the_source() {
    let dir = tempfile::tempdir().unwrap();
    let source = File::create(dir.path().join("source")).unwrap();
    source
        .set_permissions(std::fs::Permissions::from_mode(0o640))
        .unwrap();
    let directory = File::open(dir.path()).unwrap();
    set(&directory, c"system.posix_acl_default", &acl());
    let destination = create_config_temporary(&dir.path().join("staging"), true).unwrap();
    assert!(!read(&destination, c"system.posix_acl_access")
        .unwrap()
        .is_empty());
    assert_eq!(destination.metadata().unwrap().mode() & 0o077, 0);
    set(&destination, c"user.leftover", b"not in source");
    crate::platform::prepare_config_metadata(&source, &destination).unwrap();
    assert_eq!(
        read(&destination, c"system.posix_acl_access"),
        Err(libc::ENODATA)
    );
    assert_eq!(read(&destination, c"user.leftover"), Err(libc::ENODATA));
    assert_eq!(destination.metadata().unwrap().mode() & 0o777, 0o640);
}
