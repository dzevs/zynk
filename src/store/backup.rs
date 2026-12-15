use crate::store::{
    cutover::rename::atomic_rename_noreplace,
    db::{self, DbClassification, DbError},
    embed::vec::register_sqlite_vec,
};
use sha2::{Digest, Sha256};
use sqlx::{sqlite::SqliteConnectOptions, Connection, Executor, Row, SqliteConnection};
use std::{
    ffi::CStr,
    fs::{self, DirBuilder, File, Permissions},
    io::{ErrorKind, Read},
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const MAX_SAME_SECOND_SLOTS: usize = 100;
const MAX_BUSY_RETRIES: usize = 200;

#[derive(Clone, Debug, serde::Serialize)]
pub struct BackupOutcome {
    pub path: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub message_count: i64,
    pub conversation_count: i64,
    pub quick_check: String,
    pub duration_ms: u64,
}

/// Produce a consistent online snapshot of a native v4 store into `<state>/backups/`.
///
/// Runs on a dedicated OS thread with its own query-only SQLite connection so neither
/// the daemon's single-threaded Tokio event loop nor the sole writer actor is blocked.
pub async fn backup_native_store(db_path: PathBuf) -> Result<BackupOutcome, DbError> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("zynk-db-backup".into())
        .spawn(move || {
            let result = db::block_on(backup_native_store_with_hook(&db_path, |_| Ok(())));
            let _ = tx.send(result);
        })
        .map_err(|error| {
            DbError::new(
                "db_backup_failed",
                format!("spawn backup worker thread: {error}"),
            )
        })?;
    rx.await.map_err(|_| {
        DbError::new(
            "db_backup_failed",
            "backup worker terminated before returning a result",
        )
    })?
}

async fn backup_native_store_with_hook<F>(
    db_path: &Path,
    after_snapshot: F,
) -> Result<BackupOutcome, DbError>
where
    F: FnOnce(&Path) -> Result<(), DbError>,
{
    let started = Instant::now();
    register_sqlite_vec();

    let state_dir = db_path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .ok_or_else(|| DbError::new("db_custody_error", "DB path has no parent state directory"))?;
    let backups_dir = ensure_backups_dir(state_dir)?;

    // Stage inside a private 0700 directory so no partial snapshot is ever visible
    // in `<state>/backups/`, and any error/drop automatically cleans it up.
    let staging = tempfile::Builder::new()
        .prefix(".backup-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(&backups_dir)
        .map_err(|error| {
            DbError::new(
                "db_backup_failed",
                format!("create backup staging directory: {error}"),
            )
        })?;
    let staged_path = staging.path().join("snapshot.db");

    // Copy via SQLite's online backup API from a separate read-only + query_only
    // connection so WAL writers and live delivery are never stalled, and virtual
    // tables (including sqlite-vec vec0 shadow tables) are copied verbatim.
    let mut reader = db::open_query_readonly_at(db_path).await?;
    let mut dest = SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(&staged_path)
            .create_if_missing(true),
    )
    .await
    .map_err(|error| {
        DbError::new(
            "db_backup_failed",
            format!("open staged backup database: {error}"),
        )
    })?;
    let copy_result = online_backup_pages(&mut reader, &mut dest).await;
    let reader_close = reader.close().await;
    if let Err(error) = copy_result {
        let _ = dest.close().await;
        return Err(error);
    }
    reader_close?;

    // Switch the snapshot's journal mode to DELETE so it is a self-contained single
    // file without -wal/-shm sidecars.
    dest.execute("PRAGMA journal_mode = DELETE")
        .await
        .map_err(|error| {
            DbError::new(
                "db_backup_failed",
                format!("finalize snapshot journal mode: {error}"),
            )
        })?;
    dest.close().await?;

    after_snapshot(&staged_path)?;

    fs::set_permissions(&staged_path, Permissions::from_mode(0o600)).map_err(|error| {
        DbError::new(
            "db_backup_failed",
            format!("set backup file permissions to 0600: {error}"),
        )
    })?;

    // Verify the snapshot opens as a valid native v4 store and passes PRAGMA quick_check.
    if !matches!(
        db::classify_db_at(&staged_path).await?,
        DbClassification::Native
    ) {
        return Err(DbError::new(
            "db_backup_corrupt",
            "snapshot failed native v4 store classification",
        ));
    }
    let mut verifier = db::open_query_readonly_at(&staged_path).await?;
    let check_rows: Vec<String> = sqlx::query("PRAGMA quick_check")
        .fetch_all(&mut verifier)
        .await
        .map_err(|error| {
            DbError::new(
                "db_backup_corrupt",
                format!("snapshot PRAGMA quick_check failed: {error}"),
            )
        })?
        .into_iter()
        .map(|row| row.try_get::<String, _>(0))
        .collect::<Result<Vec<_>, _>>()?;
    if check_rows.len() != 1 || check_rows[0] != "ok" {
        let _ = verifier.close().await;
        return Err(DbError::new(
            "db_backup_corrupt",
            format!(
                "snapshot failed PRAGMA quick_check: {}",
                check_rows.join("; ")
            ),
        ));
    }
    let message_count: i64 = sqlx::query_scalar("SELECT count(*) FROM messages")
        .fetch_one(&mut verifier)
        .await?;
    let conversation_count: i64 = sqlx::query_scalar("SELECT count(*) FROM conversations")
        .fetch_one(&mut verifier)
        .await?;
    verifier.close().await?;

    let (size_bytes, sha256) = sync_and_hash(&staged_path)?;
    let final_path = publish_noreplace(&staged_path, &backups_dir)?;
    sync_dir(&backups_dir)?;
    let _ = staging.close();

    Ok(BackupOutcome {
        path: final_path.to_string_lossy().into_owned(),
        size_bytes,
        sha256,
        message_count,
        conversation_count,
        quick_check: "ok".into(),
        duration_ms: started.elapsed().as_millis() as u64,
    })
}

async fn online_backup_pages(
    source: &mut SqliteConnection,
    dest: &mut SqliteConnection,
) -> Result<(), DbError> {
    let mut src_handle = source.lock_handle().await?;
    let mut dst_handle = dest.lock_handle().await?;
    let src_ptr = src_handle.as_raw_handle().as_ptr();
    let dst_ptr = dst_handle.as_raw_handle().as_ptr();

    // SAFETY: both raw handles are exclusively locked by `src_handle` and `dst_handle`
    // for the entire lifetime of the sqlite3_backup handle; `"main"` is static NUL-terminated.
    let backup = unsafe {
        libsqlite3_sys::sqlite3_backup_init(dst_ptr, c"main".as_ptr(), src_ptr, c"main".as_ptr())
    };
    if backup.is_null() {
        return Err(DbError::new(
            "db_backup_failed",
            format!("sqlite3_backup_init failed: {}", sqlite_errmsg(dst_ptr)),
        ));
    }

    let mut retries = 0usize;
    let step_rc = loop {
        // SAFETY: `backup` is a valid non-null handle returned by `sqlite3_backup_init`
        // and both underlying connections remain locked. Passing `-1` copies all pages
        // in one consistent WAL read snapshot without blocking the sole writer.
        let rc = unsafe { libsqlite3_sys::sqlite3_backup_step(backup, -1) };
        if rc == libsqlite3_sys::SQLITE_DONE {
            break rc;
        }
        if (rc == libsqlite3_sys::SQLITE_BUSY || rc == libsqlite3_sys::SQLITE_LOCKED)
            && retries < MAX_BUSY_RETRIES
        {
            retries += 1;
            std::thread::sleep(Duration::from_millis(5));
            continue;
        }
        break rc;
    };

    // SAFETY: `sqlite3_backup_finish` must be called exactly once to release `backup`.
    let finish_rc = unsafe { libsqlite3_sys::sqlite3_backup_finish(backup) };
    if step_rc != libsqlite3_sys::SQLITE_DONE {
        return Err(DbError::new(
            "db_backup_failed",
            format!(
                "sqlite3_backup_step failed (code {step_rc}): {}",
                sqlite_errmsg(dst_ptr)
            ),
        ));
    }
    if finish_rc != libsqlite3_sys::SQLITE_OK {
        return Err(DbError::new(
            "db_backup_failed",
            format!(
                "sqlite3_backup_finish failed (code {finish_rc}): {}",
                sqlite_errmsg(dst_ptr)
            ),
        ));
    }
    Ok(())
}

fn sqlite_errmsg(db: *mut libsqlite3_sys::sqlite3) -> String {
    // SAFETY: `db` is a valid locked sqlite3 handle; `sqlite3_errmsg` returns a valid
    // NUL-terminated UTF-8 string owned by SQLite for the duration of the lock.
    unsafe {
        let ptr = libsqlite3_sys::sqlite3_errmsg(db);
        if ptr.is_null() {
            "unknown sqlite error".into()
        } else {
            CStr::from_ptr(ptr).to_string_lossy().into_owned()
        }
    }
}

fn ensure_backups_dir(state_dir: &Path) -> Result<PathBuf, DbError> {
    let backups_dir = state_dir.join("backups");
    // SAFETY: geteuid has no pointer arguments or failure mode.
    let uid = unsafe { libc::geteuid() };
    match fs::symlink_metadata(&backups_dir) {
        Err(error) if error.kind() == ErrorKind::NotFound => {
            DirBuilder::new()
                .mode(0o700)
                .create(&backups_dir)
                .map_err(|err| {
                    DbError::new(
                        "db_backup_failed",
                        format!("create {}: {err}", db::printable_path(&backups_dir)),
                    )
                })?;
        }
        Err(error) => {
            return Err(DbError::new(
                "db_custody_error",
                format!("inspect {}: {error}", db::printable_path(&backups_dir)),
            ));
        }
        Ok(_) => {}
    }
    let meta = fs::symlink_metadata(&backups_dir).map_err(|error| {
        DbError::new(
            "db_custody_error",
            format!("inspect {}: {error}", db::printable_path(&backups_dir)),
        )
    })?;
    if !meta.is_dir()
        || meta.file_type().is_symlink()
        || meta.uid() != uid
        || meta.permissions().mode() & 0o777 != 0o700
    {
        return Err(DbError::new(
            "db_custody_error",
            format!(
                "{} must be an owned private directory (0700)",
                db::printable_path(&backups_dir)
            ),
        ));
    }
    Ok(backups_dir)
}

fn sync_and_hash(path: &Path) -> Result<(u64, String), DbError> {
    let mut file = File::open(path).map_err(|error| {
        DbError::new(
            "db_backup_failed",
            format!("open staged backup for hashing: {error}"),
        )
    })?;
    file.sync_all().map_err(|error| {
        DbError::new(
            "db_backup_failed",
            format!("sync staged backup file: {error}"),
        )
    })?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let read = file.read(&mut buf).map_err(|error| {
            DbError::new(
                "db_backup_failed",
                format!("read staged backup for hashing: {error}"),
            )
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
        total += read as u64;
    }
    let digest = format!("{:x}", hasher.finalize());
    Ok((total, digest))
}

fn utc_stamp() -> String {
    let now = time::OffsetDateTime::now_utc();
    format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second()
    )
}

fn publish_noreplace(staged: &Path, backups_dir: &Path) -> Result<PathBuf, DbError> {
    let stamp = utc_stamp();
    for slot in 0..MAX_SAME_SECOND_SLOTS {
        let name = if slot == 0 {
            format!("messages-{stamp}.db")
        } else {
            format!("messages-{stamp}-{slot}.db")
        };
        let target = backups_dir.join(name);
        match atomic_rename_noreplace(staged, &target) {
            Ok(()) => return Ok(target),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(DbError::new(
                    "db_backup_failed",
                    format!("publish backup to {}: {error}", db::printable_path(&target)),
                ));
            }
        }
    }
    Err(DbError::new(
        "db_backup_failed",
        format!(
            "all {MAX_SAME_SECOND_SLOTS} backup filename slots for {stamp} are already occupied; nothing was overwritten"
        ),
    ))
}

fn sync_dir(dir: &Path) -> Result<(), DbError> {
    let handle = File::open(dir).map_err(|error| {
        DbError::new(
            "db_backup_failed",
            format!("open {} for sync: {error}", db::printable_path(dir)),
        )
    })?;
    handle.sync_all().map_err(|error| {
        DbError::new(
            "db_backup_failed",
            format!("sync {}: {error}", db::printable_path(dir)),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        store::{Store, StoreIdentity},
        test_support::TestTempDir,
    };

    #[tokio::test]
    async fn injected_failure_after_snapshot_leaves_no_partial_file() {
        let temp = TestTempDir::new();
        let state = temp.path().join("state");
        let db_path = state.join("messages.db");
        let store = Store::open(
            &db_path,
            &StoreIdentity {
                backend_host_id: "host".into(),
                zynk_instance_id: "default".into(),
            },
        )
        .await
        .unwrap();
        store.close().await.unwrap();

        let err = backup_native_store_with_hook(&db_path, |staged| {
            assert!(staged.exists(), "snapshot must exist when hook fires");
            Err(DbError::new("injected_failure", "simulated backup failure"))
        })
        .await
        .unwrap_err();
        assert_eq!(err.code, "injected_failure");

        let backups_dir = state.join("backups");
        assert!(backups_dir.is_dir());
        assert_eq!(
            fs::read_dir(&backups_dir).unwrap().count(),
            0,
            "injected failure must leave zero files or staging directories behind"
        );
    }
}
