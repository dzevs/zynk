// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
use super::*;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

#[test]
fn a2_r5_absent_identical_config_targets_refuse_before_publication() {
    let root = tempfile::tempdir().unwrap();
    for name in ["first", "second"] {
        std::os::unix::fs::symlink("Preferences", root.path().join(name)).unwrap();
    }
    let result = ConfigEdits::open(root.path(), &["first", "second"]);
    assert!(
        result.is_err(),
        "two absent roles sharing one target were admitted"
    );
    let error = result.err().unwrap().to_string();
    assert!(
        error.contains("alias") && error.contains("first") && error.contains("second"),
        "{error}"
    );
    assert!(!root.path().join("Preferences").exists());
    assert_eq!(
        fs::read_link(root.path().join("first")).unwrap(),
        Path::new("Preferences")
    );
    assert_eq!(
        fs::read_link(root.path().join("second")).unwrap(),
        Path::new("Preferences")
    );
}

#[test]
fn a2_r5_absent_case_config_targets_follow_the_native_filesystem() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("Preferences");
    fs::write(&target, b"probe").unwrap();
    let case_insensitive = root.path().join("preferences").exists();
    fs::remove_file(&target).unwrap();
    let first = root.path().join("first");
    let second = root.path().join("second");
    std::os::unix::fs::symlink("Preferences", &first).unwrap();
    std::os::unix::fs::symlink("preferences", &second).unwrap();
    let result = ConfigEdits::open(root.path(), &["first", "second"]);
    if case_insensitive {
        assert!(
            result.is_err(),
            "native case aliases were admitted while absent"
        );
        let error = result.err().unwrap().to_string();
        assert!(error.contains("alias"), "{error}");
        assert!(!target.exists());
    } else {
        let mut edits = result.unwrap();
        edits.write(&first, b"first-exact").unwrap();
        edits.write(&second, b"second-exact").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"first-exact");
        assert_eq!(
            fs::read(root.path().join("preferences")).unwrap(),
            b"second-exact"
        );
    }
    assert_eq!(fs::read_link(first).unwrap(), Path::new("Preferences"));
    assert_eq!(fs::read_link(second).unwrap(), Path::new("preferences"));
}

#[test]
fn a2_config_edit_existing_case_aliases_share_the_lease() {
    case_alias_lease(true);
}

#[test]
fn a2_config_edit_absent_case_aliases_share_the_lease() {
    case_alias_lease(false);
}

fn case_alias_lease(existing: bool) {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("Preferences");
    fs::write(&target, b"last-good").unwrap();
    let spelling = if root.path().join("preferences").exists() {
        "preferences"
    } else {
        "Preferences"
    };
    let alias = root.path().join("alias");
    std::os::unix::fs::symlink(spelling, &alias).unwrap();
    if !existing {
        fs::remove_file(&target).unwrap();
    }
    let held = ConfigEdit::open(&target).unwrap();
    let refused = ConfigEdit::open(&alias);
    assert!(
        refused.is_err(),
        "the same filesystem target acquired two edit leases"
    );
    assert_eq!(refused.err().unwrap().kind(), io::ErrorKind::WouldBlock);
    drop(held);
    let mut next = ConfigEdit::open(&alias).unwrap();
    next.write(b"complete").unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"complete");
}

#[test]
fn a2_config_edit_group_deduplicates_filesystem_case_aliases() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("Preferences");
    fs::write(&target, b"last-good").unwrap();
    let spelling = if root.path().join("preferences").exists() {
        "preferences"
    } else {
        "Preferences"
    };
    let first = root.path().join("first");
    let second = root.path().join("second");
    std::os::unix::fs::symlink("Preferences", &first).unwrap();
    std::os::unix::fs::symlink(spelling, &second).unwrap();
    let mut edits = ConfigEdits::open(root.path(), &["first", "second"]).unwrap();
    edits.write(&first, b"first").unwrap();
    assert_eq!(edits.read_to_string(&second).unwrap(), "first");
    edits.write(&second, b"complete").unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"complete");
}

#[test]
fn a2_config_directory_lease_serializes_edit_groups_not_their_own_siblings() {
    let root = tempfile::tempdir().unwrap();
    let first = root.path().join("first");
    let second = root.path().join("second");
    let mut group = ConfigEdits::open(root.path(), &["first", "second"]).unwrap();
    assert_eq!(
        ConfigEdit::open(&first).err().unwrap().kind(),
        io::ErrorKind::WouldBlock
    );
    assert_eq!(
        ConfigEdit::open(&second).err().unwrap().kind(),
        io::ErrorKind::WouldBlock
    );
    group.write(&first, b"one").unwrap();
    group.write(&second, b"two").unwrap();
    assert_eq!(fs::read(&first).unwrap(), b"one");
    assert_eq!(fs::read(&second).unwrap(), b"two");
    drop(group);
    assert!(ConfigEdit::open(&second).is_ok());
}

#[test]
fn a2_config_edit_refuses_its_private_lease_as_a_config_target() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("preferences");
    fs::write(&target, b"last-good").unwrap();
    drop(ConfigEdit::open(&target).unwrap());
    let alias = root.path().join("alias");
    std::os::unix::fs::symlink(".zynk-config.lock", &alias).unwrap();
    assert!(ConfigEdit::open(&alias).is_err());
    if root.path().join(".ZYNK-CONFIG.LOCK").exists() {
        fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(".ZYNK-CONFIG.LOCK", &alias).unwrap();
        assert!(ConfigEdit::open(&alias).is_err());
    }
    assert_eq!(
        fs::read(root.path().join(".zynk-config.lock")).unwrap(),
        b""
    );
    assert_eq!(fs::read(&target).unwrap(), b"last-good");
}

#[test]
fn a2_config_edit_lease_is_shared_by_symlink_aliases_and_stays_private() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("preferences");
    let first = root.path().join("first");
    let second = root.path().join("second");
    fs::write(&target, b"last-good").unwrap();
    std::os::unix::fs::symlink("preferences", &first).unwrap();
    std::os::unix::fs::symlink("preferences", &second).unwrap();
    let held = ConfigEdit::open(&first).unwrap();
    let error = match ConfigEdit::open(&second) {
        Ok(_) => panic!("alias bypassed the lease"),
        Err(error) => error,
    };
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(held.read_to_string().unwrap(), "last-good");
    drop(held);
    let mut next = ConfigEdit::open(&second).unwrap();
    next.write(b"next").unwrap();
    assert_eq!(fs::read(&first).unwrap(), b"next");
    let locks: Vec<_> = fs::read_dir(root.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "lock")
        })
        .collect();
    assert_eq!(locks.len(), 1);
    let metadata = fs::symlink_metadata(&locks[0]).unwrap();
    assert!(metadata.is_file());
    assert_eq!(
        (metadata.len(), metadata.nlink(), metadata.mode() & 0o7777),
        (0, 1, 0o600)
    );
}

#[test]
fn a2_config_edit_set_deduplicates_aliases_but_rechecks_the_used_link() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("preferences");
    let first = root.path().join("first");
    let second = root.path().join("second");
    fs::write(&target, b"before").unwrap();
    std::os::unix::fs::symlink("preferences", &first).unwrap();
    std::os::unix::fs::symlink("preferences", &second).unwrap();
    let mut edits = ConfigEdits::open(root.path(), &["first", "second"]).unwrap();
    edits.write(&first, b"first-write").unwrap();
    assert_eq!(edits.read_to_string(&second).unwrap(), "first-write");
    edits.write(&second, b"second-write").unwrap();
    let other = root.path().join("unrelated");
    fs::write(&other, b"do not touch").unwrap();
    fs::remove_file(&second).unwrap();
    std::os::unix::fs::symlink("unrelated", &second).unwrap();
    assert!(edits.write(&second, b"must refuse").is_err());
    assert_eq!(fs::read(target).unwrap(), b"second-write");
    assert_eq!(fs::read(other).unwrap(), b"do not touch");
}

#[test]
fn a2_config_edit_lock_refuses_symlink_and_hard_link_substitution() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("preferences");
    fs::write(&target, b"last-good").unwrap();
    drop(ConfigEdit::open(&target).unwrap());
    let lock = fs::read_dir(root.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.extension()
                .is_some_and(|extension| extension == "lock")
        })
        .unwrap();
    let other = root.path().join("unrelated");
    fs::write(&other, b"do not touch").unwrap();
    fs::remove_file(&lock).unwrap();
    std::os::unix::fs::symlink(&other, &lock).unwrap();
    assert!(ConfigEdit::open(&target).is_err());
    fs::remove_file(&lock).unwrap();
    fs::hard_link(&other, &lock).unwrap();
    assert!(ConfigEdit::open(&target).is_err());
    fs::remove_file(&lock).unwrap();
    fs::write(&lock, b"not an empty lease").unwrap();
    fs::set_permissions(&lock, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(ConfigEdit::open(&target).is_err());
    assert_eq!(fs::read(target).unwrap(), b"last-good");
    assert_eq!(fs::read(other).unwrap(), b"do not touch");
}

#[test]
fn a2_config_edit_missing_parent_cannot_publish_over_a_new_file() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("absent/preferences");
    let mut edit = ConfigEdit::open(&target).unwrap();
    assert!(edit.original_bytes().is_none());
    fs::create_dir(target.parent().unwrap()).unwrap();
    fs::write(&target, b"new owner").unwrap();
    assert!(edit.write(b"stale absence").is_err());
    assert_eq!(fs::read(target).unwrap(), b"new owner");
}

#[test]
fn a2_config_commit_refuses_a_changed_target_or_newly_appeared_file() {
    for change in ["mode", "replace", "write", "remove", "appear"] {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("config");
        if change != "appear" {
            fs::write(&target, b"last-good").unwrap();
            fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
        }
        let staged = Replacement::prepare(&target, b"staged").unwrap();
        let temporary = staged.temporary.path().to_path_buf();
        match change {
            "mode" => fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap(),
            "replace" => {
                let replacement = dir.path().join("replacement");
                fs::write(&replacement, b"new-owner").unwrap();
                fs::rename(replacement, &target).unwrap();
            }
            "write" => fs::write(&target, b"new-owner-in-place").unwrap(),
            "remove" => fs::remove_file(&target).unwrap(),
            "appear" => fs::write(&target, b"appeared").unwrap(),
            _ => unreachable!(),
        }
        let contents = fs::read(&target).ok();
        let metadata = fs::metadata(&target)
            .ok()
            .map(|m| (m.dev(), m.ino(), m.mode(), m.uid(), m.gid()));
        assert!(staged.commit().is_err(), "must refuse {change}");
        assert_eq!(fs::read(&target).ok(), contents, "{change}");
        assert_eq!(
            fs::metadata(&target)
                .ok()
                .map(|m| (m.dev(), m.ino(), m.mode(), m.uid(), m.gid())),
            metadata,
            "{change}"
        );
        assert!(
            !temporary.exists(),
            "only owned staging is removed: {change}"
        );
    }
}

#[test]
fn staging_is_exact_and_owned_cleanup_never_removes_the_target_or_another_file() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("config");
    let unrelated = dir.path().join(".zynk-config-unrelated.tmp");
    fs::write(&target, b"last-good").unwrap();
    fs::write(&unrelated, b"unrelated").unwrap();
    let staged = Replacement::prepare(&target, b"complete").unwrap();
    let temporary = staged.temporary.path().to_path_buf();
    assert_eq!(fs::read(&target).unwrap(), b"last-good");
    assert_eq!(fs::read(&temporary).unwrap(), b"complete");
    drop(staged);
    assert!(!temporary.exists());
    assert_eq!(fs::read(&target).unwrap(), b"last-good");
    let failed = Replacement::prepare_with_write(&target, |file| {
        file.write_all(b"partial")?;
        Err(io::Error::other("injected before replace"))
    });
    assert!(failed.is_err());
    assert_eq!(fs::read(&target).unwrap(), b"last-good");
    let staged = Replacement::prepare(&target, b"complete").unwrap();
    fs::remove_file(staged.temporary.path()).unwrap();
    assert_eq!(staged.commit().unwrap_err().kind(), io::ErrorKind::NotFound);
    assert_eq!(fs::read(&target).unwrap(), b"last-good");
    assert_eq!(fs::read(unrelated).unwrap(), b"unrelated");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn concurrent_writers_publish_only_complete_bytes_and_clean_only_their_staging() {
    for (fail_second, linked) in [(false, false), (true, false), (false, true), (true, true)] {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("config");
        if linked {
            fs::write(dir.path().join("resolved"), b"last-good").unwrap();
            std::os::unix::fs::symlink("resolved", &target).unwrap();
        } else {
            fs::write(&target, b"last-good").unwrap();
        }
        let (a_ready_tx, a_ready_rx) = std::sync::mpsc::channel();
        let (release_a_tx, release_a_rx) = std::sync::mpsc::channel();
        let (b_ready_tx, b_ready_rx) = std::sync::mpsc::channel();
        let (release_b_tx, release_b_rx) = std::sync::mpsc::channel();
        let a_target = target.clone();
        let a = std::thread::spawn(move || -> io::Result<()> {
            let staged = Replacement::prepare(&a_target, b"writer-A-complete")?;
            a_ready_tx
                .send(staged.temporary.as_file().metadata()?.ino())
                .map_err(io::Error::other)?;
            release_a_rx.recv().map_err(io::Error::other)?;
            staged.commit()
        });
        let a_inode = a_ready_rx.recv().unwrap();
        let b_target = target.clone();
        let b = std::thread::spawn(move || -> io::Result<()> {
            let staged = Replacement::prepare_with_write(&b_target, |file| {
                file.write_all(b"writer-B-")?;
                b_ready_tx
                    .send(file.metadata()?.ino())
                    .map_err(io::Error::other)?;
                release_b_rx.recv().map_err(io::Error::other)?;
                if fail_second {
                    return Err(io::Error::other("injected writer B failure"));
                }
                file.write_all(b"complete")
            })?;
            staged.commit()
        });
        let b_inode = b_ready_rx.recv().unwrap();
        let before = fs::read(&target).unwrap();
        release_a_tx.send(()).unwrap();
        let a_result = a.join().unwrap();
        let while_b_is_partial = fs::read(&target).unwrap();
        release_b_tx.send(()).unwrap();
        let b_result = b.join().unwrap();
        assert_ne!(a_inode, b_inode);
        assert_eq!(before, b"last-good");
        a_result.unwrap();
        assert_eq!(while_b_is_partial, b"writer-A-complete");
        let error = b_result.unwrap_err().to_string();
        assert!(
            error.contains(if fail_second {
                "injected writer B failure"
            } else {
                "config changed during preparation"
            }),
            "{error}"
        );
        assert_eq!(fs::read(&target).unwrap(), b"writer-A-complete");
        assert_eq!(
            fs::read_dir(dir.path()).unwrap().count(),
            if linked { 2 } else { 1 }
        );
    }
}

#[test]
fn relative_absolute_and_dangling_links_keep_their_targets_and_cycles_refuse() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("preferences");
    let intermediate = dir.path().join("intermediate");
    let entry = dir.path().join("config");
    std::os::unix::fs::symlink(&target, &intermediate).unwrap();
    std::os::unix::fs::symlink("intermediate", &entry).unwrap();
    write_config(&entry, b"first").unwrap();
    write_config(&entry, b"second").unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"second");
    assert_eq!(fs::read_link(&entry).unwrap(), Path::new("intermediate"));
    assert_eq!(fs::read_link(&intermediate).unwrap(), target);
    let alias = dir.path().join("alias");
    fs::hard_link(&target, &alias).unwrap();
    assert!(write_config(&entry, b"must not replace")
        .unwrap_err()
        .to_string()
        .contains("multiple hard links"));
    assert_eq!(fs::read(&alias).unwrap(), b"second");
    let cycle = dir.path().join("cycle");
    std::os::unix::fs::symlink("cycle", &cycle).unwrap();
    assert!(write_config(&cycle, b"must not replace").is_err());
    assert_eq!(fs::read_link(&cycle).unwrap(), Path::new("cycle"));
    assert!(write_config(dir.path(), b"not a regular file").is_err());
}

#[test]
fn replacement_keeps_mode_and_ownership_and_fresh_configs_keep_create_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("config");
    for mode in [0o640, 0o6750] {
        fs::write(&target, b"before").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(mode)).unwrap();
        let prior = fs::metadata(&target).unwrap();
        write_config(&target, b"after").unwrap();
        let current = fs::metadata(&target).unwrap();
        assert_ne!(prior.ino(), current.ino());
        assert_eq!(
            (current.mode(), current.uid(), current.gid()),
            (prior.mode(), prior.uid(), prior.gid()),
            "mode {mode:o}"
        );
    }
    let ordinary = dir.path().join("ordinary");
    let fresh = dir.path().join("fresh");
    fs::write(&ordinary, b"normal creation").unwrap();
    write_config(&fresh, b"atomic creation").unwrap();
    assert_eq!(
        fs::metadata(ordinary).unwrap().mode(),
        fs::metadata(fresh).unwrap().mode()
    );
}

#[test]
fn commit_rechecks_a_new_hard_link_before_replacing_anything() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("config");
    fs::write(&target, b"last-good").unwrap();
    let staged = Replacement::prepare(&target, b"complete").unwrap();
    fs::hard_link(&target, dir.path().join("alias")).unwrap();
    assert!(staged
        .commit()
        .unwrap_err()
        .to_string()
        .contains("multiple hard links"));
    assert_eq!(fs::read(&target).unwrap(), b"last-good");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn exclusive_native_temporary_creation_never_truncates_an_existing_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("collision");
    fs::write(&path, b"unrelated").unwrap();
    for private in [false, true] {
        assert_eq!(
            crate::platform::create_config_temporary(&path, private)
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(&path).unwrap(), b"unrelated");
    }
}
