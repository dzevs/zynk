//! Owner-authored, reviewed atomic bundle relocation; no CLI or legacy discovery.
use super::db::printable_path;
use std::path::{Path, PathBuf};
#[path = "cutover/rename.rs"]
mod rename;
#[cfg(test)]
use super::db::block_on;
#[cfg(test)]
use sqlx::{sqlite::SqliteConnectOptions, Connection, Executor, SqliteConnection};

/// Backup-target suffix base. The final name is `<db>.wrapper-backup-<N>` where
/// `N` is the smallest non-negative integer with no existing file — DETERMINISTIC
/// (no `Date.now`/timestamp), so tests are reproducible.
const BACKUP_SUFFIX: &str = "wrapper-backup";

const MAX_BACKUP_SLOTS: u32 = 10_000;

/// The SQLite file bundle: the main file plus the sidecars that must travel with it. A rollback
/// `-journal` (hot, or PERSIST-mode inactive) and a `-wal` hold data; `-shm` is coordination state
/// but must not be stranded either (Gate-3 round 3: a left-behind journal made the native path
/// unusable — the orphan-sidecar guard correctly refuses to initialize beside it).
const BUNDLE_SUFFIXES: &[&str] = &["-journal", "-wal", "-shm"];

/// Outcome of a non-destructive relocate (for tests + reporting).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelocateOutcome {
    pub moved_from: PathBuf,
    pub moved_to: PathBuf,
    /// The bundle members that moved, as suffixes (`""` = the main file).
    pub members: Vec<&'static str>,
}

/// Compute the first free `<path>.wrapper-backup-<N>` slot (deterministic). A slot is a DIRECTORY
/// that holds the whole bundle under the members' own names (`<slot>/zynk.db`, `<slot>/zynk.db-wal`
/// …), so SQLite can open the backup in place; it is free only when NO entry of any kind exists at
/// that name (a dangling symlink included). Reserving the slot is one atomic `mkdir`, which claims
/// every member name at once — flat per-file renames could never reserve four names together
/// (Gate-3 round 4, SENT-R4-CUTOVER-002). An inspection error is not "free": it fails closed.
/// Production goes through [`relocate_bundle_with`]; this wrapper serves the tests.
#[cfg(test)]
fn next_backup_path(path: &Path) -> Result<PathBuf, String> {
    next_backup_path_with(path, &BundleInspect::real())
}

fn next_backup_path_with(path: &Path, inspect: &BundleInspect<'_>) -> Result<PathBuf, String> {
    let base = path.as_os_str().to_owned();
    for n in 0..MAX_BACKUP_SLOTS {
        let mut candidate = base.clone();
        candidate.push(format!(".{BACKUP_SUFFIX}-{n}"));
        let candidate = PathBuf::from(candidate);
        if !inspect.present(&candidate)? {
            return Ok(candidate);
        }
    }
    // Pathological fallback (10k existing backups): append a process-unique id.
    let mut candidate = base;
    candidate.push(format!(
        ".{BACKUP_SUFFIX}-{}",
        crate::core::message::new_prefixed_id("n")
    ));
    Ok(PathBuf::from(candidate))
}

/// The two inspections a relocation decides on, injectable so tests can model I/O failures the
/// build machine cannot produce (Codex Gate-2 R20: an EIO on a member's metadata must never read
/// as "absent", and a slot that cannot be listed completely must never read as "clean").
struct BundleInspect<'a> {
    /// Does a directory entry of any kind exist at the path? `Err` for anything but NotFound.
    entry: &'a dyn Fn(&Path) -> std::io::Result<bool>,
    /// Every entry of the directory; `Err` when the listing or any entry cannot be read.
    list: &'a dyn Fn(&Path) -> std::io::Result<Vec<PathBuf>>,
}

/// Only NotFound means absent; a dangling symlink is present; any other error is the caller's to
/// fail closed on (`exists` follows links and swallows errors — never on a decision path).
fn entry_present(path: &Path) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

/// The identity of a directory entry — the entry itself, links included: device + inode. `None`
/// when it cannot be read; the custody check treats that as "not the member that left the source"
/// (fail closed), never as a pass.
type FileIdentity = (u64, u64);

fn entry_identity(path: &Path) -> Option<FileIdentity> {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path)
        .ok()
        .map(|meta| (meta.dev(), meta.ino()))
}

fn list_dir(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        entries.push(entry?.path());
    }
    Ok(entries)
}

/// Move the SQLite bundle at `path` (main file + every existing `-journal`/`-wal`/`-shm`) aside to
/// the next free backup slot, NON-DESTRUCTIVELY and all-or-nothing: every target is checked before
/// the first rename, sidecars move first and the main file last, and any failure moves the members
/// already relocated back and reports an error — never a "success" with a stranded member, never an
/// overwritten backup.
pub fn relocate_aside(path: &Path) -> Result<RelocateOutcome, String> {
    // Operate on the SQLite-effective path — the final symlink chain resolved, exactly as
    // inspection classifies it — so what the guards refuse (e.g. a nonempty `-wal` beside a link's
    // absent target) is what relocation moves; the link itself stays in place.
    let effective = crate::store::db::sqlite_effective_path(path)
        .map_err(|e| format!("zynk: cannot resolve {}: {e}", printable_path(path)))?;
    relocate_bundle(&effective, &mut |from, to| {
        move_no_replace(from, to).map_err(|err| err.to_string())
    })
}

/// Test-only convenience: does a directory entry of any kind exist at `path`? Production decision
/// paths use [`entry_present`], which fails closed on inspection errors.
#[cfg(test)]
fn entry_exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// Move `from` to `to` in ONE atomic step that never replaces an existing entry at `to` (a
/// dangling symlink included). A competitor that appears between
/// the preflight and the move fails the move with `AlreadyExists` (the bundle rolls back), never
/// an overwrite. Where the kernel or the filesystem does not provide the primitive the member is
/// refused with an actionable error: a two-step move (link or copy, then unlink of the source
/// NAME) cannot be made safe against a writer that atomically replaces the source or the target
/// between the steps — it deletes the newcomer or loses the original — so it is not offered at
/// all (Gate-3 round 3). What is at the source name at the instant of the move is what moves; a
/// writer replacing the source afterwards keeps its file at the source, and nothing else is ever
/// deleted.
fn move_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    move_no_replace_with(from, to, &rename::atomic_rename_noreplace)
}

fn move_no_replace_with(
    from: &Path,
    to: &Path,
    rename: &dyn Fn(&Path, &Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    match rename(from, to) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Err(err),
        Err(err) if primitive_unavailable(&err) => Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            format!(
                "no atomic no-replace move is available on this filesystem ({err}); move the \
                 bundle aside manually"
            ),
        )),
        Err(err) => Err(err),
    }
}

/// The kernel primitive exists but this kernel or filesystem does not provide it (as opposed
/// to an ordinary permission or I/O failure, which keeps its own cause).
fn primitive_unavailable(err: &std::io::Error) -> bool {
    if matches!(
        err.kind(),
        std::io::ErrorKind::Unsupported | std::io::ErrorKind::InvalidInput
    ) {
        return true;
    }
    // ENOTSUP and EOPNOTSUPP share a value on Linux: compare, don't match (a `matches!` listing
    // both would be an unreachable pattern).
    err.raw_os_error().is_some_and(|code| {
        [libc::ENOSYS, libc::ENOTSUP, libc::EOPNOTSUPP, libc::EXDEV].contains(&code)
    })
}

fn relocate_bundle(
    path: &Path,
    mover: &mut dyn FnMut(&Path, &Path) -> Result<(), String>,
) -> Result<RelocateOutcome, String> {
    relocate_bundle_with(path, mover, &BundleInspect::real())
}

fn relocate_bundle_with(
    path: &Path,
    mover: &mut dyn FnMut(&Path, &Path) -> Result<(), String>,
    inspect: &BundleInspect<'_>,
) -> Result<RelocateOutcome, String> {
    let slot = next_backup_path_with(path, inspect)?;
    let Some(file_name) = path.file_name() else {
        return Err(format!(
            "zynk: cannot relocate {}: not a file path",
            printable_path(path)
        ));
    };
    let member_name = |suffix: &str| {
        let mut name = file_name.to_os_string();
        name.push(suffix);
        name
    };
    // Plan: every bundle ENTRY beside the path (a dangling sidecar link is an entry SQLite would
    // open by name, so it moves too — `exists` follows links and skipped it, Gate-3 round 4);
    // sidecars first, the main file last. A main file is not required: orphan sidecars beside an
    // absent path are relocated too; only an entirely empty bundle is an error.
    let mut plan: Vec<(PathBuf, PathBuf, &'static str)> = Vec::new();
    for suffix in BUNDLE_SUFFIXES {
        let member = sidecar(path, suffix);
        if inspect.present(&member)? {
            plan.push((member, slot.join(member_name(suffix)), suffix));
        }
    }
    if inspect.present(path)? {
        plan.push((path.to_path_buf(), slot.join(member_name("")), ""));
    }
    if plan.is_empty() {
        return Err(format!(
            "zynk: nothing to relocate — no database at {}",
            printable_path(path)
        ));
    }
    // Reserve the slot: one atomic mkdir claims every member name; an entry that appeared since
    // the scan (a competitor, a dangling link) makes it fail — refuse, never replace.
    if let Err(err) = create_private_dir(&slot) {
        return Err(format!(
            "zynk: refusing to use backup slot {}: {err}; nothing was relocated",
            printable_path(&slot)
        ));
    }
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut identities: Vec<FileIdentity> = Vec::new();
    let mut failure = None;
    for (from, to, _) in &plan {
        // The source entry's identity, captured before its move: custody is verified against it
        // after the moves (a competitor renamed over the moved member inside the slot would
        // otherwise pass a name-only check, Gate-3 round 5). No identity, no move: fail closed.
        let Some(identity) = entry_identity(from) else {
            failure = Some(format!(
                "could not read the identity of {} before moving it",
                printable_path(from)
            ));
            break;
        };
        if let Err(err) = mover(from, to) {
            failure = Some(format!(
                "could not move {} -> {}: {err}",
                printable_path(from),
                printable_path(to)
            ));
            break;
        }
        moved.push((from.clone(), to.clone()));
        identities.push(identity);
    }
    // Custody FIRST, for every member that moved, before any other verification and before any
    // rollback: a member replaced or removed inside the slot after its move is not ours. It is
    // never claimed and never moved back over the source name (its original bytes were displaced
    // by the other writer's own action; zynk deleted nothing) — whichever check fails first
    // (Gate-3 round 5, ARB-DA4-CUSTODY-ROLLBACK-001).
    let displaced: Vec<PathBuf> = moved
        .iter()
        .zip(identities.iter())
        .filter(|((_, to), before)| entry_identity(to).as_ref() != Some(*before))
        .map(|((_, to), _)| to.clone())
        .collect();
    // The slot must hold exactly the members that were moved: an entry someone else created
    // inside it means the backup is not this bundle — refuse and roll back. A slot that cannot be
    // listed completely is not known to be clean: that is a failure too, never "clean".
    if failure.is_none() {
        failure = match unexpected_slot_entry(&slot, &moved, inspect) {
            Ok(None) => None,
            Ok(Some(unexpected)) => Some(format!(
                "an entry that is not a bundle member appeared in the backup slot: {}",
                printable_path(&unexpected)
            )),
            Err(err) => Some(format!(
                "the backup slot {} could not be verified after the move ({err})",
                printable_path(&slot)
            )),
        };
    }
    // The source must hold no bundle member any more: a writer that created a sidecar beside the
    // main after the plan was built (and before the main moved) would otherwise split the bundle
    // — the main in the slot, a data-bearing WAL at the source — behind a "complete" backup
    // (Gate-3 round 5, WARDEN-09F-CUSTODY-001). The rescan fails closed like the plan did.
    if failure.is_none() {
        for suffix in BUNDLE_SUFFIXES.iter().chain(std::iter::once(&"")) {
            let member = sidecar(path, suffix);
            match inspect.present(&member) {
                Ok(false) => {}
                Ok(true) => {
                    failure = Some(format!(
                        "a bundle member is present at the source after the move ({}); the bundle \
                         is not complete in the backup",
                        printable_path(&member)
                    ));
                    break;
                }
                Err(err) => {
                    failure = Some(err);
                    break;
                }
            }
        }
    }
    if !displaced.is_empty() {
        let custody = format!(
            "a member of the backup slot is missing, was replaced by another writer, or could not be \
             identified after it was moved ({}); its original bytes are not known to be in the backup \
             (a replaced member's bytes were displaced by that writer; an unreadable identity is an \
             I/O condition, not proof of a writer)",
            displaced
                .iter()
                .map(|p| printable_path(p))
                .collect::<Vec<_>>()
                .join(", ")
        );
        failure = Some(match failure {
            Some(other) => format!("{other}; {custody}"),
            None => custody,
        });
    }
    let Some(failure) = failure else {
        return Ok(RelocateOutcome {
            moved_from: path.to_path_buf(),
            moved_to: slot,
            members: plan.iter().map(|(_, _, suffix)| *suffix).collect(),
        });
    };
    let mut message = format!("zynk: {failure}; nothing was relocated");
    let mut not_restored = Vec::new();
    for (from, to) in moved.iter().rev() {
        if displaced.contains(to) {
            not_restored.push(format!(
                "{} (missing or replaced by another writer; not moved back)",
                printable_path(from)
            ));
            continue;
        }
        if let Err(restore_err) = mover(to, from) {
            not_restored.push(format!("{} ({restore_err})", printable_path(from)));
        }
    }
    if not_restored.is_empty() {
        let _ = std::fs::remove_dir(&slot);
    } else {
        message.push_str(&format!(
            " — WARNING: these members could not be moved back and now live under {}: {}",
            printable_path(&slot),
            not_restored.join(", ")
        ));
    }
    Err(message)
}

/// Create the backup slot directory atomically (fails when ANY entry exists at that name). It is
/// created owner-only (mode 0700), and the post-move member check is the guard against an entry
/// someone else adds (Gate-3 round 5).
fn create_private_dir(slot: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let mut builder = std::fs::DirBuilder::new();
    builder.mode(0o700);
    builder.create(slot)
}

/// An entry in the slot that is not one of the members just moved there; `Err` when the slot
/// cannot be listed completely (the caller treats that as a failure, never as clean).
fn unexpected_slot_entry(
    slot: &Path,
    moved: &[(PathBuf, PathBuf)],
    inspect: &BundleInspect<'_>,
) -> std::io::Result<Option<PathBuf>> {
    Ok((inspect.list)(slot)?
        .into_iter()
        .find(|path| !moved.iter().any(|(_, to)| to == path)))
}

fn sidecar(path: &Path, ext: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(ext);
    PathBuf::from(s)
}

impl BundleInspect<'static> {
    fn real() -> Self {
        Self {
            entry: &entry_present,
            list: &list_dir,
        }
    }
}

impl BundleInspect<'_> {
    fn present(&self, path: &Path) -> Result<bool, String> {
        (self.entry)(path).map_err(|err| {
            format!(
                "zynk: cannot inspect {}: {err}; nothing was relocated",
                printable_path(path)
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn tmp_home(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "zynk-cutover-{tag}-{}-{}",
            std::process::id(),
            crate::core::message::new_prefixed_id("h")
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn concurrent_no_replace_moves_preserve_the_losing_source() {
        let dir = tmp_home("move-contended");
        let sources = [dir.join("first"), dir.join("second")];
        let to = dir.join("winner");
        for (index, from) in sources.iter().enumerate() {
            std::fs::write(from, [index as u8]).unwrap();
        }
        let start = std::sync::Barrier::new(2);
        let results = std::thread::scope(|scope| {
            let workers = sources.each_ref().map(|from| {
                let (to, start) = (&to, &start);
                scope.spawn(move || {
                    start.wait();
                    move_no_replace(from, to)
                })
            });
            workers.map(|worker| worker.join().unwrap())
        });
        let winner = std::fs::read(&to).unwrap()[0] as usize;
        let loser = 1 - winner;
        assert!(results[winner].is_ok());
        assert_eq!(
            results[loser].as_ref().unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists
        );
        assert!(!sources[winner].exists());
        assert_eq!(std::fs::read(&sources[loser]).unwrap(), [loser as u8]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn next_backup_path_is_deterministic_and_increments() {
        let dir = tmp_home("backup-name");
        let db = dir.join("zynk.db");
        std::fs::write(&db, b"x").unwrap();
        let first = next_backup_path(&db).unwrap();
        assert_eq!(first, db.with_file_name("zynk.db.wrapper-backup-0"));
        // Once slot 0 exists, the next call picks slot 1.
        std::fs::write(&first, b"y").unwrap();
        assert_eq!(
            next_backup_path(&db).unwrap(),
            db.with_file_name("zynk.db.wrapper-backup-1")
        );
        std::fs::remove_dir_all(dir).ok();
    }

    fn bundle_member(path: &Path, suffix: &str) -> PathBuf {
        let mut s = path.as_os_str().to_owned();
        s.push(suffix);
        PathBuf::from(s)
    }

    /// A foreign WAL-mode database whose committed rows are still in a nonempty `-wal` (main +
    /// `-wal` copied out from under a live holder), no `-shm`.
    fn plant_foreign_wal_pair(path: &Path) {
        let src = path.with_file_name("wal-source.db");
        let holder = block_on(async {
            let mut conn = SqliteConnection::connect_with(
                &SqliteConnectOptions::new()
                    .filename(&src)
                    .create_if_missing(true)
                    .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal),
            )
            .await?;
            conn.execute(
                "CREATE TABLE projects (id TEXT PRIMARY KEY); INSERT INTO projects VALUES ('p')",
            )
            .await?;
            Ok::<SqliteConnection, crate::store::db::DbError>(conn)
        })
        .unwrap();
        std::fs::copy(&src, path).unwrap();
        std::fs::copy(bundle_member(&src, "-wal"), bundle_member(path, "-wal")).unwrap();
        drop(holder);
        assert!(
            std::fs::metadata(bundle_member(path, "-wal"))
                .unwrap()
                .len()
                > 0
        );
    }

    #[test]
    fn a_member_planted_in_the_reserved_slot_is_refused_and_rolled_back() {
        // Gate-3 round 4 (SENT-R4-CUTOVER-002): with a main-only source, a competitor created the
        // unplanned `<backup>-wal` beside the moved main and adopt reported a complete backup that
        // was a mixed bundle. The slot is a reserved directory now; an entry that is not a moved
        // member is detected after the moves, the bundle rolls back and the command fails.
        let dir = tmp_home("adopt-planted-member");
        let db = dir.join("zynk.db");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&db, b"MAIN ONLY").unwrap();
        let slot = next_backup_path(&db).unwrap();
        let mut mover = |from: &Path, to: &Path| -> Result<(), String> {
            // The competitor lands inside the reserved slot right before the main move.
            std::fs::write(
                slot.join("zynk.db-wal"),
                b"FOREIGN WAL CREATED AFTER PREFLIGHT",
            )
            .unwrap();
            move_no_replace(from, to).map_err(|err| err.to_string())
        };
        let err = relocate_bundle(&db, &mut mover).unwrap_err();
        assert!(
            err.contains("not a bundle member") && err.contains("nothing was relocated"),
            "{err}"
        );
        assert_eq!(
            std::fs::read(&db).unwrap(),
            b"MAIN ONLY",
            "the source is back"
        );
        assert!(
            !entry_exists(&slot.join("zynk.db")),
            "no main left in the slot"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_source_name_recreated_during_rollback_is_reported_not_replaced() {
        // Gate-3 round 4 (ARCH-CUTOVER-ATOMICITY-001): after a sidecar moved, a writer recreated
        // its original name; a later failure rolls back, the restore refuses to replace that file,
        // and the error names the member that now lives under the slot.
        let dir = tmp_home("adopt-rollback-collision");
        let db = dir.join("zynk.db");
        std::fs::create_dir_all(&dir).unwrap();
        plant_foreign_wal_pair(&db);
        let wal = bundle_member(&db, "-wal");
        let mut mover = |from: &Path, to: &Path| -> Result<(), String> {
            if from == db {
                // Sidecars already moved; a writer recreates the WAL name, then the main fails.
                std::fs::write(&wal, b"WRITER RECREATED THE WAL NAME").unwrap();
                return Err("injected: main file cannot move".to_string());
            }
            move_no_replace(from, to).map_err(|err| err.to_string())
        };
        let err = relocate_bundle(&db, &mut mover).unwrap_err();
        assert!(
            err.contains("WARNING")
                && err.contains("could not be moved back")
                && err.contains("-wal"),
            "the blocked restore must be reported: {err}"
        );
        assert_eq!(
            std::fs::read(&wal).unwrap(),
            b"WRITER RECREATED THE WAL NAME",
            "the writer's file was replaced"
        );
        assert!(db.exists(), "the main file never moved");
        let slot = db.with_file_name("zynk.db.wrapper-backup-0");
        assert!(
            entry_exists(&slot.join("zynk.db-wal")),
            "the original WAL stays under the slot"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    fn io_err(kind: std::io::ErrorKind, what: &str) -> std::io::Error {
        std::io::Error::new(kind, what.to_string())
    }

    #[test]
    fn a_member_whose_metadata_cannot_be_read_refuses_the_relocation() {
        // Codex Gate-2 R20 on a3a71bc: EIO on the source `-wal` metadata read as "absent", so adopt
        // moved main + shm, left the data-bearing WAL behind and exited 0. Only NotFound is absent.
        let dir = tmp_home("adopt-metadata-eio");
        let db = dir.join("zynk.db");
        std::fs::create_dir_all(&dir).unwrap();
        plant_foreign_wal_pair(&db);
        let wal = bundle_member(&db, "-wal");
        let failing_entry = |path: &Path| -> std::io::Result<bool> {
            if path == wal {
                Err(io_err(std::io::ErrorKind::Other, "input/output error"))
            } else {
                entry_present(path)
            }
        };
        let inspect = BundleInspect {
            entry: &failing_entry,
            list: &list_dir,
        };
        let mut mover =
            |from: &Path, to: &Path| move_no_replace(from, to).map_err(|e| e.to_string());
        let err = relocate_bundle_with(&db, &mut mover, &inspect).unwrap_err();
        assert!(
            err.contains("cannot inspect") && err.contains("input/output error"),
            "{err}"
        );
        assert!(db.exists() && wal.exists(), "nothing may move");
        assert!(!entry_exists(
            &db.with_file_name("zynk.db.wrapper-backup-0")
        ));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_slot_that_cannot_be_listed_is_not_clean() {
        // Codex Gate-2 R20 on a3a71bc: an unexpected WAL in the reserved slot plus opendir EACCES
        // (or readdir EIO) was swallowed by `.ok()`/`flatten`, and adopt exited 0 with a mixed
        // backup. A listing that fails is a verification failure: rollback + error.
        for (label, failure) in [
            ("opendir", std::io::ErrorKind::PermissionDenied),
            ("readdir", std::io::ErrorKind::Other),
        ] {
            let dir = tmp_home(&format!("adopt-slot-list-{label}"));
            let db = dir.join("zynk.db");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(&db, b"MAIN ONLY").unwrap();
            let slot = next_backup_path(&db).unwrap();
            let failing_list = |_path: &Path| -> std::io::Result<Vec<PathBuf>> {
                Err(io_err(failure, "cannot list the slot"))
            };
            let inspect = BundleInspect {
                entry: &entry_present,
                list: &failing_list,
            };
            let mut mover = |from: &Path, to: &Path| -> Result<(), String> {
                std::fs::write(slot.join("zynk.db-wal"), b"FOREIGN WAL").unwrap();
                move_no_replace(from, to).map_err(|e| e.to_string())
            };
            let err = relocate_bundle_with(&db, &mut mover, &inspect).unwrap_err();
            assert!(
                err.contains("could not be verified") && err.contains("nothing was relocated"),
                "{label}: {err}"
            );
            assert_eq!(
                std::fs::read(&db).unwrap(),
                b"MAIN ONLY",
                "{label}: the source is back"
            );
            assert!(
                !entry_exists(&slot.join("zynk.db")),
                "{label}: no main left in the slot"
            );
            std::fs::remove_dir_all(dir).ok();
        }
    }

    #[test]
    fn a_member_replaced_inside_the_slot_after_its_move_is_not_claimed() {
        // Gate-3 round 5 (custody): after the real move, a competitor atomically renamed over the
        // moved member inside the slot passed a name-only check and adopt claimed success with the
        // competitor's bytes as the backup. Identity is verified per member: the relocation fails,
        // the intact members move back, the displaced member is named and not moved back.
        let dir = tmp_home("adopt-postmove-replace");
        let db = dir.join("zynk.db");
        std::fs::create_dir_all(&dir).unwrap();
        plant_foreign_wal_pair(&db);
        let source_wal = std::fs::read(bundle_member(&db, "-wal")).unwrap();
        let competitor = dir.join("competitor.db");
        std::fs::write(&competitor, b"COMPETITOR RENAMED OVER THE MOVED MAIN").unwrap();
        let mut mover = |from: &Path, to: &Path| -> Result<(), String> {
            move_no_replace(from, to).map_err(|e| e.to_string())?;
            if from == db {
                std::fs::rename(&competitor, to).unwrap();
            }
            Ok(())
        };
        let err = relocate_bundle(&db, &mut mover).unwrap_err();
        assert!(
            err.contains("was replaced by another writer") && err.contains("not moved back"),
            "{err}"
        );
        let slot = db.with_file_name("zynk.db.wrapper-backup-0");
        assert_eq!(
            std::fs::read(slot.join("zynk.db")).unwrap(),
            b"COMPETITOR RENAMED OVER THE MOVED MAIN",
            "the competitor's file is left where it put it"
        );
        assert!(
            !db.exists(),
            "the displaced original is not resurrected from foreign bytes"
        );
        assert_eq!(
            std::fs::read(bundle_member(&db, "-wal")).unwrap(),
            source_wal,
            "the intact WAL moved back"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_sidecar_created_at_the_source_after_the_scan_fails_the_relocation() {
        // Gate-3 round 5 (WARDEN-09F-CUSTODY-001): a writer created a nonempty `-wal` at the source
        // after the plan was built and before the main moved; the main moved, the new WAL stayed
        // at the source, slot-only verification passed and adopt claimed a complete backup. The
        // source names are rescanned after the moves: any member left there fails the relocation.
        let dir = tmp_home("adopt-late-source-wal");
        let db = dir.join("zynk.db");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&db, b"MAIN ONLY AT SCAN TIME").unwrap();
        let wal = bundle_member(&db, "-wal");
        let mut mover = |from: &Path, to: &Path| -> Result<(), String> {
            if from == db {
                // The writer lands a WAL beside the main right before the main moves.
                std::fs::write(&wal, b"WAL CREATED AFTER THE PLAN").unwrap();
            }
            move_no_replace(from, to).map_err(|e| e.to_string())
        };
        let err = relocate_bundle(&db, &mut mover).unwrap_err();
        assert!(
            err.contains("at the source after") && err.contains("nothing was relocated"),
            "{err}"
        );
        assert_eq!(
            std::fs::read(&db).unwrap(),
            b"MAIN ONLY AT SCAN TIME",
            "the main moved back"
        );
        assert_eq!(std::fs::read(&wal).unwrap(), b"WAL CREATED AFTER THE PLAN");
        let slot = db.with_file_name("zynk.db.wrapper-backup-0");
        assert!(
            !entry_exists(&slot.join("zynk.db")),
            "no main left in the slot"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_member_deleted_from_the_slot_after_its_move_is_not_claimed() {
        // Gate-3 round 5 (SENT-R5-CUTOVER-001): verification is exact, not only "no extra": a moved
        // member that is gone by the time the slot is verified fails the relocation, is named, and
        // the intact members move back.
        let dir = tmp_home("adopt-postmove-delete");
        let db = dir.join("zynk.db");
        std::fs::create_dir_all(&dir).unwrap();
        plant_foreign_wal_pair(&db);
        let source_wal = std::fs::read(bundle_member(&db, "-wal")).unwrap();
        let mut mover = |from: &Path, to: &Path| -> Result<(), String> {
            move_no_replace(from, to).map_err(|e| e.to_string())?;
            if from == db {
                std::fs::remove_file(to).unwrap();
            }
            Ok(())
        };
        let err = relocate_bundle(&db, &mut mover).unwrap_err();
        assert!(
            err.contains("was replaced by another writer") && err.contains("not moved back"),
            "{err}"
        );
        assert!(!db.exists(), "the deleted member cannot be resurrected");
        assert_eq!(
            std::fs::read(bundle_member(&db, "-wal")).unwrap(),
            source_wal,
            "the intact WAL moved back"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_replaced_member_is_never_rolled_back_when_another_check_fails_first() {
        // Gate-3 round 5 (ARB-DA4-CUSTODY-ROLLBACK-001): the displacement check ran only when no
        // earlier verification had failed, so a competitor's replacement could be moved back over
        // the source name during rollback. Two compound races: replacement + an unexpected slot
        // entry, and replacement + a sidecar created at the source after the plan.
        for variant in ["unexpected-slot-entry", "late-source-sidecar"] {
            let dir = tmp_home(&format!("adopt-compound-{variant}"));
            let db = dir.join("zynk.db");
            std::fs::create_dir_all(&dir).unwrap();
            plant_foreign_wal_pair(&db);
            let source_wal = std::fs::read(bundle_member(&db, "-wal")).unwrap();
            let competitor = dir.join("competitor.db");
            std::fs::write(&competitor, b"COMPETITOR").unwrap();
            let slot = next_backup_path(&db).unwrap();
            let mut mover = |from: &Path, to: &Path| -> Result<(), String> {
                move_no_replace(from, to).map_err(|e| e.to_string())?;
                if from == db {
                    std::fs::rename(&competitor, to).unwrap();
                    if variant == "unexpected-slot-entry" {
                        std::fs::write(slot.join("unexpected"), b"x").unwrap();
                    } else {
                        std::fs::write(bundle_member(&db, "-wal"), b"LATE WAL").unwrap();
                    }
                }
                Ok(())
            };
            let err = relocate_bundle(&db, &mut mover).unwrap_err();
            assert!(
                err.contains("was replaced by another writer") && err.contains("not moved back"),
                "{variant}: the displaced member must be named: {err}"
            );
            assert!(
                !db.exists(),
                "{variant}: the competitor must not land at the source name"
            );
            assert_eq!(
                std::fs::read(slot.join("zynk.db")).unwrap(),
                b"COMPETITOR",
                "{variant}: the competitor stays where it put itself"
            );
            if variant == "unexpected-slot-entry" {
                assert_eq!(
                    std::fs::read(bundle_member(&db, "-wal")).unwrap(),
                    source_wal
                );
            }
            std::fs::remove_dir_all(dir).ok();
        }
    }

    #[test]
    fn relocation_rolls_back_when_a_member_cannot_move() {
        // All-or-nothing: an injected failure on the last member (the main file) restores the
        // sidecars already moved and reports an error — no stranded members, no false success.
        let dir = tmp_home("adopt-rollback");
        let db = dir.join("zynk.db");
        std::fs::create_dir_all(&dir).unwrap();
        plant_foreign_wal_pair(&db);
        let before = (
            std::fs::read(&db).unwrap(),
            std::fs::read(bundle_member(&db, "-wal")).unwrap(),
        );
        let mut mover = |from: &Path, to: &Path| -> Result<(), String> {
            if from == db {
                return Err("injected: main file cannot move".to_string());
            }
            move_no_replace(from, to).map_err(|err| err.to_string())
        };
        let err = relocate_bundle(&db, &mut mover).unwrap_err();
        assert!(
            err.contains("injected") && err.contains("nothing was relocated"),
            "{err}"
        );
        assert_eq!(
            (
                std::fs::read(&db).unwrap(),
                std::fs::read(bundle_member(&db, "-wal")).unwrap()
            ),
            before,
            "source bundle must be intact after rollback"
        );
        let slot0 = db.with_file_name("zynk.db.wrapper-backup-0");
        for suffix in ["", "-journal", "-wal", "-shm"] {
            assert!(
                !bundle_member(&slot0, suffix).exists(),
                "target member left behind: {suffix:?}"
            );
        }
        std::fs::remove_dir_all(dir).ok();
    }
}
