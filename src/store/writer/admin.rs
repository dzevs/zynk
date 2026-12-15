use super::*;
use crate::store::{db, lease::WriterLease};

pub(super) struct ActorStore {
    connection: Option<SqliteConnection>,
    lease: WriterLease,
    initialization_error: Option<DbError>,
}

impl ActorStore {
    pub(super) async fn open(
        path: &Path,
        identity: &StoreIdentity,
        epoch: &Epoch,
    ) -> Result<Self, DbError> {
        let lease = WriterLease::acquire(path)?;
        let connection = match db::classify_db_at(lease.path()).await? {
            db::DbClassification::Foreign { .. } => None,
            _ => Some(initialize(lease.path(), identity, epoch).await?),
        };
        Ok(Self {
            connection,
            lease,
            initialization_error: None,
        })
    }

    pub(super) async fn open_bound(
        path: &Path,
        instance: &str,
        epoch: &Epoch,
    ) -> Result<(Self, StoreIdentity), DbError> {
        db::require_bound_path(path)?;
        let lease = WriterLease::acquire(path)?;
        let (connection, identity) =
            db::open_bound_at_without_recovery(lease.path(), instance).await?;
        Ok((
            Self {
                connection: Some(recover(connection, &identity, epoch).await?),
                lease,
                initialization_error: None,
            },
            identity,
        ))
    }

    pub(super) fn ready(&self) -> Result<(), DbError> {
        if self.connection.is_some() {
            Ok(())
        } else {
            Err(self
                .initialization_error
                .clone()
                .unwrap_or_else(|| unavailable(self.lease.path())))
        }
    }

    pub(super) fn connection(&mut self) -> Result<&mut SqliteConnection, DbError> {
        self.ready()?;
        self.connection
            .as_mut()
            .ok_or_else(|| unavailable(self.lease.path()))
    }

    pub(super) async fn status(&mut self) -> Result<serde_json::Value, DbError> {
        match self.connection.as_mut() {
            Some(connection) => {
                let mut status = store_status(connection).await?;
                status["state"] = "native".into();
                status["ready"] = true.into();
                status["path"] = self.lease.path().to_string_lossy().into_owned().into();
                Ok(status)
            }
            None => Ok(match &self.initialization_error {
                Some(error) => {
                    serde_json::json!({"state":"unavailable","ready":false,"path":self.lease.path(),"code":error.code,"message":error.message,"next":error.message})
                }
                None => {
                    serde_json::json!({"state":"foreign","ready":false,"path":self.lease.path(),"code":"store_unavailable","next":"Archive the v3/foreign database bundle first; zynk db adopt explicitly relocates it; no content import"})
                }
            }),
        }
    }

    pub(super) async fn relocate(
        &mut self,
        context: &WriterContext,
    ) -> Result<serde_json::Value, DbError> {
        self.relocate_using(context, crate::store::cutover::relocate_aside)
            .await
    }

    async fn relocate_using(
        &mut self,
        context: &WriterContext,
        relocate: impl FnOnce(&Path) -> Result<crate::store::cutover::RelocateOutcome, String>,
    ) -> Result<serde_json::Value, DbError> {
        if let Some(error) = &self.initialization_error {
            return Err(error.clone());
        }
        if self.connection.is_some() {
            return Err(DbError::new(
                "db_native_refused",
                "a native v4 store is never relocated; foreign-content import is not implemented",
            ));
        }
        self.lease.validate_path()?;
        if !matches!(
            db::classify_db_at(self.lease.path()).await?,
            db::DbClassification::Foreign { .. }
        ) {
            return Err(DbError::new("db_native_refused", "the configured file is no longer classified foreign; nothing was relocated; restart to inspect it"));
        }
        let moved = relocate(self.lease.path())
            .map_err(|message| DbError::new("db_relocation_failed", message))?;
        // The same actor and lease own both relocation and fresh initialization.
        match initialize(self.lease.path(), &context.identity, &context.epoch).await {
            Ok(connection) => self.connection = Some(connection),
            Err(error) => {
                let error = DbError::new("store_unavailable", format!("bundle preserved at {}; fresh v4 initialization failed [{}]: {}; restart the daemon to retry initialization; no content was imported", db::printable_path(&moved.moved_to), error.code, error.message));
                self.initialization_error = Some(error.clone());
                return Err(error);
            }
        }
        Ok(
            serde_json::json!({"result":"ok","moved_from":moved.moved_from,"moved_to":moved.moved_to,"members":moved.members,"imported":false,"next":"foreign bundle preserved; a fresh empty v4 store is ready; foreign-content import is not implemented"}),
        )
    }

    pub(super) async fn close(self) -> Result<(), DbError> {
        if let Some(connection) = self.connection {
            connection.close().await?;
        }
        Ok(())
    }
}

fn unavailable(path: &Path) -> DbError {
    DbError::new("store_unavailable", format!("store foreign or unavailable at {}; Archive the v3/foreign database bundle first; run zynk db adopt for explicit non-destructive relocation; no content import", db::printable_path(path)))
}

async fn initialize(
    path: &Path,
    identity: &StoreIdentity,
    epoch: &Epoch,
) -> Result<SqliteConnection, DbError> {
    recover(
        db::open_migrated_at_without_recovery(path, identity).await?,
        identity,
        epoch,
    )
    .await
}

async fn recover(
    mut connection: SqliteConnection,
    identity: &StoreIdentity,
    epoch: &Epoch,
) -> Result<SqliteConnection, DbError> {
    sqlx::query("INSERT INTO v4_recovery_epochs (id,started_at) VALUES (?,?)")
        .bind(epoch.hex())
        .bind(now_rfc3339())
        .execute(&mut connection)
        .await?;
    origin::recover(&mut connection, identity).await?;
    recover_interrupted(&mut connection).await?;
    crate::store::indexing::recover(&mut connection).await?;
    Ok(connection)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestTempDir;

    #[tokio::test]
    async fn fresh_initialization_failure_retains_the_backup_and_requires_restart_not_another_adopt(
    ) {
        let temp = TestTempDir::new();
        let path = temp.path().join("messages.db");
        let mut connection = SqliteConnection::connect_with(
            &sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(true),
        )
        .await
        .unwrap();
        sqlx::query("CREATE TABLE foreign_data (body TEXT)")
            .execute(&mut connection)
            .await
            .unwrap();
        connection.close().await.unwrap();
        let before = std::fs::read(&path).unwrap();
        let context = WriterContext {
            identity: StoreIdentity {
                backend_host_id: "host".into(),
                zynk_instance_id: "instance".into(),
            },
            namespace: "namespace".into(),
            epoch: Epoch::random().unwrap(),
            model: EmbeddingModel::Off,
            admission_barrier: Default::default(),
        };
        let mut store = ActorStore::open(&path, &context.identity, &context.epoch)
            .await
            .unwrap();
        let error = store
            .relocate_using(&context, |path| {
                let moved = crate::store::cutover::relocate_aside(path)?;
                // An owned competing entry makes fresh initialization fail after
                // the successful move. It must never be removed or adopted again.
                std::fs::create_dir(path).map_err(|e| e.to_string())?;
                Ok(moved)
            })
            .await
            .unwrap_err();
        assert_eq!(error.code, "store_unavailable");
        let backup = temp.path().join("messages.db.wrapper-backup-0/messages.db");
        assert_eq!(std::fs::read(&backup).unwrap(), before);
        assert!(path.is_dir());
        let status = store.status().await.unwrap();
        assert_eq!(status["state"], "unavailable");
        assert_eq!(status["ready"], false);
        assert!(status["next"].as_str().unwrap().contains("restart"));
        assert!(status["message"]
            .as_str()
            .unwrap()
            .contains("wrapper-backup-0"));
        assert!(store.ready().unwrap_err().message.contains("restart"));
        assert_eq!(
            store.relocate(&context).await.unwrap_err().code,
            "store_unavailable"
        );
        assert_eq!(std::fs::read(&backup).unwrap(), before);
        store.close().await.unwrap();
    }
}
