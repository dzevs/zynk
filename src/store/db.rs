//! Carried zynk DB guards; v4 lineage/open boundary is amended in this milestone.
use sqlx::migrate::Migrator;
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{Connection, Executor, Row, SqliteConnection};
use std::ffi::{c_int, c_void};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

static MIGRATOR: Migrator = sqlx::migrate!("migrations/zynk");
const APPLICATION_ID: i64 = 0x5a594e34;
const BOOTSTRAP: &str = include_str!("bootstrap.sql");

/// Tables that uniquely mark a native zynk DB lineage. Combined with the sqlx
/// `_sqlx_migrations` ledger, their presence is our positive native-recognition
/// signal (ADR 0008). A DB that is non-empty but lacks this lineage is FOREIGN.
const NATIVE_LINEAGE_TABLES: &[&str] = &["conversations", "messages", "delivery_events"];

/// Foreign-DB classification at a resolved native path (ADR 0008).
///
/// - `Absent`  — no file (or empty/0-byte): native init may create it.
/// - `Empty`   — an unmarked empty SQLite file, with no schema objects.
/// - `Native`  — canonical v4 marker/identity plus a checksum-valid exact schema prefix.
/// - `Foreign` — non-empty but NOT recognized native (wrapper-era OR any unknown
///   schema, including v3): FAIL CLOSED. Never auto-migrate/overwrite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DbClassification {
    Absent,
    Empty,
    Native,
    /// Foreign DB; `tables` lists the user tables found (for the branded error).
    Foreign {
        tables: Vec<String>,
    },
}

/// What the built-in migrator would have to do with a database, decided from the ledger.
///
/// - `Current` — every built-in migration is recorded: open without waiting on the init lock.
/// - `Pending` — first-time initialization or an upgrade is needed: serialize under the init lock.
/// - `Newer`   — the ledger records versions this build does not know (a NEWER zynk migrated it):
///   ownership is ours, but this build must not touch it — never "ready".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrationState {
    Current,
    Pending,
    Newer(Vec<i64>),
}

#[derive(Debug, Clone)]
pub struct DbError {
    pub code: &'static str,
    pub message: String,
}

pub fn block_on<T>(future: impl Future<Output = Result<T, DbError>>) -> Result<T, DbError> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| DbError::new("tokio_runtime_failed", err.to_string()))?;
    rt.block_on(future)
}

pub async fn open_query_readonly_at(path: &Path) -> Result<SqliteConnection, DbError> {
    if !matches!(
        classify_db_at_with_state(path).await?,
        (DbClassification::Native, MigrationState::Current)
    ) {
        return Err(DbError::new(
            "db_not_ready",
            "reader requires a current v4 store; only the daemon writer migrates",
        ));
    }
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(false)
        .read_only(true)
        .row_buffer_size(1);
    let mut conn = SqliteConnection::connect_with(&options).await?;
    conn.execute("PRAGMA query_only = 1").await?;
    Ok(conn)
}

pub(super) async fn open_migrated_at_without_recovery(
    path: &Path,
    store_identity: &super::StoreIdentity,
) -> Result<SqliteConnection, DbError> {
    open_migrated_at_with_hook(path, StoreScope::Live(store_identity), &mut || {})
        .await
        .map(|(conn, _)| conn)
}

pub(super) async fn open_bound_at_without_recovery(
    path: &Path,
    zynk_instance_id: &str,
) -> Result<(SqliteConnection, super::StoreIdentity), DbError> {
    open_migrated_at_with_hook(
        path,
        StoreScope::PreviouslyBound(zynk_instance_id),
        &mut || {},
    )
    .await
}

#[derive(Clone, Copy)]
enum StoreScope<'a> {
    Live(&'a super::StoreIdentity),
    PreviouslyBound(&'a str),
}

fn unbound_without_backend() -> DbError {
    DbError::new("backend_unavailable", "cannot initialize a zynk store without a live Rex host; offline startup requires an already bound v4 store")
}

pub(crate) fn require_bound_path(path: &Path) -> Result<(), DbError> {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Err(unbound_without_backend())
        }
        Err(error) => Err(error.into()),
        Ok(_) => Ok(()),
    }
}

/// The opener with a hook that runs after the inspection verdict and before the writable use of the
/// file — a no-op in production; tests use it to swap the file behind `path` and prove the verdict
/// cannot be reused for a different target.
async fn open_migrated_at_with_hook(
    path: &Path,
    scope: StoreScope<'_>,
    after_inspection: &mut dyn FnMut(),
) -> Result<(SqliteConnection, super::StoreIdentity), DbError> {
    preflight_existing(path, scope).await?;
    if matches!(scope, StoreScope::Live(_)) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
    }
    // The name SQLite itself will open — and derive `-journal`/`-wal`/`-shm` from — is the configured
    // path with its final-component symlink chain followed. Resolve it ONCE and use it for the guards,
    // the init lock, the identity capture and the connection, so all of them agree on one file (Codex
    // Gate-2 round 9: a stable `zynk.db -> foreign.db` link let the guards inspect `zynk.db-journal`
    // while SQLite replayed `foreign.db-journal`).
    let resolved = sqlite_effective_path(path)?;
    let path = resolved.as_path();
    // Existing data beside an absent/zero-page main file is refused BEFORE any connection exists:
    // SQLite discards a stale `-wal` on the first read of a zero-page database (ADR 0011). A HOT
    // rollback journal is refused before any connection too: a read-write pager would play it back
    // on its first shared lock — before any verdict (Codex Gate-2 round 8).
    // An apparently orphaned sidecar or hot journal may belong to a zynk initializer
    // holding the init lock. Wait for that writer, then repeat BOTH guards before
    // opening SQLite. Sidecar bytes still present after the lock are never discarded.
    let mut early_lock = None;
    if let Err(err) = refuse_orphan_sidecars(path).and_then(|()| refuse_hot_journal(path)) {
        if !matches!(err.code, "db_hot_journal" | "db_orphan_sidecar") {
            return Err(err);
        }
        let lock = InitLock::acquire(path).await.map_err(|lock_err| {
            DbError::new(
                lock_err.code,
                format!(
                    "{}; pending {}: {}",
                    lock_err.message, err.code, err.message
                ),
            )
        })?;
        refuse_orphan_sidecars(path)?;
        refuse_hot_journal(path)?;
        early_lock = Some(lock);
    }
    // ONE connection for inspection AND writing (Gate-3 round 2): the open pins the target file, so a
    // symlink flip or a rename between the verdict and the writable use cannot redirect the writes to
    // a different file — classification authority is never reused for a swapped target. Connecting
    // changes no journal mode (no header write) and checkpoint-on-close is disabled until the open
    // succeeds, so a refused foreign WAL database is never checkpointed into its main file (ADR 0008
    // fails closed before any mutation; ADR 0011's data-byte boundary holds).
    //
    // The cross-process init lock (see `InitLock`) is taken ONLY when initialization or a pending
    // migration is actually needed: an absent/zero-byte database is created only AFTER the lock is
    // held (nothing is created while another opener initializes or a foreign holder blocks us); an
    // existing database is inspected first and, when new or native with PENDING migrations, inspected
    // again on the SAME connection under the lock (sqlx's SQLite migrator has no cross-process lock of
    // its own). Only a fully CURRENT native database opens without waiting on any lock holder.
    let (mut conn, identity, _init_lock, mut verdict) = if main_file_present(path)? {
        let (mut conn, identity) = connect_pinned(path, false).await?;
        match classify_open_conn(&mut conn).await? {
            (DbClassification::Native, MigrationState::Current) => {
                (conn, identity, early_lock.take(), DbClassification::Native)
            }
            (DbClassification::Foreign { tables }, _) => {
                return refuse(conn, foreign_db_error(path, &tables)).await;
            }
            (DbClassification::Native, MigrationState::Newer(versions)) => {
                return refuse(conn, newer_lineage_error(path, &versions)).await;
            }
            // Empty (ledger-only init in progress/aborted) or native with pending migrations.
            (_, _) => {
                let lock = match early_lock.take() {
                    Some(lock) => lock,
                    None => InitLock::acquire(path).await?,
                };
                match classify_open_conn(&mut conn).await? {
                    (DbClassification::Foreign { tables }, _) => {
                        return refuse(conn, foreign_db_error(path, &tables)).await;
                    }
                    (DbClassification::Native, MigrationState::Newer(versions)) => {
                        return refuse(conn, newer_lineage_error(path, &versions)).await;
                    }
                    (class, _) => (conn, identity, Some(lock), class),
                }
            }
        }
    } else {
        if matches!(scope, StoreScope::PreviouslyBound(_)) {
            return Err(unbound_without_backend());
        }
        let lock = match early_lock.take() {
            Some(lock) => lock,
            None => InitLock::acquire(path).await?,
        };
        // Another opener may have initialized, or a sidecar/journal appeared, while we waited: the
        // guards run again before this second connect path.
        refuse_orphan_sidecars(path)?;
        refuse_hot_journal(path)?;
        let (mut conn, identity) = connect_pinned(path, true).await?;
        match classify_open_conn(&mut conn).await? {
            (DbClassification::Foreign { tables }, _) => {
                return refuse(conn, foreign_db_error(path, &tables)).await;
            }
            (DbClassification::Native, MigrationState::Newer(versions)) => {
                return refuse(conn, newer_lineage_error(path, &versions)).await;
            }
            (class, _) => (conn, identity, Some(lock), class),
        }
    };
    if verdict == DbClassification::Empty {
        let StoreScope::Live(expected) = scope else {
            return refuse(conn, unbound_without_backend()).await;
        };
        bootstrap(&mut conn, expected).await?;
        verdict = DbClassification::Native;
    }
    let store_identity = verify_store_identity(&mut conn, scope).await?;
    // A WAL-mode database (every zynk-initialized database) bound its `-wal`/`-shm` to this
    // connection during the inspection read, so no later open happens by name. Otherwise (first-time
    // initialization, or a database externally converted to rollback journaling) the switch to WAL in
    // `apply_pragmas` opens the sidecars by NAME: the name must still refer to the inspected file.
    let wal_bound = journal_mode(&mut conn).await? == "wal";
    after_inspection();
    if !wal_bound && file_identity(path) != identity {
        return refuse(conn, target_changed_error(path)).await;
    }
    apply_pragmas(&mut conn).await?;
    if !wal_bound && file_identity(path) != identity {
        return refuse(conn, target_changed_error(path)).await;
    }
    // Belt and braces: what this connection sees after the switch must still be what was inspected.
    match classify_open_conn(&mut conn).await? {
        (DbClassification::Foreign { tables }, _) => {
            return refuse(conn, foreign_db_error(path, &tables)).await;
        }
        (class, _) if std::mem::discriminant(&class) != std::mem::discriminant(&verdict) => {
            return refuse(conn, target_changed_error(path)).await;
        }
        _ => {}
    }
    MIGRATOR
        .run(&mut conn)
        .await
        .map_err(|err| DbError::new("migration_failed", err.to_string()))?;
    // Closing a dropped Store must not start new by-name mutation after its lease releases.
    set_checkpoint_on_close(&mut conn, false).await?;
    Ok((conn, store_identity))
}

/// SQLite follows at most this many links while resolving a path (`SQLITE_MAX_SYMLINK`).
const MAX_SYMLINKS: usize = 100;

/// The file SQLite opens and derives its sidecar names from. SQLite's `unixFullPathname`
/// (`appendAllPathElements` in the bundled 3.46.0) walks EVERY component: it folds `.`/`..` and
/// follows a symlink in any component, directories included. zynk resolves only the FINAL
/// component's symlink chain (a relative target joined with the link's directory, bounded) on top
/// of the absolute path, and adds no lexical normalization: a directory link maps a whole directory,
/// so the main file, its `-journal`/`-wal`/`-shm` and the init lock already coincide through it, and
/// the kernel applies the same resolution to the unresolved prefix on every open. Only a linked
/// FINAL component moves the sidecars away from the configured name — that is what is resolved.
/// An absent final target is returned as is (SQLite creates the database there).
pub(crate) fn sqlite_effective_path(path: &Path) -> Result<PathBuf, DbError> {
    let io = |what: &str, err: std::io::Error| {
        DbError::new(
            "db_io_error",
            format!(
                "zynk: cannot resolve {} ({what}): {err}",
                printable_path(path)
            ),
        )
    };
    let mut current = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|err| io("cwd", err))?
            .join(path)
    };
    for _ in 0..MAX_SYMLINKS {
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = std::fs::read_link(&current).map_err(|err| io("readlink", err))?;
                current = if target.is_absolute() {
                    target
                } else {
                    match current.parent() {
                        Some(parent) => parent.join(target),
                        None => target,
                    }
                };
            }
            Ok(_) => return Ok(current),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(current),
            Err(err) => return Err(io("lstat", err)),
        }
    }
    Err(DbError::new(
        "db_io_error",
        format!(
            "zynk: cannot resolve {}: too many levels of symbolic links",
            printable_path(path)
        ),
    ))
}

/// Whether a non-empty main file exists at `path`. Only NotFound means absent: any other metadata
/// failure fails closed (`db_io_error`) instead of being mistaken for "nothing there".
fn main_file_present(path: &Path) -> Result<bool, DbError> {
    match std::fs::metadata(path) {
        Ok(meta) => Ok(meta.len() > 0),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(DbError::new(
            "db_io_error",
            format!("zynk: cannot inspect {}: {err}", printable_path(path)),
        )),
    }
}

/// A sidecar entry that is a symbolic link fails closed, dangling or not (Gate-3 round 4,
/// SENT-R4-CUTOVER-001): SQLite opens `-journal`/`-wal`/`-shm` by name and would create or write
/// the sidecar THROUGH the link — into a location that is not the database's, or nowhere at all
/// (a dangling link made the first native start fail with "unable to open database file" after
/// `metadata`, which follows links, had read it as absent). `zynk db adopt` moves the entry itself.
fn refuse_sidecar_links(path: &Path) -> Result<(), DbError> {
    for suffix in ["-journal", "-wal", "-shm"] {
        let sidecar = sidecar_path(path, suffix);
        match std::fs::symlink_metadata(&sidecar) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(DbError::new(
                    "db_sidecar_link",
                    format!(
                        "zynk: refusing to open a database at {}: {} is a symbolic link, and SQLite \
                         opens sidecars by name (it would follow it). Move the bundle aside with \
                         `zynk db adopt`, or remove the link, then retry (`zynk db status` to inspect).",
                        printable_path(path),
                        printable_path(&sidecar)
                    ),
                ));
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(DbError::new(
                    "db_io_error",
                    format!("zynk: cannot inspect {}: {err}", printable_path(&sidecar)),
                ));
            }
        }
    }
    Ok(())
}

/// Size of a sidecar (`None` when it does not exist); any other metadata failure fails closed.
fn sidecar_len(sidecar: &Path) -> Result<Option<u64>, DbError> {
    match std::fs::metadata(sidecar) {
        Ok(meta) => Ok(Some(meta.len())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(DbError::new(
            "db_io_error",
            format!("zynk: cannot inspect {}: {err}", printable_path(sidecar)),
        )),
    }
}

/// `(dev, inode)` of whatever `path` currently refers to — the identity the pinned connection is
/// compared against while a by-name sidecar open is still ahead. `None` — the check is skipped —
/// only when the metadata cannot be read.
fn file_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path)
        .ok()
        .map(|meta| (meta.dev(), meta.ino()))
}

/// The single pinned connection: no journal-mode change at connect, checkpoint-on-close disabled
/// until the open succeeds. Returns the file identity captured right after the open.
async fn connect_pinned(
    path: &Path,
    create: bool,
) -> Result<(SqliteConnection, Option<(u64, u64)>), DbError> {
    super::embed::vec::register_sqlite_vec();
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(create)
        .busy_timeout(Duration::from_millis(2000));
    let mut conn = SqliteConnection::connect_with(&options).await?;
    let identity = file_identity(path);
    let configured = async {
        set_checkpoint_on_close(&mut conn, false).await?;
        #[cfg(target_os = "macos")]
        {
            // A later checkpoint must not recycle a full-synced origin seal
            // before the copied pages are durable in the main database.
            conn.execute("PRAGMA checkpoint_fullfsync = ON").await?;
            let enabled: i64 = sqlx::query_scalar("PRAGMA checkpoint_fullfsync")
                .fetch_one(&mut conn)
                .await?;
            if enabled != 1 {
                return Err(DbError::new(
                    "db_config_failed",
                    "Darwin writer did not retain checkpoint_fullfsync",
                ));
            }
        }
        set_persist_wal(&mut conn).await
    }
    .await;
    if let Err(err) = configured {
        let _ = conn.close().await;
        return Err(err);
    }
    Ok((conn, identity))
}

/// `SQLITE_FCNTL_PERSIST_WAL`: after its close-time checkpoint SQLite normally removes `<db>-wal`
/// BY NAME — the one sidecar operation the pinned connection could not bind. With a persistent WAL
/// the file is simply left in place (SQLite truncates it only under `journal_size_limit`; the next
/// writer resets it through its own descriptor), so a file moved to that name in the meantime is never
/// deleted. ADR 0011 already allows a `-wal`/`-shm` to remain beside a zynk database.
async fn set_persist_wal(conn: &mut SqliteConnection) -> Result<(), DbError> {
    let mut handle = conn.lock_handle().await?;
    let mut persist: c_int = 1;
    // SAFETY: `handle` keeps the `sqlite3*` alive and exclusively locked for the call; "main" is a
    // NUL-terminated database name and the argument is a valid `int` the call reads and writes.
    let rc = unsafe {
        libsqlite3_sys::sqlite3_file_control(
            handle.as_raw_handle().as_ptr(),
            c"main".as_ptr(),
            libsqlite3_sys::SQLITE_FCNTL_PERSIST_WAL,
            (&mut persist as *mut c_int).cast::<c_void>(),
        )
    };
    if rc != libsqlite3_sys::SQLITE_OK {
        return Err(DbError::new(
            "db_config_failed",
            format!("sqlite3_file_control(PERSIST_WAL) failed: rc={rc}"),
        ));
    }
    Ok(())
}

async fn refuse<T>(conn: SqliteConnection, err: DbError) -> Result<T, DbError> {
    let _ = conn.close().await;
    Err(err)
}

async fn journal_mode(conn: &mut SqliteConnection) -> Result<String, DbError> {
    Ok(sqlx::query_scalar::<_, String>("PRAGMA journal_mode")
        .fetch_one(&mut *conn)
        .await?
        .to_ascii_lowercase())
}

/// `SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE`: closing the last read-write connection to a WAL database
/// normally checkpoints the log into the main file — a data-byte mutation the fail-closed path must
/// never perform on a refused database.
async fn set_checkpoint_on_close(
    conn: &mut SqliteConnection,
    enabled: bool,
) -> Result<(), DbError> {
    let mut handle = conn.lock_handle().await?;
    let wanted = c_int::from(!enabled);
    let mut applied: c_int = -1;
    // SAFETY: `handle` keeps the `sqlite3*` alive and exclusively locked for the duration of the call;
    // the option takes an `int` and an out-pointer to an `int`, both provided as valid values.
    let rc = unsafe {
        libsqlite3_sys::sqlite3_db_config(
            handle.as_raw_handle().as_ptr(),
            libsqlite3_sys::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            wanted,
            &mut applied as *mut c_int,
        )
    };
    if rc != libsqlite3_sys::SQLITE_OK || applied != wanted {
        return Err(DbError::new(
            "db_config_failed",
            format!(
                "sqlite3_db_config(NO_CKPT_ON_CLOSE={wanted}) failed: rc={rc}, applied={applied}"
            ),
        ));
    }
    Ok(())
}

/// Sidecars SQLite would consume or discard while creating a database at `path`.
const ORPHAN_SIDECAR_SUFFIXES: &[&str] = &["-wal", "-journal"];

fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(suffix);
    path.with_file_name(name)
}

/// ADR 0011: a nonempty `-wal`/`-journal` beside an absent or zero-byte main file is existing data —
/// initialization would let SQLite discard or replay it, so fail closed before any connection.
fn refuse_orphan_sidecars(path: &Path) -> Result<(), DbError> {
    refuse_sidecar_links(path)?;
    if main_file_present(path)? {
        return Ok(());
    }
    for suffix in ORPHAN_SIDECAR_SUFFIXES {
        let sidecar = sidecar_path(path, suffix);
        let len = sidecar_len(&sidecar)?.unwrap_or(0);
        if len > 0 {
            return Err(DbError::new(
                "db_orphan_sidecar",
                format!(
                    "zynk: refusing to initialize a database at {}: the file is absent or empty but \
                     {} ({len} bytes) holds data that initialization would discard. Restore the \
                     matching database file beside it, or move the sidecar aside, then retry \
                     (`zynk db status` to inspect).",
                    printable_path(path),
                    printable_path(&sidecar)
                ),
            ));
        }
    }
    Ok(())
}

/// Conservative rollback-journal policy (Codex Gate-2 round 8): a nonempty `<db>-journal` whose first
/// byte is non-zero, beside a non-empty main file, is REFUSED before any connection exists. SQLite's
/// own hot-journal test (`hasHotJournal`) additionally consults lock state — a journal whose writer
/// still holds RESERVED is not hot — but zynk cannot observe that without a pager, and a read-write
/// pager plays a hot journal back on its FIRST shared lock (rewriting the main file and deleting the
/// journal) before any classification could run; a read-only pager cannot read such a database at all
/// (`SQLITE_READONLY_ROLLBACK`). So zynk refuses every journal that LOOKS hot: an inactive PERSIST-mode
/// journal (zeroed header) and a TRUNCATE-mode journal (empty file) pass; an unreadable journal fails
/// closed. zynk's own databases are WAL-mode and never carry a rollback journal, except for the
/// journal-mode switch of a brand-new file — which runs under the init lock, so the opener re-checks
/// after acquiring that lock before giving up (see `open_migrated_at_with_hook`).
fn refuse_hot_journal(path: &Path) -> Result<(), DbError> {
    if !main_file_present(path)? {
        return Ok(()); // absent/zero-byte main + nonempty journal is `refuse_orphan_sidecars`'s case
    }
    let journal = sidecar_path(path, "-journal");
    let Some(len) = sidecar_len(&journal)? else {
        return Ok(());
    };
    if len == 0 {
        return Ok(());
    }
    let hot = std::fs::File::open(&journal)
        .and_then(|mut file| {
            use std::io::Read;
            let mut first = [0u8; 1];
            file.read_exact(&mut first).map(|()| first[0] != 0)
        })
        .unwrap_or(true);
    if !hot {
        return Ok(());
    }
    Err(DbError::new(
        "db_hot_journal",
        format!(
            "zynk: refusing to open the database at {}: its rollback journal {} ({len} bytes) looks \
             hot (non-zero header) — a writer may have crashed before committing, or the journal is \
             unreadable — and opening the file read-write could roll it back (rewriting the main \
             file and deleting the journal). zynk will not do that to a database it has not \
             recognized as its own. If this is another application's database, let that \
             application recover it (back up both files first); if zynk was just creating this \
             database (no data yet), remove both files and retry. `zynk db status` reports the same \
             refusal.",
            printable_path(path),
            printable_path(&journal)
        ),
    ))
}

fn newer_lineage_error(path: &Path, versions: &[i64]) -> DbError {
    let listed: Vec<String> = versions.iter().map(i64::to_string).collect();
    DbError::new(
        "db_newer_lineage",
        format!(
            "zynk: the database at {} was migrated by a NEWER zynk (migration versions {} are \
             unknown to this build); refusing to open it. Upgrade zynk, or restore a database that \
             matches this build.",
            printable_path(path),
            listed.join(", ")
        ),
    )
}

fn target_changed_error(path: &Path) -> DbError {
    DbError::new(
        "db_target_changed",
        format!(
            "zynk: the file at {} was replaced while the database was being initialized; nothing \
             was written to the new file. Retry once the path is stable (`zynk db status` to inspect).",
            printable_path(path)
        ),
    )
}

/// Exclusive advisory lock beside the DB (`<db>.init-lock`) that serializes first-time initialization
/// across processes. sqlx creates its `_sqlx_migrations` ledger before the first migration commits, so
/// without this a second opener could see a ledger-only DB, classify it as FOREIGN (ADR 0008) and exit —
/// the named-session startup race. The lock spans only the open (milliseconds once the DB exists) and the
/// OS releases it if the holder dies. The lock file itself carries no data.
struct InitLock(std::fs::File);

/// Upper bound on waiting for another process's first-time initialization. A fresh DB migrates in
/// well under a second even under load; this caps a pathological holder, and a server start that hits
/// it is FATAL (never a degraded server), so keep it short enough for `session stop`'s contract.
const INIT_LOCK_DEADLINE: Duration = Duration::from_secs(5);

const INIT_LOCK_POLL: Duration = Duration::from_millis(10);

fn init_lock_path(db_path: &Path) -> std::path::PathBuf {
    let file_name = db_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "zynk.db".to_string());
    db_path.with_file_name(format!("{file_name}.init-lock"))
}

/// Read the user-table set of an OPEN connection (excludes sqlite/fts internals).
async fn user_table_names(conn: &mut SqliteConnection) -> Result<Vec<String>, DbError> {
    // The DISPLAY list: the same complete object set the decision uses (`schema_objects`), reduced to
    // tables and without FTS shadow/suffixed names; every name is escaped for terminals and logs.
    // Classification never depends on this list.
    const HIDDEN_SUFFIXES: &[&[u8]] = &[
        b"_fts",
        b"_data",
        b"_idx",
        b"_content",
        b"_docsize",
        b"_config",
    ];
    let mut names: Vec<String> = schema_objects(conn)
        .await?
        .into_iter()
        .filter(|object| object.kind == "table")
        .filter(|object| {
            !HIDDEN_SUFFIXES
                .iter()
                .any(|suffix| object.name.ends_with(suffix))
                && !object
                    .name
                    .windows(b"_fts_".len())
                    .any(|window| window == b"_fts_")
        })
        .map(|object| printable_name(&object.name))
        .collect();
    names.sort();
    Ok(names)
}

/// Classify an OPEN connection (ADR 0008) from the COMPLETE, LOSSLESS schema-object set; positive
/// native recognition is by migration PROVENANCE (our ledger checksums), never by table names.
///
/// All reads happen inside ONE read transaction so the schema objects, the ledger rows and the
/// currentness verdict come from a single SQLite snapshot: without that, a concurrent initializer's
/// first migration could commit between two SELECTs and a genuine native initialization would look
/// like a foreign ledger (Gate-2 round 4, item 2). The transaction is rolled back before returning,
/// so a caller that goes on to wait for the init lock holds no snapshot while waiting.
async fn classify_open_conn(
    conn: &mut SqliteConnection,
) -> Result<(DbClassification, MigrationState), DbError> {
    classify_open_conn_with_hook(conn, &mut || {}).await
}

/// The production wrapper with an interleaving hook that runs between the schema-object read and the
/// ledger read — a no-op in production; tests use it to commit a concurrent initializer at exactly
/// that point and prove the wrapper's read transaction pins ONE snapshot.
async fn classify_open_conn_with_hook(
    conn: &mut SqliteConnection,
    after_schema_read: &mut dyn FnMut(),
) -> Result<(DbClassification, MigrationState), DbError> {
    let mut tx = conn.begin().await?;
    let inspection = classify_snapshot(&mut tx, after_schema_read).await;
    tx.rollback().await?;
    inspection
}

/// The classification proper, evaluated on whatever snapshot `conn` currently holds (a read
/// transaction the caller began — `classify_open_conn` — or, in tests, one pinned deliberately).
async fn classify_snapshot(
    conn: &mut SqliteConnection,
    after_schema_read: &mut dyn FnMut(),
) -> Result<(DbClassification, MigrationState), DbError> {
    // Every schema object counts — tables, views, indexes and triggers — with names read as bytes so
    // a name that is not valid UTF-8 still counts (it is never dropped). `user_table_names` is a
    // DISPLAY view that hides FTS-shadow/suffixed names; it never drives this decision.
    let objects = schema_objects(conn).await?;
    after_schema_read();
    if objects.is_empty() {
        let application_id: i64 = sqlx::query_scalar("PRAGMA application_id")
            .fetch_one(&mut *conn)
            .await?;
        if application_id == 0 {
            return Ok((DbClassification::Empty, MigrationState::Pending));
        }
    }
    if !valid_marker(conn, &objects).await? {
        return Ok((
            DbClassification::Foreign {
                tables: user_table_names(conn).await?,
            },
            MigrationState::Current,
        ));
    }
    let ledger_present = objects
        .iter()
        .any(|object| object.kind == "table" && object.name == b"_sqlx_migrations");
    if ledger_present && !ledger_structure_is_canonical(conn).await? {
        // A table that merely BORROWS the ledger's name is foreign schema: neither the empty-ledger
        // initialization exception nor native recognition applies, and the writable open (which
        // rewrites the header for WAL) must never happen (Gate-2 round 5).
        let mut tables = user_table_names(conn).await?;
        if tables.is_empty() {
            tables = objects.iter().map(SchemaObject::display).collect();
        }
        return Ok((
            DbClassification::Foreign { tables },
            MigrationState::Current,
        ));
    }
    if (!ledger_present || ledger_rows(conn).await?.is_empty())
        && schema_matches_prefix(conn, &objects, 0).await?
    {
        return Ok((DbClassification::Native, MigrationState::Pending));
    }
    if ledger_present {
        if let Some(state) = native_lineage(conn, &objects).await? {
            return Ok((DbClassification::Native, state));
        }
    }
    let mut tables = user_table_names(conn).await?;
    if tables.is_empty() {
        tables = objects.iter().map(SchemaObject::display).collect();
    }
    Ok((
        DbClassification::Foreign { tables },
        MigrationState::Current,
    ))
}

/// Positive native recognition = migration PROVENANCE, never table names. Returns
/// `Some(state)` when the ledger is ours, `None` otherwise.
///
/// The rule, in order:
///
/// 1. every recorded row must have `success` equal to the literal integer `1` (what sqlx writes) — a
///    failed/dirty row or any other value is an unknown state, not ours;
/// 2. the recorded versions we know must be a valid PREFIX of the built-in migration list and carry OUR
///    checksums — our migrator applies in order, so `{1, 3}` is not a state it can produce;
/// 3. a recorded version we do not know is tolerated only when it is NEWER than everything built in
///    (a database migrated by a newer zynk stays ours; the migrator then reports the mismatch);
/// 4. the lineage tables must exist.
///
/// This recognizes accidental foreign lineage; it is not authentication against a deliberately
/// fabricated ledger (checksums are public), and it does not need to be for ADR 0008's threat model.
async fn native_lineage(
    conn: &mut SqliteConnection,
    objects: &[SchemaObject],
) -> Result<Option<MigrationState>, DbError> {
    let rows = ledger_rows(conn).await?;
    if rows.is_empty() || rows.iter().any(|(_, _, success)| *success != 1) {
        return Ok(None);
    }
    let ours: Vec<_> = MIGRATOR.iter().collect();
    let newest_ours = ours.iter().map(|m| m.version).max().unwrap_or(0);
    let mut known: Vec<i64> = Vec::new();
    let mut newer: Vec<i64> = Vec::new();
    for (version, checksum, _) in &rows {
        match ours.iter().find(|m| m.version == *version) {
            Some(m) if m.checksum.as_ref() == checksum.as_slice() => known.push(*version),
            Some(_) => return Ok(None), // known version, foreign checksum
            None if *version > newest_ours => newer.push(*version), // newer zynk
            None => return Ok(None),    // unknown older version interleaved
        }
    }
    known.sort_unstable();
    let expected_prefix: Vec<i64> = ours.iter().take(known.len()).map(|m| m.version).collect();
    if known.is_empty() || known != expected_prefix {
        return Ok(None);
    }
    // A newer zynk records EVERY built-in migration before adding its own: a partial known prefix
    // plus unknown newer rows is not serially producible (Gate-3 round 2) — fail closed.
    if !newer.is_empty() && known.len() < ours.len() {
        return Ok(None);
    }
    let lineage_tables = NATIVE_LINEAGE_TABLES.iter().all(|table| {
        objects
            .iter()
            .any(|object| object.kind == "table" && object.name == table.as_bytes())
    });
    if !lineage_tables {
        return Ok(None);
    }
    // Current = every built-in migration is recorded. Only a CURRENT native DB may open without the
    // init lock: sqlx's SQLite migrator has no cross-process lock of its own, so pending upgrades must
    // be serialized exactly like first-time initialization. Newer = ours, but migrated by a newer
    // zynk: this build must not open it (the migrator would reject the unknown versions).
    if !newer.is_empty() {
        newer.sort_unstable();
        return Ok(Some(MigrationState::Newer(newer)));
    }
    if !schema_matches_prefix(conn, objects, known.len()).await? {
        return Ok(None);
    }
    Ok(Some(if known.len() < ours.len() {
        MigrationState::Pending
    } else {
        MigrationState::Current
    }))
}

/// The canonical sqlx SQLite migration ledger (sqlx-sqlite 0.8.6 `migrate.rs`): `(name, declared type,
/// NOT NULL, default expression, primary key)`. The empty-ledger initialization exception and native
/// recognition apply ONLY to a table with exactly this structure.
const CANONICAL_LEDGER_COLUMNS: &[(&str, &str, bool, Option<&str>, bool)] = &[
    ("version", "BIGINT", false, None, true),
    ("description", "TEXT", true, None, false),
    (
        "installed_on",
        "TIMESTAMP",
        true,
        Some("CURRENT_TIMESTAMP"),
        false,
    ),
    ("success", "BOOLEAN", true, None, false),
    ("checksum", "BLOB", true, None, false),
    ("execution_time", "BIGINT", true, None, false),
];

/// The exact column definitions of the supported sqlx ledger, in declaration order, as they appear in
/// `sqlite_master.sql` after whitespace normalization. This is a deliberately NARROW supported-DDL
/// policy (Gate-2 round 6), not a SQL parser: anything the pinned sqlx initializer cannot produce is
/// foreign — including CHECK / FOREIGN KEY constraints and generated columns, which
/// `PRAGMA table_info` cannot see.
const CANONICAL_LEDGER_DDL_COLUMNS: &[&str] = &[
    "version BIGINT PRIMARY KEY",
    "description TEXT NOT NULL",
    "installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP",
    "success BOOLEAN NOT NULL",
    "checksum BLOB NOT NULL",
    "execution_time BIGINT NOT NULL",
];

/// Validates `_sqlx_migrations` on the caller's snapshot, two ways: (1) `PRAGMA table_xinfo`
/// (which, unlike `table_info`, lists hidden/generated columns) must report exactly the canonical
/// columns and nothing hidden; (2) the stored `CREATE TABLE` text must normalize to exactly the
/// canonical column list — no table constraints, no generated columns, no trailing table options.
async fn ledger_structure_is_canonical(conn: &mut SqliteConnection) -> Result<bool, DbError> {
    let rows = sqlx::query("PRAGMA table_xinfo(_sqlx_migrations)")
        .fetch_all(&mut *conn)
        .await?;
    if rows.len() != CANONICAL_LEDGER_COLUMNS.len() {
        return Ok(false);
    }
    for row in rows {
        let name = row.try_get::<String, _>("name")?;
        let declared = row.try_get::<String, _>("type")?;
        let not_null = row.try_get::<i64, _>("notnull")? != 0;
        let default = row.try_get::<Option<String>, _>("dflt_value")?;
        let primary_key = row.try_get::<i64, _>("pk")? != 0;
        let hidden = row.try_get::<i64, _>("hidden")?;
        let Some((_, expected_type, expected_not_null, expected_default, expected_pk)) =
            CANONICAL_LEDGER_COLUMNS
                .iter()
                .find(|(expected_name, ..)| *expected_name == name)
        else {
            return Ok(false);
        };
        let default_matches = match (default.as_deref(), expected_default) {
            (None, None) => true,
            (Some(actual), Some(expected)) => actual.trim().eq_ignore_ascii_case(expected),
            _ => false,
        };
        if hidden != 0
            || !declared.eq_ignore_ascii_case(expected_type)
            || not_null != *expected_not_null
            || !default_matches
            || primary_key != *expected_pk
        {
            return Ok(false);
        }
    }
    let ddl: Option<String> = sqlx::query_scalar(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations'",
    )
    .fetch_optional(&mut *conn)
    .await?
    .flatten();
    Ok(ddl.as_deref().is_some_and(ledger_ddl_is_canonical))
}

/// Narrow supported-DDL check on the stored `CREATE TABLE` text: whitespace-normalized head must be
/// `CREATE TABLE [IF NOT EXISTS] _sqlx_migrations`, the parenthesized body must contain NO nested
/// parentheses (which rules out CHECK / FOREIGN KEY / GENERATED ALWAYS AS), split at commas into
/// exactly the canonical definitions in order, and nothing may follow the closing parenthesis.
fn ledger_ddl_is_canonical(sql: &str) -> bool {
    let collapsed = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    let Some(open) = collapsed.find('(') else {
        return false;
    };
    let Some(close) = collapsed.rfind(')') else {
        return false;
    };
    if close < open || !collapsed[close + 1..].trim().is_empty() {
        return false;
    }
    let head = collapsed[..open].trim().to_ascii_lowercase();
    if head != "create table _sqlx_migrations"
        && head != "create table if not exists _sqlx_migrations"
    {
        return false;
    }
    let body = &collapsed[open + 1..close];
    if body.contains('(') || body.contains(')') {
        return false;
    }
    let definitions: Vec<String> = body
        .split(',')
        .map(|definition| definition.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect();
    definitions.len() == CANONICAL_LEDGER_DDL_COLUMNS.len()
        && definitions
            .iter()
            .zip(CANONICAL_LEDGER_DDL_COLUMNS)
            .all(|(actual, expected)| actual.eq_ignore_ascii_case(expected))
}

/// One `sqlite_master` row: `kind` is table/index/view/trigger; `name` is the raw byte string.
#[derive(Debug, PartialEq, Eq)]
struct SchemaObject {
    kind: String,
    name: Vec<u8>,
    tbl_name: Vec<u8>,
    /// The recorded DDL as bytes: a non-UTF-8 object NAME makes its DDL non-UTF-8 too, and such an
    /// object must still count (fail closed), never error out of the decision.
    sql: Option<Vec<u8>>,
}

/// SQLite's own bookkeeping tables and the exact DDL it records for them (`build.c`, `analyze.c`).
const SQLITE_OWNED_TABLES: &[(&str, &str)] = &[
    ("sqlite_sequence", "CREATE TABLE sqlite_sequence(name,seq)"),
    ("sqlite_stat1", "CREATE TABLE sqlite_stat1(tbl,idx,stat)"),
    (
        "sqlite_stat4",
        "CREATE TABLE sqlite_stat4(tbl,idx,neq,nlt,ndlt,sample)",
    ),
];

/// `sqlite_autoindex_<table>_<N>` for exactly `table`, with a nonempty decimal `N`.
fn autoindex_name_matches(name: &[u8], table: &[u8]) -> bool {
    const PREFIX: &[u8] = b"sqlite_autoindex_";
    let Some(rest) = name.strip_prefix(PREFIX) else {
        return false;
    };
    let Some(rest) = rest.strip_prefix(table) else {
        return false;
    };
    let Some(digits) = rest.strip_prefix(b"_") else {
        return false;
    };
    !digits.is_empty() && digits.iter().all(u8::is_ascii_digit)
}

/// A path for terminals and logs: control characters escaped like `printable_name`.
pub fn printable_path(path: &Path) -> String {
    printable_name(path.display().to_string().as_bytes())
}

/// Characters that must never reach a terminal or log raw: the C0/C1 controls (`char::is_control`)
/// plus the Unicode format, bidi and invisible characters and the line/paragraph separators, which
/// can reorder, hide or split displayed text (Gate-3 round 3: a U+202E table name printed raw).
/// The list is the Unicode `Cf` category plus `Zl`/`Zp`, spelled out because `std` has no category
/// query; escaped with `escape_default` (`\u{202e}`).
pub fn is_terminal_hostile(c: char) -> bool {
    c.is_control()
        || matches!(
            u32::from(c),
            0x00AD
                | 0x0600..=0x0605
                | 0x061C
                | 0x06DD
                | 0x070F
                | 0x0890..=0x0891
                | 0x08E2
                | 0x180E
                | 0x200B..=0x200F
                | 0x2028..=0x202E
                | 0x2060..=0x2064
                | 0x2066..=0x206F
                | 0xFEFF
                | 0xFFF9..=0xFFFB
                | 0x110BD
                | 0x110CD
                | 0x13430..=0x1343F
                | 0x1BCA0..=0x1BCA3
                | 0x1D173..=0x1D17A
                | 0xE0001
                | 0xE0020..=0xE007F
        )
}

/// A schema name for terminals and logs: valid UTF-8 with every terminal-hostile character (LF,
/// ESC, C1, Unicode format/bidi controls) escaped so a hostile name cannot inject or reorder
/// terminal or log text; other bytes as hex.
fn printable_name(name: &[u8]) -> String {
    match std::str::from_utf8(name) {
        Ok(name) => name
            .chars()
            .map(|c| {
                if is_terminal_hostile(c) {
                    c.escape_default().to_string()
                } else {
                    c.to_string()
                }
            })
            .collect(),
        Err(_) => format!("<non-utf8 0x{}>", hex(name)),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Every schema object of any type, losslessly (a decode failure is an error, never a silently
/// dropped row), minus the entries SQLite itself maintains — recognized by exact shape, see
/// `SchemaObject::is_sqlite_owned`.
async fn schema_objects(conn: &mut SqliteConnection) -> Result<Vec<SchemaObject>, DbError> {
    let rows = sqlx::query(
        "SELECT type, CAST(name AS BLOB) AS name, CAST(tbl_name AS BLOB) AS tbl_name, \
         CAST(sql AS BLOB) AS sql FROM sqlite_master ORDER BY type, name",
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut objects = Vec::with_capacity(rows.len());
    for row in rows {
        objects.push(SchemaObject {
            kind: row.try_get::<String, _>("type")?,
            name: row.try_get::<Vec<u8>, _>("name")?,
            tbl_name: row.try_get::<Vec<u8>, _>("tbl_name")?,
            sql: row.try_get::<Option<Vec<u8>>, _>("sql")?,
        });
    }
    let tables: Vec<&[u8]> = objects
        .iter()
        .filter(|object| object.kind == "table")
        .map(|object| object.name.as_slice())
        .collect();
    let owned: Vec<bool> = objects
        .iter()
        .map(|object| object.is_sqlite_owned(&tables))
        .collect();
    Ok(objects
        .into_iter()
        .zip(owned)
        .filter(|(_, owned)| !owned)
        .map(|(object, _)| object)
        .collect())
}

/// `(version, checksum, success)` of every migration the ledger records; `success` is read as the
/// stored integer so the rule can require the literal `1` rather than any truthy value.
async fn ledger_rows(conn: &mut SqliteConnection) -> Result<Vec<(i64, Vec<u8>, i64)>, DbError> {
    let rows =
        sqlx::query("SELECT version, checksum, success FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&mut *conn)
            .await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push((
            row.try_get::<i64, _>("version")?,
            row.try_get::<Vec<u8>, _>("checksum")?,
            row.try_get::<i64, _>("success")?,
        ));
    }
    Ok(out)
}

/// Classify the DB at `path` WITHOUT mutating it (ADR 0008). Opens read-only
/// (never `create_if_missing`), so a missing/0-byte file is `Absent`. Used by
/// `zynk db status` and as the basis for the open-time guard.
pub async fn classify_db_at(path: &Path) -> Result<DbClassification, DbError> {
    Ok(inspect_db_at(path).await?.0)
}

/// `classify_db_at` plus the migration state (`db status` must never call a database this build
/// cannot open "ready").
pub async fn classify_db_at_with_state(
    path: &Path,
) -> Result<(DbClassification, MigrationState), DbError> {
    inspect_db_at(path).await
}

/// `classify_db_at` plus whether the built-in migrator still has work to do on it (always `true`
/// for Absent/Empty; meaningful for Native). Read-only like `classify_db_at` (ADR 0011: existing data
/// bytes are never modified).
async fn inspect_db_at(path: &Path) -> Result<(DbClassification, MigrationState), DbError> {
    super::embed::vec::register_sqlite_vec();
    let resolved = sqlite_effective_path(path)?;
    let path = resolved.as_path();
    refuse_orphan_sidecars(path)?;
    refuse_hot_journal(path)?;
    if !main_file_present(path)? {
        return Ok((DbClassification::Absent, MigrationState::Pending));
    }
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(false)
        .read_only(true);
    // Durable boundary (ADR 0011): a read-only inspection never modifies EXISTING data bytes — the
    // main database file and any existing `-wal` journal content. To read a WAL-mode database SQLite
    // may create an empty `-wal` and create/update the `-shm` wal-index (reconstructible coordination
    // state); EXCLUSIVE locking mode would avoid that but cannot coexist with a running server's
    // connection, and `immutable=1` would ignore live WAL content.
    let mut conn = SqliteConnection::connect_with(&options).await?;
    let inspection = classify_open_conn(&mut conn).await?;
    let _ = conn.close().await;
    Ok(inspection)
}

/// The zynk-branded fail-closed error for a foreign DB at `path`.
pub fn foreign_db_error(path: &Path, tables: &[String]) -> DbError {
    let found = if tables.is_empty() {
        "unrecognized schema".to_string()
    } else {
        format!("found tables: {}", tables.join(", "))
    };
    DbError::new(
        "db_foreign_conflict",
        format!(
            "zynk: refusing to open a non-native database at {} ({found}). \
             zynk will NEVER migrate or overwrite a foreign database. \
             Archive the v3/foreign database bundle (including WAL) first, then let zynk create a native DB — \
             run `zynk db status` to inspect, or `zynk db adopt` \
             to move the existing file aside non-destructively and start an empty v4 store (e.g. \
             {}.wrapper-backup-N).",
            printable_path(path),
            printable_path(path)
        ),
    )
}

async fn apply_pragmas(conn: &mut SqliteConnection) -> Result<(), DbError> {
    conn.execute("PRAGMA foreign_keys = ON").await?;
    conn.execute("PRAGMA journal_mode = WAL").await?;
    conn.execute("PRAGMA synchronous = NORMAL").await?;
    conn.execute("PRAGMA busy_timeout = 2000").await?;
    conn.execute("PRAGMA page_size = 4096").await?;
    let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
        .fetch_one(&mut *conn)
        .await?;
    let synchronous: i64 = sqlx::query_scalar("PRAGMA synchronous")
        .fetch_one(&mut *conn)
        .await?;
    let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
        .fetch_one(&mut *conn)
        .await?;
    if mode != "wal" || synchronous != 1 || foreign_keys != 1 {
        return Err(DbError::new(
            "db_config_failed",
            "WAL/NORMAL/foreign_keys readback did not match",
        ));
    }
    Ok(())
}

async fn bootstrap(
    conn: &mut SqliteConnection,
    identity: &super::StoreIdentity,
) -> Result<(), DbError> {
    if identity.backend_host_id.is_empty() || identity.zynk_instance_id.is_empty() {
        return Err(DbError::new("db_identity_mismatch", "empty store identity"));
    }
    let mut tx = conn.begin().await?;
    sqlx::raw_sql(BOOTSTRAP).execute(&mut *tx).await?;
    sqlx::query("INSERT INTO v4_store_identity VALUES (1,'zynk-message-v4',4,?,?,?)")
        .bind(&identity.backend_host_id)
        .bind(&identity.zynk_instance_id)
        .bind(
            time::OffsetDateTime::now_utc()
                .format(&time::format_description::well_known::Rfc3339)
                .map_err(|e| DbError::new("clock_error", e.to_string()))?,
        )
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

async fn preflight_existing(path: &Path, scope: StoreScope<'_>) -> Result<(), DbError> {
    let (classification, state) = classify_db_at_with_state(path).await?;
    match classification {
        DbClassification::Foreign { tables } => return Err(foreign_db_error(path, &tables)),
        DbClassification::Native => {
            if let MigrationState::Newer(versions) = state {
                return Err(newer_lineage_error(path, &versions));
            }
            let options = SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(false)
                .read_only(true);
            let mut conn = SqliteConnection::connect_with(&options).await?;
            let result = verify_store_identity(&mut conn, scope).await;
            let _ = conn.close().await;
            result?;
        }
        _ if matches!(scope, StoreScope::PreviouslyBound(_)) => {
            return Err(unbound_without_backend())
        }
        _ => {}
    }
    Ok(())
}

async fn verify_store_identity(
    conn: &mut SqliteConnection,
    scope: StoreScope<'_>,
) -> Result<super::StoreIdentity, DbError> {
    let row = sqlx::query(
        "SELECT backend_host_id,zynk_instance_id FROM v4_store_identity WHERE singleton=1",
    )
    .fetch_one(&mut *conn)
    .await?;
    let identity = super::StoreIdentity {
        backend_host_id: row.try_get(0)?,
        zynk_instance_id: row.try_get(1)?,
    };
    let matches = match scope {
        StoreScope::Live(expected) => identity == *expected,
        StoreScope::PreviouslyBound(instance) => identity.zynk_instance_id == instance,
    };
    if !matches {
        return Err(DbError::new("db_identity_mismatch", "store belongs to a different backend host or stable zynk instance; select its original instance, never rebind it"));
    }
    Ok(identity)
}

async fn valid_marker(
    conn: &mut SqliteConnection,
    objects: &[SchemaObject],
) -> Result<bool, DbError> {
    let application_id: i64 = sqlx::query_scalar("PRAGMA application_id")
        .fetch_one(&mut *conn)
        .await?;
    if application_id != APPLICATION_ID
        || !objects
            .iter()
            .any(|o| o.kind == "table" && o.name == b"v4_store_identity")
    {
        return Ok(false);
    }
    let valid = sqlx::query_scalar::<_, i64>(
        "SELECT count(*) = 1 AND min(singleton)=1 AND min(format)='zynk-message-v4' AND min(format_version)=4 AND min(length(backend_host_id))>0 AND min(length(zynk_instance_id))>0 FROM v4_store_identity"
    ).fetch_one(&mut *conn).await;
    Ok(matches!(valid, Ok(1)))
}

// Compare schema through SQLite itself, not a home-grown SQL parser. The
// checksum ledger and catalog must describe exactly the same committed prefix.
async fn schema_matches_prefix(
    conn: &mut SqliteConnection,
    actual: &[SchemaObject],
    count: usize,
) -> Result<bool, DbError> {
    let mut expected = SqliteConnection::connect(":memory:").await?;
    sqlx::raw_sql(BOOTSTRAP).execute(&mut expected).await?;
    for migration in MIGRATOR.iter().take(count) {
        sqlx::raw_sql(migration.sql.clone())
            .execute(&mut expected)
            .await?;
    }
    if count >= 2 {
        let base_objects = schema_objects(&mut expected).await?;
        let models: Vec<(String, i64)> =
            sqlx::query_as("SELECT vec_table, dim FROM embedding_models")
                .fetch_all(&mut *conn)
                .await?;
        let mut claimed = std::collections::HashSet::new();
        for (table, dim) in models {
            let Ok(dim) = usize::try_from(dim) else {
                expected.close().await?;
                return Ok(false);
            };
            if dim == 0
                || !super::embed::vec::is_safe_identifier(&table)
                || !claimed.insert(table.to_ascii_lowercase())
                || base_objects
                    .iter()
                    .any(|o| o.name.eq_ignore_ascii_case(table.as_bytes()))
            {
                expected.close().await?;
                return Ok(false);
            }
            if actual.iter().any(|o| o.name == table.as_bytes()) {
                if schema_objects(&mut expected)
                    .await?
                    .iter()
                    .any(|o| o.name.eq_ignore_ascii_case(table.as_bytes()))
                {
                    expected.close().await?;
                    return Ok(false);
                }
                // Lazy indexes are native only when SQLite reproduces their
                // complete catalog (including shadow tables) from model metadata.
                if super::embed::vec::ensure_vec0_table(&mut expected, &table, dim)
                    .await
                    .is_err()
                {
                    expected.close().await?;
                    return Ok(false);
                }
            }
        }
    }
    let expected_objects = schema_objects(&mut expected).await?;
    expected.close().await?;
    Ok(actual
        .iter()
        .filter(|o| o.name != b"_sqlx_migrations")
        .eq(expected_objects.iter()))
}

impl DbError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::error::Error for DbError {}

impl std::fmt::Display for DbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl From<sqlx::Error> for DbError {
    fn from(err: sqlx::Error) -> Self {
        match &err {
            sqlx::Error::Database(db) if db.code().as_deref() == Some("5") => {
                DbError::new("persistence_busy", err.to_string())
            }
            _ => DbError::new("db_error", err.to_string()),
        }
    }
}

impl From<std::io::Error> for DbError {
    fn from(err: std::io::Error) -> Self {
        DbError::new("db_io_error", err.to_string())
    }
}

impl InitLock {
    async fn acquire(db_path: &Path) -> Result<Self, DbError> {
        Self::acquire_with_deadline(db_path, INIT_LOCK_DEADLINE).await
    }

    /// Cooperative acquisition: `try_lock` + an async sleep instead of a blocking `lock()`, so two
    /// openers polled on ONE executor cannot deadlock (the holder must be able to resume and release)
    /// and the wait is bounded by `deadline`.
    async fn acquire_with_deadline(db_path: &Path, deadline: Duration) -> Result<Self, DbError> {
        let lock_path = init_lock_path(db_path);
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        let started = std::time::Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self(file)),
                Err(std::fs::TryLockError::WouldBlock) => {
                    if started.elapsed() >= deadline {
                        return Err(DbError::new(
                            "db_init_lock_timeout",
                            format!(
                                "zynk: another zynk process has held the database init lock at {} \
                                 for more than {deadline:?}; the lock is released when that process \
                                 finishes initializing or exits — retry afterwards",
                                printable_path(&lock_path)
                            ),
                        ));
                    }
                    tokio::time::sleep(INIT_LOCK_POLL).await;
                }
                Err(std::fs::TryLockError::Error(err)) => return Err(err.into()),
            }
        }
    }
}

impl Drop for InitLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

impl SchemaObject {
    fn display(&self) -> String {
        format!("{}:{}", self.kind, printable_name(&self.name))
    }

    /// An entry SQLite itself maintains, recognized by EXACT kind/name/shape — never by its
    /// `sqlite_` prefix alone, which a raw catalog edit can forge onto a readable user table
    /// (Gate-3 round 2): the implicit UNIQUE/PRIMARY KEY autoindex of a table that is present, and
    /// the AUTOINCREMENT / ANALYZE bookkeeping tables with their fixed DDL. Catalog text is compared
    /// as UTF-8 bytes: a database with another text encoding (UTF-16) cannot be zynk's, so its
    /// bookkeeping entries count as foreign schema — conservative by design, never a write hole.
    fn is_sqlite_owned(&self, tables: &[&[u8]]) -> bool {
        match self.kind.as_str() {
            "index" => {
                self.sql.is_none()
                    && tables.contains(&self.tbl_name.as_slice())
                    && autoindex_name_matches(&self.name, &self.tbl_name)
            }
            "table" => {
                self.tbl_name == self.name
                    && SQLITE_OWNED_TABLES.iter().any(|(name, ddl)| {
                        self.name == name.as_bytes() && self.sql.as_deref() == Some(ddl.as_bytes())
                    })
            }
            _ => false,
        }
    }
}
