use crate::authorization::{
    Actor, Administrator, NamespaceRow, PackagePermissions, PermissionMutation,
};
use crate::namespace::{NamespacePolicy, Origin};
mod permissions;
use crate::config::{DatabaseConfig, StorageConfig};
use crate::npm::types::Maintainer;
use crate::npm::validate_tarball_digests;
use crate::repository::{
    AttachDistOutcome, ChangeStreamCursorRow, ClaimedSyncTask, DistRow, LocalManifestCommitParams,
    OrgMemberRow, OrganizationRow, PackageDownloadRow, PackageRow, PackageTagRow,
    PackageVersionRow, PreparedDist, ProcessLock, PublishCommitParams, Repository,
    StorageObjectMeta, SyncPackageCommitParams, SyncPackageCommitResult, SyncTaskRow,
    TeamMemberRow, TeamRow, TokenRow, UpstreamPackageDownloadRow, UserRow,
};
use crate::storage::Storage;
use crate::storage::backend::{EncodedFile, EncodedObject};
use anyhow::{Context, Result};
use async_trait::async_trait;
use futures::{StreamExt, stream::BoxStream};
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use sqlx::{Connection, MySql, MySqlConnection, Pool};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone)]
pub struct MysqlRepository {
    pool: Pool<MySql>,
    storage: Storage,
    policy: NamespacePolicy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChecksumTransition {
    Unchanged,
    Backfill,
    Conflict,
}

fn checksum_transition(old: Option<&str>, incoming: Option<&str>) -> ChecksumTransition {
    match (old, incoming) {
        (None, Some(_)) => ChecksumTransition::Backfill,
        (None, None) | (Some(_), Some(_)) if old == incoming => ChecksumTransition::Unchanged,
        _ => ChecksumTransition::Conflict,
    }
}

impl MysqlRepository {
    pub async fn new(
        db_config: &DatabaseConfig,
        storage_config: &StorageConfig,
        policy: NamespacePolicy,
    ) -> Result<Self> {
        let pool = sqlx::mysql::MySqlPoolOptions::new()
            .max_connections(db_config.max_connections)
            .connect(&db_config.uri)
            .await?;
        let storage = Storage::new(storage_config)?;
        Ok(Self {
            pool,
            storage,
            policy,
        })
    }

    pub async fn health_check(&self) -> bool {
        if sqlx::query_scalar!("SELECT 1")
            .fetch_one(&self.pool)
            .await
            .is_err()
        {
            return false;
        }
        self.storage.health_check().await
    }

    async fn reserve_dist(
        &self,
        path: &str,
        storage_sha256: &[u8; 32],
        stored_size: i64,
    ) -> Result<PreparedDist> {
        let mut connection = self.pool.acquire().await?;
        sqlx::query!(
            r#"INSERT INTO dists (storage_sha256, path, stored_size)
               VALUES (?, ?, ?)
               ON DUPLICATE KEY UPDATE id = LAST_INSERT_ID(id)"#,
            storage_sha256.as_slice(),
            path,
            stored_size
        )
        .execute(&mut *connection)
        .await?;
        let row = sqlx::query!(
            r#"SELECT id, storage_sha256, stored_size FROM dists WHERE path = ?"#,
            path
        )
        .fetch_one(&mut *connection)
        .await?;
        if row.storage_sha256.as_slice() != storage_sha256 || row.stored_size != stored_size {
            anyhow::bail!("CAS metadata mismatch for {path}");
        }
        Ok(PreparedDist::new(
            row.id as i64,
            path.to_string(),
            *storage_sha256,
            stored_size,
        ))
    }

    async fn prepare_encoded(&self, object: EncodedObject) -> Result<PreparedDist> {
        let prepared = self
            .reserve_dist(&object.path, &object.storage_sha256, object.stored_size)
            .await?;
        self.storage.put_encoded(&object).await?;
        Ok(prepared)
    }

    async fn prepare_encoded_file(&self, object: EncodedFile) -> Result<PreparedDist> {
        let prepared = self
            .reserve_dist(&object.path, &object.storage_sha256, object.stored_size)
            .await?;
        self.storage.put_encoded_file(&object).await?;
        Ok(prepared)
    }

    async fn validate_cached_tarball(
        &self,
        path: &str,
        shasum: Option<&str>,
        integrity: Option<&str>,
    ) -> Result<()> {
        let mut stream = self.storage.get_result(path).await?.into_stream();
        let mut sha1 = Sha1::new();
        let mut sha512 = Sha512::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            sha1.update(&chunk);
            sha512.update(&chunk);
        }
        validate_tarball_digests(&sha1.finalize(), &sha512.finalize(), shasum, integrity)
    }
}

#[async_trait]
impl Repository for MysqlRepository {
    fn search_store(&self) -> crate::search::store::SearchStore {
        crate::search::store::SearchStore::new(self.pool.clone(), self.policy.clone())
    }
    async fn get_namespace(&self, scope: &str) -> Result<Option<NamespaceRow>> {
        self.namespace(scope).await
    }
    async fn bind_user_namespace(&self, scope: &str, user_id: i64) -> Result<i64> {
        self.bind_personal_namespace(scope, user_id).await
    }
    async fn can_create_package(&self, actor: &Actor, fullname: &str) -> Result<()> {
        self.create_permission(actor, fullname).await
    }
    async fn batch_package_permissions(
        &self,
        user_id: i64,
        package_ids: &[i64],
    ) -> Result<HashMap<i64, PackagePermissions>> {
        self.permissions_batch(user_id, package_ids).await
    }
    async fn apply_permission_mutation(
        &self,
        actor: &Administrator,
        mutation: PermissionMutation,
    ) -> Result<Option<i64>> {
        self.mutate_permissions(actor, mutation).await
    }
    async fn list_collaborator_permissions(
        &self,
        package_id: i64,
    ) -> Result<Vec<(String, String)>> {
        self.collaborator_permissions(package_id).await
    }

    async fn storage_get_result(&self, key: &str) -> Result<object_store::GetResult> {
        self.storage.get_result(key).await
    }

    async fn delete_storage_objects(&self, keys: &[String]) -> Vec<(String, Result<()>)> {
        self.storage.delete_many(keys).await
    }

    fn list_storage_objects(&self, prefix: &str) -> BoxStream<'static, Result<StorageObjectMeta>> {
        self.storage
            .list_meta(prefix)
            .map(|meta| {
                let meta = meta?;
                Ok(StorageObjectMeta {
                    path: meta.location.to_string(),
                    last_modified: meta.last_modified,
                })
            })
            .boxed()
    }

    async fn migrate(&self) -> Result<()> {
        sqlx::migrate!("./migrations").run(&self.pool).await?;
        self.initialize_policy().await?;
        Ok(())
    }

    async fn try_acquire_process_lock(&self, name: &str) -> Result<Option<ProcessLock>> {
        let options = self.pool.connect_options();
        let mut connection = MySqlConnection::connect_with(options.as_ref()).await?;
        let database = sqlx::query_scalar!(r#"SELECT DATABASE() AS `database!`"#)
            .fetch_one(&mut connection)
            .await?;
        let namespace = hex::encode(Sha256::digest(database.as_bytes()));
        let name = format!("proxide:{}:{name}", &namespace[..16]);
        let acquired = sqlx::query_scalar!(r#"SELECT GET_LOCK(?, 0) AS `acquired`"#, name)
            .fetch_one(&mut connection)
            .await?;
        if acquired == Some(1) {
            Ok(Some(ProcessLock::new(name, connection)))
        } else {
            connection.close().await?;
            Ok(None)
        }
    }

    // ── content ──

    async fn get_content(&self, dist_id: i64) -> Result<(Vec<u8>, DistRow)> {
        let dist = self
            .get_dist(dist_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("dist not found: {dist_id}"))?;
        let data = self.storage.get(&dist.path).await?;
        Ok((data, dist))
    }

    async fn prepare_raw_dist(&self, data: Vec<u8>) -> Result<PreparedDist> {
        let object = self.storage.encode_raw(data)?;
        self.prepare_encoded(object).await
    }

    async fn prepare_raw_dist_file(
        &self,
        path: &std::path::Path,
        storage_sha256: [u8; 32],
        stored_size: i64,
    ) -> Result<PreparedDist> {
        let object = self
            .storage
            .encode_raw_file(path, storage_sha256, stored_size);
        self.prepare_encoded_file(object).await
    }

    async fn prepare_json_dist(&self, data: Vec<u8>) -> Result<PreparedDist> {
        let storage = self.storage.clone();
        let object = tokio::task::spawn_blocking(move || storage.encode_json(data))
            .await
            .map_err(|error| anyhow::anyhow!("JSON encoding task failed: {error}"))??;
        self.prepare_encoded(object).await
    }

    // ── packages ──

    async fn get_package_by_name(&self, name: &str) -> Result<Option<PackageRow>> {
        let origin = self.policy.classify(name)?;
        self.verify_policy().await?;
        let row = sqlx::query_as!(
            PackageRow,
            r#"SELECT id, name, scope, description, source, access, namespace_id, revision, abbreviated_dist_id, full_dist_id FROM packages WHERE name = ?"#,
            name
        )
        .fetch_optional(&self.pool)
        .await?;
        if let Some(pkg) = &row {
            if (origin == Origin::Local) != pkg.source.is_none() || pkg.name != name {
                return Err(crate::error::WebError::Conflict(
                    "package source or name conflicts with namespace policy".into(),
                )
                .into());
            }
        }
        Ok(row)
    }

    async fn list_packages(&self, offset: i64, limit: i64) -> Result<Vec<PackageRow>> {
        let rows = sqlx::query_as!(
            PackageRow,
            r#"SELECT id, name, scope, description, source, access, namespace_id, revision, abbreviated_dist_id, full_dist_id
               FROM packages ORDER BY id LIMIT ? OFFSET ?"#,
            limit,
            offset
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    async fn count_public_packages(&self) -> Result<i64> {
        self.verify_policy().await?;
        let scopes = self.policy.json();
        Ok(sqlx::query_scalar!(
            r#"SELECT COUNT(*) FROM packages p
            LEFT JOIN namespaces n ON n.id = p.namespace_id
            WHERE p.access = 'public' AND (
              (p.source IS NULL AND n.disabled = FALSE AND BINARY n.name = BINARY p.scope)
              OR (p.source IS NOT NULL AND p.namespace_id IS NULL AND NOT EXISTS (
                SELECT 1 FROM JSON_TABLE(?, '$[*]' COLUMNS(scope VARCHAR(256) PATH '$')) scopes
                WHERE BINARY scopes.scope = BINARY p.scope
              ))
            )"#,
            scopes
        )
        .fetch_one(&self.pool)
        .await?)
    }

    async fn count_packages(&self) -> Result<i64> {
        let row = sqlx::query!(r#"SELECT COUNT(*) AS `count` FROM packages"#)
            .fetch_one(&self.pool)
            .await?;
        Ok(row.count)
    }

    // ── package_versions ──

    async fn get_version(
        &self,
        package_id: i64,
        version: &str,
    ) -> Result<Option<PackageVersionRow>> {
        let row = sqlx::query_as!(
            PackageVersionRow,
            r#"SELECT id, package_id, version, tar_dist_id, readme_dist_id, tar_size,
                      tar_shasum as "tar_shasum: String", tar_integrity as "tar_integrity: String",
                      publish_time, is_pre_release as "is_pre_release: bool", padding_version
               FROM package_versions WHERE package_id = ? AND version = ?"#,
            package_id,
            version
        )
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    async fn list_versions(&self, package_id: i64) -> Result<Vec<PackageVersionRow>> {
        let rows = sqlx::query_as!(
            PackageVersionRow,
            r#"SELECT id, package_id, version, tar_dist_id, readme_dist_id, tar_size,
                      tar_shasum as "tar_shasum: String", tar_integrity as "tar_integrity: String",
                      publish_time, is_pre_release as "is_pre_release: bool", padding_version
               FROM package_versions WHERE package_id = ?
               ORDER BY padding_version ASC, is_pre_release DESC, prerelease_rank ASC, id ASC"#,
            package_id
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    async fn list_version_candidates(
        &self,
        package_id: i64,
        lower: &str,
        upper: &str,
    ) -> Result<Vec<PackageVersionRow>> {
        let rows = sqlx::query_as!(
            PackageVersionRow,
            r#"SELECT id, package_id, version, tar_dist_id, readme_dist_id, tar_size,
                      tar_shasum as "tar_shasum: String", tar_integrity as "tar_integrity: String",
                      publish_time, is_pre_release as "is_pre_release: bool", padding_version
               FROM package_versions
               WHERE package_id = ? AND padding_version >= ? AND padding_version <= ?
               ORDER BY padding_version ASC, is_pre_release DESC, prerelease_rank ASC, id ASC"#,
            package_id,
            lower,
            upper
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    async fn attach_tar_dist(
        &self,
        version_id: i64,
        dist: &PreparedDist,
        tar_size: i64,
        sha1_digest: &[u8],
        sha512_digest: &[u8],
    ) -> Result<AttachDistOutcome> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query!(
            r#"SELECT tar_dist_id, tar_shasum as "tar_shasum: String",
                      tar_integrity as "tar_integrity: String"
               FROM package_versions WHERE id = ? FOR UPDATE"#,
            version_id
        )
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            tx.rollback().await?;
            return Ok(AttachDistOutcome::VersionDeleted);
        };
        if let Some(current) = row.tar_dist_id {
            tx.rollback().await?;
            if current == dist.id() {
                return Ok(AttachDistOutcome::AlreadyAttached);
            }
            anyhow::bail!(
                "version {version_id} already references tar dist {current}, refusing replacement with {}",
                dist.id()
            );
        }
        validate_tarball_digests(
            sha1_digest,
            sha512_digest,
            row.tar_shasum.as_deref(),
            row.tar_integrity.as_deref(),
        )
        .with_context(|| format!("tarball checksum validation failed for version {version_id}"))?;
        sqlx::query!(
            r#"UPDATE package_versions SET tar_dist_id = ?, tar_size = ? WHERE id = ?"#,
            dist.id(),
            tar_size,
            version_id
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(AttachDistOutcome::Attached)
    }

    // ── package_tags ──

    async fn list_tags(&self, package_id: i64) -> Result<Vec<PackageTagRow>> {
        let rows = sqlx::query_as!(
            PackageTagRow,
            r#"SELECT id, package_id, tag, version FROM package_tags WHERE package_id = ?"#,
            package_id
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    // ── dists ──

    async fn get_dist(&self, id: i64) -> Result<Option<DistRow>> {
        let row = sqlx::query_as!(
            DistRow,
            r#"SELECT id, storage_sha256, path as "path: String", stored_size FROM dists WHERE id = ?"#,
            id
        )
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    async fn existing_dist_paths(&self, paths: &[String]) -> Result<HashSet<String>> {
        if paths.is_empty() {
            return Ok(HashSet::new());
        }
        let paths = serde_json::to_string(paths)?;
        let rows = sqlx::query!(
            r#"SELECT d.path AS `path!: String`
               FROM dists d
               JOIN JSON_TABLE(?, '$[*]' COLUMNS(path VARCHAR(1024) PATH '$')) requested
                 ON requested.path = d.path"#,
            paths
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|row| row.path).collect())
    }

    async fn list_orphan_dists(&self, min_age_secs: u64, limit: u32) -> Result<Vec<DistRow>> {
        let min_age_secs = min_age_secs as i64;
        let limit = limit as i64;
        let rows = sqlx::query_as!(
            DistRow,
            r#"SELECT d.id, d.storage_sha256, d.path as "path: String", d.stored_size
               FROM dists d
               WHERE d.created_at < DATE_SUB(NOW(), INTERVAL ? SECOND)
                 AND NOT EXISTS (SELECT 1 FROM packages p WHERE p.abbreviated_dist_id = d.id)
                 AND NOT EXISTS (SELECT 1 FROM packages p WHERE p.full_dist_id = d.id)
                 AND NOT EXISTS (SELECT 1 FROM package_versions pv WHERE pv.tar_dist_id = d.id)
                 AND NOT EXISTS (SELECT 1 FROM package_versions pv WHERE pv.readme_dist_id = d.id)
               ORDER BY d.created_at, d.id
               LIMIT ?"#,
            min_age_secs,
            limit
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    async fn delete_dists_by_ids(&self, ids: &[i64]) -> Result<u64> {
        if ids.is_empty() {
            return Ok(0);
        }
        let ids = serde_json::to_string(ids)?;
        let result = sqlx::query!(
            r#"DELETE d FROM dists d
               JOIN JSON_TABLE(?, '$[*]' COLUMNS(id BIGINT PATH '$')) selected
                 ON selected.id = d.id"#,
            ids
        )
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    // ── change_stream_cursors ──

    async fn enqueue_changes(
        &self,
        expected_since: Option<&str>,
        next_since: &str,
        changes: &[(String, bool)],
    ) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        self.lock_policy(&mut tx).await?;
        let current =
            sqlx::query!("SELECT since FROM change_stream_cursors WHERE id = 1 FOR UPDATE")
                .fetch_optional(&mut *tx)
                .await?;
        anyhow::ensure!(
            current.as_ref().map(|c| c.since.as_str()) == expected_since,
            "changes cursor moved concurrently"
        );
        for (name, deleted) in changes {
            if self.policy.classify(name)? != Origin::Upstream {
                continue;
            }
            let source = if *deleted { "poller-delete" } else { "poller" };
            sqlx::query!(
                "INSERT INTO sync_tasks (name, source) VALUES (?, ?)",
                name,
                source
            )
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query!("INSERT INTO change_stream_cursors (id, since) VALUES (1, ?) ON DUPLICATE KEY UPDATE since = VALUES(since)", next_since).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn commit_upstream_delete(
        &self,
        claim: &mut ClaimedSyncTask,
        source: &str,
        expected: Option<&PackageRow>,
    ) -> Result<()> {
        anyhow::ensure!(
            claim.task.source == "poller-delete",
            "upstream delete requires a trusted deletion event"
        );
        anyhow::ensure!(
            self.policy.classify(&claim.task.name)? == Origin::Upstream,
            "local package cannot be deleted by upstream"
        );
        let mut tx = claim.lock.connection().await?.begin().await?;
        self.lock_policy(&mut tx).await?;
        let current = sqlx::query!(
            "SELECT id, source, full_dist_id FROM packages WHERE name = ? FOR UPDATE",
            claim.task.name
        )
        .fetch_optional(&mut *tx)
        .await?;
        let newer = sqlx::query!(
            "SELECT id FROM sync_tasks WHERE name = ? AND id > ? LIMIT 1",
            claim.task.name,
            claim.task.id
        )
        .fetch_optional(&mut *tx)
        .await?;
        if let (Some(current), Some(expected)) = (current, expected) {
            anyhow::ensure!(
                current.source.as_deref() == Some(source),
                "upstream source conflict"
            );
            if newer.is_none()
                && current.id == expected.id
                && current.full_dist_id == expected.full_dist_id
            {
                sqlx::query!(
                    "DELETE FROM packages WHERE id = ? AND source = ?",
                    current.id,
                    source
                )
                .execute(&mut *tx)
                .await?;
                crate::search::store::enqueue(&mut tx, current.id).await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }

    async fn get_cursor(&self) -> Result<Option<ChangeStreamCursorRow>> {
        let row = sqlx::query_as!(
            ChangeStreamCursorRow,
            r#"SELECT id, since FROM change_stream_cursors WHERE id = 1"#
        )
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    async fn upsert_cursor(&self, since: &str) -> Result<()> {
        sqlx::query!(
            r#"INSERT INTO change_stream_cursors (id, since) VALUES (1, ?) ON DUPLICATE KEY UPDATE since = VALUES(since)"#,
            since
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    // ── sync ──

    async fn commit_publish(&self, params: PublishCommitParams) -> Result<(i64, String)> {
        let scope = params.scope.as_deref().ok_or_else(|| {
            crate::error::WebError::Forbidden("unscoped packages belong to upstream".into())
        })?;
        let ns = self.namespace(scope).await?.ok_or_else(|| {
            crate::error::WebError::Forbidden("scope has not been initialized".into())
        })?;
        let mut tx = self.pool.begin().await?;
        self.lock_policy(&mut tx).await?;
        let ns = self.lock_namespace(&mut tx, ns.id).await?;
        if self.policy.classify(&params.name)? != Origin::Local
            || crate::namespace::package_scope(&params.name)? != Some(scope)
        {
            return Err(crate::error::WebError::Forbidden(
                "package does not belong to this local namespace".into(),
            )
            .into());
        }
        let existing = sqlx::query_as!(PackageRow, "SELECT id, name, scope, description, source, access, namespace_id, revision, abbreviated_dist_id, full_dist_id FROM packages WHERE name = ? FOR UPDATE", params.name)
            .fetch_optional(&mut *tx).await?;
        let initial_access = params.access.as_deref().unwrap_or("restricted");
        let (package_id, access) = if let Some(package) = existing {
            self.check_package_write(&mut tx, &params.actor, &ns, &package, false)
                .await?;
            if Some(package.revision) != params.expected_revision
                || package.full_dist_id != params.expected_full_dist_id
            {
                return Err(crate::error::WebError::Conflict(
                    "package changed while publish was prepared".into(),
                )
                .into());
            }
            let access = params.access.clone().unwrap_or(package.access);
            sqlx::query!("UPDATE packages SET description = COALESCE(?, description), access = ?, revision = revision + 1 WHERE id = ?", params.description, access, package.id).execute(&mut *tx).await?;
            (package.id, access)
        } else {
            if params.expected_revision.is_some() {
                return Err(crate::error::WebError::Conflict(
                    "package was deleted while publish was prepared".into(),
                )
                .into());
            }
            self.check_create(&mut tx, &params.actor, &ns).await?;
            let id = sqlx::query!("INSERT INTO packages (name, scope, description, source, access, namespace_id) VALUES (?, ?, ?, NULL, ?, ?)", params.name, scope, params.description, initial_access, ns.id)
                .execute(&mut *tx).await?.last_insert_id() as i64;
            if let Some(org_id) = ns.org_id {
                let team_id = sqlx::query_scalar!(
                    "SELECT id FROM teams WHERE org_id = ? AND name = 'developers'",
                    org_id
                )
                .fetch_one(&mut *tx)
                .await?;
                sqlx::query!("INSERT INTO package_team_permissions (package_id, team_id, permission) VALUES (?, ?, 'write')", id, team_id).execute(&mut *tx).await?;
            } else {
                sqlx::query!("INSERT INTO package_user_permissions (package_id, user_id, permission) VALUES (?, ?, 'write')", id, params.actor.user_id).execute(&mut *tx).await?;
            }
            (id, initial_access.to_string())
        };
        sqlx::query!(
            r#"INSERT INTO package_versions
               (package_id, version, publish_time, is_pre_release, padding_version,
                tar_dist_id, readme_dist_id, tar_size, tar_shasum, tar_integrity)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
            package_id,
            params.version,
            params.publish_time,
            params.is_pre_release,
            params.padding_version,
            params.tar_dist.id(),
            params.readme_dist.id(),
            params.tar_size,
            params.tar_shasum,
            params.tar_integrity
        )
        .execute(&mut *tx)
        .await?;
        refresh_prerelease_ranks_tx(&mut tx, package_id).await?;
        sync_tags_tx(&mut tx, package_id, &params.tags).await?;
        sqlx::query!(
            r#"UPDATE packages SET abbreviated_dist_id = ?, full_dist_id = ? WHERE id = ?"#,
            params.abbrev_manifest.id(),
            params.full_manifest.id(),
            package_id
        )
        .execute(&mut *tx)
        .await?;
        permissions::audit(
            &mut tx,
            &Administrator::User(params.actor.clone()),
            "publish",
            &params.name,
            serde_json::json!({"version": params.version, "access": access}),
        )
        .await?;
        crate::search::store::enqueue(&mut tx, package_id).await?;
        tx.commit().await?;
        Ok((package_id, access))
    }

    async fn commit_local_manifest(&self, params: LocalManifestCommitParams) -> Result<()> {
        let (mut tx, ns, package) = self
            .begin_package_write(&params.actor, params.package_id, false)
            .await?;
        if package.full_dist_id != params.expected_full_dist_id
            || package.revision != params.expected_revision
        {
            return Err(crate::error::WebError::Conflict(
                "package changed while manifest mutation was prepared".into(),
            )
            .into());
        }
        if let Some(version_id) = params.delete_version_id {
            let result = sqlx::query!(
                r#"DELETE FROM package_versions WHERE id = ? AND package_id = ?"#,
                version_id,
                params.package_id
            )
            .execute(&mut *tx)
            .await?;
            if result.rows_affected() != 1 {
                anyhow::bail!("version {version_id} no longer exists");
            }
            refresh_prerelease_ranks_tx(&mut tx, params.package_id).await?;
        }
        if let Some(user_ids) = &params.maintainers {
            if ns.user_id.is_none() {
                return Err(crate::error::WebError::Forbidden(
                    "organization packages use npm team/npm access".into(),
                )
                .into());
            }
            sqlx::query!("DELETE FROM package_user_permissions WHERE package_id = ? AND permission = 'write'", params.package_id).execute(&mut *tx).await?;
            for user_id in user_ids {
                permissions::require_local_user(&mut tx, *user_id).await?;
                sqlx::query!("INSERT INTO package_user_permissions (package_id, user_id, permission) VALUES (?, ?, 'write') ON DUPLICATE KEY UPDATE permission = 'write'", params.package_id, user_id).execute(&mut *tx).await?;
            }
            permissions::ensure_personal_writer(&mut tx, params.package_id).await?;
        }
        sync_tags_tx(&mut tx, params.package_id, &params.tags).await?;
        sqlx::query!(
            r#"UPDATE packages SET abbreviated_dist_id = ?, full_dist_id = ? WHERE id = ?"#,
            params.abbrev_manifest.id(),
            params.full_manifest.id(),
            params.package_id
        )
        .execute(&mut *tx)
        .await?;
        permissions::bump_revision(&mut tx, params.package_id).await?;
        permissions::audit(&mut tx, &Administrator::User(params.actor.clone()), "mutate_package", &package.name, serde_json::json!({"delete_version_id": params.delete_version_id, "maintainers": params.maintainers})).await?;
        if params.maintainers.is_none() {
            crate::search::store::enqueue(&mut tx, params.package_id).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn commit_sync_package(
        &self,
        claim: &mut ClaimedSyncTask,
        params: SyncPackageCommitParams,
    ) -> Result<SyncPackageCommitResult> {
        anyhow::ensure!(params.name == claim.task.name, "sync task package mismatch");
        anyhow::ensure!(
            !params.source.trim().is_empty(),
            "upstream source must not be empty"
        );
        if self.policy.classify(&params.name)? != Origin::Upstream {
            return Err(crate::error::WebError::Forbidden(
                "local namespaces cannot be synchronized".into(),
            )
            .into());
        }
        let mut tx = claim.lock.connection().await?.begin().await?;
        self.lock_policy(&mut tx).await?;
        sqlx::query!(
            r#"INSERT INTO packages (name, scope, description, source)
               VALUES (?, ?, ?, ?)
               ON DUPLICATE KEY UPDATE id = LAST_INSERT_ID(id)"#,
            params.name,
            params.scope,
            params.description,
            params.source
        )
        .execute(&mut *tx)
        .await?;
        let package = sqlx::query!(
            r#"SELECT id, source FROM packages WHERE name = ? FOR UPDATE"#,
            params.name
        )
        .fetch_one(&mut *tx)
        .await?;
        if package.source.as_deref() != Some(params.source.as_str()) {
            anyhow::bail!("package {} is owned by a different source", params.name);
        }
        let package_id = package.id as i64;
        sqlx::query!(
            r#"UPDATE packages SET description = ? WHERE id = ?"#,
            params.description,
            package_id
        )
        .execute(&mut *tx)
        .await?;
        let existing = sqlx::query!(
            r#"SELECT pv.id, pv.version, pv.tar_dist_id,
                      pv.tar_shasum as "tar_shasum: String",
                      pv.tar_integrity as "tar_integrity: String",
                      d.path as "tar_path: String"
               FROM package_versions pv
               LEFT JOIN dists d ON d.id = pv.tar_dist_id
               WHERE pv.package_id = ? FOR UPDATE"#,
            package_id
        )
        .fetch_all(&mut *tx)
        .await?;
        let mut existing_by_version: HashMap<
            String,
            (
                i64,
                Option<i64>,
                Option<String>,
                Option<String>,
                Option<String>,
            ),
        > = existing
            .into_iter()
            .map(|row| {
                (
                    row.version,
                    (
                        row.id,
                        row.tar_dist_id,
                        row.tar_path,
                        row.tar_shasum,
                        row.tar_integrity,
                    ),
                )
            })
            .collect();
        for version in &params.versions {
            if let Some((id, tar_dist_id, tar_path, old_shasum, old_integrity)) =
                existing_by_version.remove(&version.version)
            {
                let shasum_transition =
                    checksum_transition(old_shasum.as_deref(), version.tar_shasum.as_deref());
                let integrity_transition =
                    checksum_transition(old_integrity.as_deref(), version.tar_integrity.as_deref());
                if shasum_transition == ChecksumTransition::Conflict
                    || integrity_transition == ChecksumTransition::Conflict
                {
                    anyhow::bail!(
                        "upstream checksum changed for {}@{}",
                        params.name,
                        version.version
                    );
                }
                if (shasum_transition == ChecksumTransition::Backfill
                    || integrity_transition == ChecksumTransition::Backfill)
                    && let Some(tar_dist_id) = tar_dist_id
                {
                    let tar_path = tar_path.ok_or_else(|| {
                        anyhow::anyhow!("tar dist {tar_dist_id} has no storage object")
                    })?;
                    self.validate_cached_tarball(
                        &tar_path,
                        version.tar_shasum.as_deref(),
                        version.tar_integrity.as_deref(),
                    )
                    .await
                    .with_context(|| {
                        format!(
                            "cached tarball validation failed for {}@{}",
                            params.name, version.version
                        )
                    })?;
                }
                sqlx::query!(
                    r#"UPDATE package_versions
                       SET publish_time = COALESCE(?, publish_time),
                           is_pre_release = ?, padding_version = ?,
                           tar_shasum = ?, tar_integrity = ?
                       WHERE id = ?"#,
                    version.publish_time,
                    version.is_pre_release,
                    version.padding_version,
                    version.tar_shasum,
                    version.tar_integrity,
                    id
                )
                .execute(&mut *tx)
                .await?;
            } else {
                let publish_time = version.publish_time.unwrap_or_else(|| {
                    log::warn!(
                        "upstream package {}@{} has no valid publish time; using current time",
                        params.name,
                        version.version
                    );
                    chrono::Utc::now().naive_utc()
                });
                sqlx::query!(
                    r#"INSERT INTO package_versions
                       (package_id, version, publish_time, is_pre_release, padding_version,
                        tar_shasum, tar_integrity)
                       VALUES (?, ?, ?, ?, ?, ?, ?)"#,
                    package_id,
                    version.version,
                    publish_time,
                    version.is_pre_release,
                    version.padding_version,
                    version.tar_shasum,
                    version.tar_integrity
                )
                .execute(&mut *tx)
                .await?;
            }
        }
        let deleted_version_ids: Vec<i64> = existing_by_version
            .into_values()
            .map(|(id, _, _, _, _)| id)
            .collect();
        for version_id in &deleted_version_ids {
            sqlx::query!(r#"DELETE FROM package_versions WHERE id = ?"#, version_id)
                .execute(&mut *tx)
                .await?;
        }
        refresh_prerelease_ranks_tx(&mut tx, package_id).await?;
        sync_maintainers_tx(
            &mut tx,
            package_id,
            &params.maintainer_user_ids,
            crate::repository::MAINTAINER_SOURCE_UPSTREAM,
        )
        .await?;
        sync_tags_tx(&mut tx, package_id, &params.tags).await?;
        sqlx::query!(
            r#"UPDATE packages SET abbreviated_dist_id = ?, full_dist_id = ? WHERE id = ?"#,
            params.abbrev_manifest.id(),
            params.full_manifest.id(),
            package_id
        )
        .execute(&mut *tx)
        .await?;
        crate::search::store::enqueue(&mut tx, package_id).await?;
        tx.commit().await?;
        Ok(SyncPackageCommitResult {
            package_id,
            deleted_version_ids,
        })
    }

    async fn delete_local_package(
        &self,
        actor: &Actor,
        expected_revision: i64,
        package_id: i64,
        expected_full_dist_id: Option<i64>,
    ) -> Result<()> {
        let (mut tx, _, package) = self.begin_package_write(actor, package_id, false).await?;
        if package.full_dist_id != expected_full_dist_id || package.revision != expected_revision {
            return Err(crate::error::WebError::Conflict(
                "package changed while delete was prepared".into(),
            )
            .into());
        }
        sqlx::query!("DELETE FROM packages WHERE id = ?", package_id)
            .execute(&mut *tx)
            .await?;
        permissions::audit(
            &mut tx,
            &Administrator::User(actor.clone()),
            "unpublish",
            &package.name,
            serde_json::json!({"package_id": package_id}),
        )
        .await?;
        crate::search::store::enqueue(&mut tx, package_id).await?;
        tx.commit().await?;
        Ok(())
    }

    // ── sync_tasks ──

    async fn enqueue_sync_task(&self, name: &str, source: &str) -> Result<Option<i64>> {
        if self.policy.classify(name)? == Origin::Local {
            return Ok(None);
        }
        self.verify_policy().await?;
        let result = sqlx::query!(
            r#"INSERT INTO sync_tasks (name, source, status)
               SELECT ?, ?, 'pending'
               FROM DUAL
               WHERE NOT EXISTS (
                   SELECT 1 FROM sync_tasks WHERE name = ? AND status = 'pending'
               )"#,
            name,
            source,
            name
        )
        .execute(&self.pool)
        .await?;

        if result.rows_affected() == 0 {
            return Ok(None);
        }

        Ok(Some(result.last_insert_id() as i64))
    }

    async fn bulk_enqueue_sync_tasks(&self, names: &[String], source: &str) -> Result<u64> {
        self.verify_policy().await?;
        let names = names
            .iter()
            .filter(|name| matches!(self.policy.classify(name), Ok(Origin::Upstream)))
            .cloned()
            .collect::<Vec<_>>();
        if names.is_empty() {
            return Ok(0);
        }

        let mut total = 0u64;
        const BATCH: usize = 500;

        for chunk in names.chunks(BATCH) {
            let names = serde_json::to_string(chunk)?;
            let result = sqlx::query!(
                r#"INSERT INTO sync_tasks (name, source, status)
                   SELECT incoming.name COLLATE utf8mb4_0900_ai_ci, ?, 'pending'
                   FROM JSON_TABLE(?, '$[*]' COLUMNS(name VARCHAR(512) PATH '$')) incoming
                   WHERE NOT EXISTS (
                       SELECT 1 FROM sync_tasks existing
                       WHERE existing.name = incoming.name COLLATE utf8mb4_0900_ai_ci
                         AND existing.status = 'pending'
                   )"#,
                source,
                names
            )
            .execute(&self.pool)
            .await?;
            total += result.rows_affected();
        }

        Ok(total)
    }

    async fn claim_sync_task(&self) -> Result<Option<ClaimedSyncTask>> {
        let mut tx = self.pool.begin().await?;

        let row = sqlx::query_as!(
            SyncTaskRow,
            r#"SELECT id, name, source, status, attempts, max_attempts, error,
                      created_at, started_at, finished_at
               FROM sync_tasks AS candidate
               WHERE status = 'pending'
                 AND NOT EXISTS (
                     SELECT 1 FROM sync_tasks AS active
                     WHERE active.name = candidate.name
                       AND (active.status = 'running'
                            OR (active.status = 'pending' AND active.id < candidate.id))
                 )
               ORDER BY created_at, id
               LIMIT 1
               FOR UPDATE SKIP LOCKED"#
        )
        .fetch_optional(&mut *tx)
        .await?;

        let Some(task) = row else {
            tx.rollback().await?;
            return Ok(None);
        };

        let Some(lock) = self
            .try_acquire_process_lock(&format!("sync-task:{}", task.id))
            .await?
        else {
            tx.rollback().await?;
            return Ok(None);
        };

        sqlx::query!(
            r#"UPDATE sync_tasks
               SET status = 'running', attempts = attempts + 1, started_at = NOW()
               WHERE id = ?"#,
            task.id
        )
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;

        Ok(Some(ClaimedSyncTask {
            task: SyncTaskRow {
                status: "running".to_string(),
                attempts: task.attempts + 1,
                started_at: Some(chrono::Utc::now().naive_utc()),
                ..task
            },
            lock,
        }))
    }

    async fn complete_sync_task(
        &self,
        claim: &mut ClaimedSyncTask,
        error: Option<&str>,
    ) -> Result<()> {
        let id = claim.task.id;
        let status = match error {
            None => "done",
            Some(_) if claim.task.attempts < claim.task.max_attempts => "pending",
            Some(_) => "failed",
        };
        sqlx::query!(
            r#"UPDATE sync_tasks
               SET status = ?, error = ?,
                   started_at = IF(? = 'pending', NULL, started_at),
                   finished_at = IF(? = 'pending', NULL, NOW())
               WHERE id = ?"#,
            status,
            error,
            status,
            status,
            id
        )
        .execute(claim.lock.connection().await?)
        .await?;
        Ok(())
    }

    async fn requeue_stale_tasks(&self, timeout_secs: u64) -> Result<u64> {
        let timeout_secs = timeout_secs as i64;
        let tasks = sqlx::query!(
            r#"SELECT id FROM sync_tasks
               WHERE status = 'running'
                 AND started_at < DATE_SUB(NOW(), INTERVAL ? SECOND)"#,
            timeout_secs
        )
        .fetch_all(&self.pool)
        .await?;
        let mut requeued = 0;
        for task in tasks {
            let Some(mut lock) = self
                .try_acquire_process_lock(&format!("sync-task:{}", task.id))
                .await?
            else {
                continue;
            };
            requeued += sqlx::query!(
                r#"UPDATE sync_tasks SET status = 'pending', started_at = NULL
                   WHERE id = ? AND status = 'running'
                     AND started_at < DATE_SUB(NOW(), INTERVAL ? SECOND)"#,
                task.id,
                timeout_secs
            )
            .execute(lock.connection().await?)
            .await?
            .rows_affected();
            lock.release().await?;
        }
        Ok(requeued)
    }

    async fn count_tasks_by_status(&self) -> Result<HashMap<String, i64>> {
        let rows =
            sqlx::query!(r#"SELECT status, COUNT(*) AS `count` FROM sync_tasks GROUP BY status"#)
                .fetch_all(&self.pool)
                .await?;

        let mut map = HashMap::new();
        for row in rows {
            map.insert(row.status, row.count);
        }
        Ok(map)
    }

    async fn cleanup_old_tasks(&self, retention_days: u32) -> Result<u64> {
        let retention_days = retention_days as i64;
        let result = sqlx::query!(
            r#"DELETE FROM sync_tasks
               WHERE status IN ('done', 'failed')
                 AND finished_at < DATE_SUB(NOW(), INTERVAL ? DAY)"#,
            retention_days
        )
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    // ── users ──

    async fn get_user_by_name(&self, name: &str) -> Result<Option<UserRow>> {
        let row = sqlx::query_as!(
            UserRow,
            r#"SELECT id, name, email, upstream_name, password_salt, password_integrity, created_at FROM users WHERE name = ? AND upstream_name = ''"#,
            name
        )
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    async fn get_user_by_id(&self, id: i64) -> Result<Option<UserRow>> {
        let row = sqlx::query_as!(
            UserRow,
            r#"SELECT id, name, email, upstream_name, password_salt, password_integrity, created_at FROM users WHERE id = ?"#,
            id
        )
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    async fn create_user(
        &self,
        name: &str,
        email: Option<&str>,
        password_salt: Option<&str>,
        password_integrity: Option<&str>,
    ) -> Result<i64> {
        let result = sqlx::query!(
            r#"INSERT INTO users (name, email, upstream_name, password_salt, password_integrity) VALUES (?, ?, '', ?, ?)"#,
            name,
            email,
            password_salt,
            password_integrity
        )
        .execute(&self.pool)
        .await?;
        Ok(result.last_insert_id() as i64)
    }

    async fn upsert_user(
        &self,
        name: &str,
        email: Option<&str>,
        upstream_name: &str,
    ) -> Result<i64> {
        sqlx::query!(
            r#"INSERT INTO users (name, email, upstream_name) VALUES (?, ?, ?) ON DUPLICATE KEY UPDATE email = COALESCE(VALUES(email), email)"#,
            name,
            email,
            upstream_name
        )
        .execute(&self.pool)
        .await?;
        let row = sqlx::query_as!(
            UserRow,
            r#"SELECT id, name, email, upstream_name, password_salt, password_integrity, created_at FROM users WHERE name = ? AND upstream_name = ?"#,
            name,
            upstream_name
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(row.id)
    }

    // ── tokens ──

    async fn find_token_by_key(&self, token_key: &str) -> Result<Option<TokenRow>> {
        let row = sqlx::query_as!(
            TokenRow,
            r#"SELECT id, token_key, name, user_id, is_readonly as "is_readonly: bool", allowed_scopes, cidr_whitelist, expired_at, created_at, updated_at, last_used_at FROM tokens WHERE token_key = ?"#,
            token_key
        )
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    async fn list_tokens_by_user(&self, user_id: i64) -> Result<Vec<TokenRow>> {
        let rows = sqlx::query_as!(
            TokenRow,
            r#"SELECT id, token_key, name, user_id, is_readonly as "is_readonly: bool", allowed_scopes, cidr_whitelist, expired_at, created_at, updated_at, last_used_at FROM tokens WHERE user_id = ? ORDER BY id DESC"#,
            user_id
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    async fn delete_token_by_id(&self, id: i64) -> Result<()> {
        sqlx::query!(r#"DELETE FROM tokens WHERE id = ?"#, id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn create_token(
        &self,
        token_key: &str,
        name: &str,
        user_id: i64,
        is_readonly: bool,
        allowed_scopes: Option<&str>,
        cidr_whitelist: Option<&str>,
        expired_at: Option<chrono::NaiveDateTime>,
    ) -> Result<i64> {
        if let Some(raw) = cidr_whitelist {
            let cidrs: Vec<String> = serde_json::from_str(raw)?;
            if !cidrs.is_empty() {
                return Err(crate::error::WebError::BadRequest(
                    "CIDR-restricted tokens are not supported".into(),
                )
                .into());
            }
        }
        if let Some(raw) = allowed_scopes {
            let scopes: Vec<String> = serde_json::from_str(raw)?;
            NamespacePolicy::new(&scopes)?;
        }
        let local_user = sqlx::query_scalar!(
            "SELECT id FROM users WHERE id = ? AND upstream_name = ''",
            user_id
        )
        .fetch_optional(&self.pool)
        .await?;
        if local_user.is_none() {
            return Err(
                crate::error::WebError::Forbidden("tokens require a local user".into()).into(),
            );
        }
        let result = sqlx::query!(
            r#"INSERT INTO tokens (token_key, name, user_id, is_readonly, allowed_scopes, cidr_whitelist, expired_at) VALUES (?, ?, ?, ?, ?, ?, ?)"#,
            token_key,
            name,
            user_id,
            is_readonly,
            allowed_scopes,
            cidr_whitelist,
            expired_at
        )
        .execute(&self.pool)
        .await?;
        Ok(result.last_insert_id() as i64)
    }

    async fn touch_token(&self, id: i64) -> Result<()> {
        sqlx::query!(r#"UPDATE tokens SET last_used_at = NOW() WHERE id = ?"#, id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // ── maintainers ──

    async fn list_maintainers(&self, package_id: i64) -> Result<Vec<Maintainer>> {
        let rows = sqlx::query!(
            "SELECT DISTINCT u.name, u.email FROM users u JOIN package_acl a ON a.user_id = u.id WHERE a.package_id = ? AND a.can_write = 1 UNION SELECT u.name, u.email FROM users u JOIN maintainers m ON m.user_id = u.id JOIN packages p ON p.id = m.package_id WHERE p.id = ? AND p.source IS NOT NULL", package_id, package_id
        ).fetch_all(&self.pool).await?;
        Ok(rows
            .into_iter()
            .map(|r| Maintainer {
                name: r.name,
                email: r.email,
            })
            .collect())
    }

    async fn list_packages_by_user_id(&self, user_id: i64) -> Result<Vec<PackageRow>> {
        Ok(sqlx::query_as!(PackageRow,
            "SELECT p.id, p.name, p.scope, p.description, p.source, p.access, p.namespace_id, p.revision, p.abbreviated_dist_id, p.full_dist_id FROM packages p JOIN package_acl a ON a.package_id = p.id WHERE a.user_id = ? ORDER BY p.id", user_id
        ).fetch_all(&self.pool).await?)
    }

    // ── organizations ──

    async fn create_org_with_owner(
        &self,
        name: &str,
        owner_user_id: i64,
        developers_team_name: &str,
    ) -> Result<i64> {
        self.policy.require_local_scope(name)?;
        let mut tx = self.pool.begin().await?;
        self.lock_policy(&mut tx).await?;
        permissions::require_local_user(&mut tx, owner_user_id).await?;
        let user = sqlx::query_scalar!(
            "SELECT id FROM users WHERE name = ? AND upstream_name = ''",
            name
        )
        .fetch_optional(&mut *tx)
        .await?;
        if user.is_some() {
            return Err(crate::error::WebError::Conflict(
                "scope is occupied by a local user".into(),
            )
            .into());
        }

        let org_result = sqlx::query!(
            r#"INSERT INTO organizations (name, description) VALUES (?, ?)"#,
            name,
            None::<&str>
        )
        .execute(&mut *tx)
        .await?;
        let org_id = org_result.last_insert_id() as i64;
        sqlx::query!(
            "INSERT INTO namespaces (name, org_id) VALUES (?, ?)",
            name,
            org_id
        )
        .execute(&mut *tx)
        .await?;

        let team_result = sqlx::query!(
            r#"INSERT INTO teams (org_id, name, description) VALUES (?, ?, ?)"#,
            org_id,
            developers_team_name,
            None::<&str>
        )
        .execute(&mut *tx)
        .await?;
        let dev_team_id = team_result.last_insert_id() as i64;

        sqlx::query!(
            r#"INSERT INTO org_members (org_id, user_id, role) VALUES (?, ?, ?)
               ON DUPLICATE KEY UPDATE role = VALUES(role)"#,
            org_id,
            owner_user_id,
            "owner"
        )
        .execute(&mut *tx)
        .await?;

        sqlx::query!(
            r#"INSERT IGNORE INTO team_members (team_id, user_id) VALUES (?, ?)"#,
            dev_team_id,
            owner_user_id
        )
        .execute(&mut *tx)
        .await?;

        permissions::audit(
            &mut tx,
            &Administrator::Operator,
            "create_org",
            name,
            serde_json::json!({"owner_user_id": owner_user_id}),
        )
        .await?;
        tx.commit().await?;
        Ok(org_id)
    }

    async fn get_org_by_name(&self, name: &str) -> Result<Option<OrganizationRow>> {
        let row = sqlx::query_as!(
            OrganizationRow,
            r#"SELECT id, name, description, created_at, updated_at FROM organizations WHERE name = ?"#,
            name
        )
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    async fn delete_org(&self, _id: i64) -> Result<()> {
        Err(
            crate::error::WebError::Forbidden("organization deletion is not supported".into())
                .into(),
        )
    }

    // ── org_members ──

    async fn list_org_members(&self, org_id: i64) -> Result<Vec<OrgMemberRow>> {
        let rows = sqlx::query_as!(
            OrgMemberRow,
            r#"SELECT id, org_id, user_id, role, created_at FROM org_members WHERE org_id = ? ORDER BY user_id"#,
            org_id
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    async fn list_org_member_roster(&self, org_id: i64) -> Result<Vec<(String, String)>> {
        let rows = sqlx::query!(
            r#"SELECT u.name, om.role FROM org_members om JOIN users u ON u.id = om.user_id WHERE om.org_id = ?"#,
            org_id
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|r| (r.name, r.role)).collect())
    }

    async fn get_org_member(&self, org_id: i64, user_id: i64) -> Result<Option<OrgMemberRow>> {
        let row = sqlx::query_as!(
            OrgMemberRow,
            r#"SELECT id, org_id, user_id, role, created_at FROM org_members WHERE org_id = ? AND user_id = ?"#,
            org_id,
            user_id
        )
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    async fn count_org_owners(&self, org_id: i64) -> Result<i64> {
        let row = sqlx::query!(
            r#"SELECT COUNT(*) AS `count` FROM org_members WHERE org_id = ? AND role = 'owner'"#,
            org_id
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(row.count)
    }

    async fn count_org_members(&self, org_id: i64) -> Result<i64> {
        let row = sqlx::query!(
            r#"SELECT COUNT(*) AS `count` FROM org_members WHERE org_id = ?"#,
            org_id
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(row.count)
    }

    // ── teams ──

    async fn get_team_by_org_name(&self, org_id: i64, team_name: &str) -> Result<Option<TeamRow>> {
        let row = sqlx::query_as!(
            TeamRow,
            r#"SELECT id, org_id, name, description, created_at FROM teams WHERE org_id = ? AND name = ?"#,
            org_id,
            team_name
        )
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    async fn list_teams_in_org(&self, org_id: i64) -> Result<Vec<TeamRow>> {
        let rows = sqlx::query_as!(
            TeamRow,
            r#"SELECT id, org_id, name, description, created_at FROM teams WHERE org_id = ? ORDER BY name"#,
            org_id
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    // ── team_members ──

    async fn list_team_members(&self, team_id: i64) -> Result<Vec<TeamMemberRow>> {
        let rows = sqlx::query_as!(
            TeamMemberRow,
            r#"SELECT id, team_id, user_id, created_at FROM team_members WHERE team_id = ? ORDER BY user_id"#,
            team_id
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    async fn list_team_member_names(&self, team_id: i64) -> Result<Vec<String>> {
        let rows = sqlx::query!(
            r#"SELECT u.name FROM team_members tm JOIN users u ON u.id = tm.user_id WHERE tm.team_id = ?"#,
            team_id
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|r| r.name).collect())
    }

    // ── package_team_permissions ──

    async fn list_packages_for_team(&self, team_id: i64) -> Result<Vec<(PackageRow, String)>> {
        let rows = sqlx::query!(
            r#"SELECT p.id, p.name, p.scope, p.description, p.source, p.access, p.namespace_id, p.revision,
                      p.abbreviated_dist_id, p.full_dist_id,
                      ptp.permission
               FROM package_team_permissions ptp
               JOIN packages p ON p.id = ptp.package_id
               WHERE ptp.team_id = ?
               ORDER BY p.id"#,
            team_id
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| {
                (
                    PackageRow {
                        id: r.id,
                        name: r.name,
                        scope: r.scope,
                        description: r.description,
                        source: r.source,
                        access: r.access,
                        namespace_id: r.namespace_id,
                        revision: r.revision,
                        abbreviated_dist_id: r.abbreviated_dist_id,
                        full_dist_id: r.full_dist_id,
                    },
                    r.permission,
                )
            })
            .collect())
    }

    // ── org/team auth helpers ──

    async fn list_all_packages_in_org(&self, org_id: i64) -> Result<Vec<PackageRow>> {
        let rows = sqlx::query_as!(
            PackageRow,
            r#"SELECT DISTINCT p.id, p.name, p.scope, p.description, p.source, p.access, p.namespace_id, p.revision,
                      p.abbreviated_dist_id, p.full_dist_id
               FROM packages p
               JOIN namespaces n ON n.id = p.namespace_id
               JOIN organizations o ON o.id = n.org_id
               WHERE o.id = ?
               ORDER BY p.id"#,
            org_id
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    // ── sync_tasks ──

    async fn fail_task_no_retry(&self, claim: &mut ClaimedSyncTask, error: &str) -> Result<()> {
        let id = claim.task.id;
        sqlx::query!(
            r#"UPDATE sync_tasks
               SET status = 'failed', attempts = max_attempts,
                   finished_at = NOW(), error = ?
               WHERE id = ?"#,
            error,
            id
        )
        .execute(claim.lock.connection().await?)
        .await?;
        Ok(())
    }

    // ── package_downloads ──

    async fn existing_version_ids(&self, version_ids: &[i64]) -> Result<Vec<i64>> {
        if version_ids.is_empty() {
            return Ok(Vec::new());
        }
        let version_ids = serde_json::to_string(version_ids)?;
        let rows = sqlx::query!(
            r#"SELECT pv.id
               FROM package_versions pv
               JOIN JSON_TABLE(?, '$[*]' COLUMNS(id BIGINT PATH '$')) selected
                 ON selected.id = pv.id"#,
            version_ids
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|row| row.id).collect())
    }

    async fn increment_package_download(
        &self,
        package_version_id: i64,
        year: u16,
        month: u8,
        day: u8,
        count: u64,
    ) -> Result<()> {
        match day {
            1 => sqlx::query!(
                r#"INSERT INTO package_downloads (package_version_id, year, month, d01) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d01 = d01 + ?"#,
                package_version_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            2 => sqlx::query!(
                r#"INSERT INTO package_downloads (package_version_id, year, month, d02) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d02 = d02 + ?"#,
                package_version_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            3 => sqlx::query!(
                r#"INSERT INTO package_downloads (package_version_id, year, month, d03) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d03 = d03 + ?"#,
                package_version_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            4 => sqlx::query!(
                r#"INSERT INTO package_downloads (package_version_id, year, month, d04) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d04 = d04 + ?"#,
                package_version_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            5 => sqlx::query!(
                r#"INSERT INTO package_downloads (package_version_id, year, month, d05) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d05 = d05 + ?"#,
                package_version_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            6 => sqlx::query!(
                r#"INSERT INTO package_downloads (package_version_id, year, month, d06) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d06 = d06 + ?"#,
                package_version_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            7 => sqlx::query!(
                r#"INSERT INTO package_downloads (package_version_id, year, month, d07) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d07 = d07 + ?"#,
                package_version_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            8 => sqlx::query!(
                r#"INSERT INTO package_downloads (package_version_id, year, month, d08) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d08 = d08 + ?"#,
                package_version_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            9 => sqlx::query!(
                r#"INSERT INTO package_downloads (package_version_id, year, month, d09) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d09 = d09 + ?"#,
                package_version_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            10 => sqlx::query!(
                r#"INSERT INTO package_downloads (package_version_id, year, month, d10) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d10 = d10 + ?"#,
                package_version_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            11 => sqlx::query!(
                r#"INSERT INTO package_downloads (package_version_id, year, month, d11) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d11 = d11 + ?"#,
                package_version_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            12 => sqlx::query!(
                r#"INSERT INTO package_downloads (package_version_id, year, month, d12) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d12 = d12 + ?"#,
                package_version_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            13 => sqlx::query!(
                r#"INSERT INTO package_downloads (package_version_id, year, month, d13) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d13 = d13 + ?"#,
                package_version_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            14 => sqlx::query!(
                r#"INSERT INTO package_downloads (package_version_id, year, month, d14) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d14 = d14 + ?"#,
                package_version_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            15 => sqlx::query!(
                r#"INSERT INTO package_downloads (package_version_id, year, month, d15) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d15 = d15 + ?"#,
                package_version_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            16 => sqlx::query!(
                r#"INSERT INTO package_downloads (package_version_id, year, month, d16) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d16 = d16 + ?"#,
                package_version_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            17 => sqlx::query!(
                r#"INSERT INTO package_downloads (package_version_id, year, month, d17) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d17 = d17 + ?"#,
                package_version_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            18 => sqlx::query!(
                r#"INSERT INTO package_downloads (package_version_id, year, month, d18) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d18 = d18 + ?"#,
                package_version_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            19 => sqlx::query!(
                r#"INSERT INTO package_downloads (package_version_id, year, month, d19) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d19 = d19 + ?"#,
                package_version_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            20 => sqlx::query!(
                r#"INSERT INTO package_downloads (package_version_id, year, month, d20) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d20 = d20 + ?"#,
                package_version_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            21 => sqlx::query!(
                r#"INSERT INTO package_downloads (package_version_id, year, month, d21) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d21 = d21 + ?"#,
                package_version_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            22 => sqlx::query!(
                r#"INSERT INTO package_downloads (package_version_id, year, month, d22) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d22 = d22 + ?"#,
                package_version_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            23 => sqlx::query!(
                r#"INSERT INTO package_downloads (package_version_id, year, month, d23) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d23 = d23 + ?"#,
                package_version_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            24 => sqlx::query!(
                r#"INSERT INTO package_downloads (package_version_id, year, month, d24) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d24 = d24 + ?"#,
                package_version_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            25 => sqlx::query!(
                r#"INSERT INTO package_downloads (package_version_id, year, month, d25) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d25 = d25 + ?"#,
                package_version_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            26 => sqlx::query!(
                r#"INSERT INTO package_downloads (package_version_id, year, month, d26) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d26 = d26 + ?"#,
                package_version_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            27 => sqlx::query!(
                r#"INSERT INTO package_downloads (package_version_id, year, month, d27) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d27 = d27 + ?"#,
                package_version_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            28 => sqlx::query!(
                r#"INSERT INTO package_downloads (package_version_id, year, month, d28) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d28 = d28 + ?"#,
                package_version_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            29 => sqlx::query!(
                r#"INSERT INTO package_downloads (package_version_id, year, month, d29) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d29 = d29 + ?"#,
                package_version_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            30 => sqlx::query!(
                r#"INSERT INTO package_downloads (package_version_id, year, month, d30) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d30 = d30 + ?"#,
                package_version_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            31 => sqlx::query!(
                r#"INSERT INTO package_downloads (package_version_id, year, month, d31) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d31 = d31 + ?"#,
                package_version_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            _ => anyhow::bail!("invalid day: {day}"),
        };
        Ok(())
    }

    async fn query_package_downloads_by_version(
        &self,
        package_version_id: i64,
        year: u16,
    ) -> Result<Vec<PackageDownloadRow>> {
        let rows = sqlx::query_as!(
            PackageDownloadRow,
            r#"SELECT id, package_version_id, year, month,
            d01, d02, d03, d04, d05, d06, d07, d08, d09, d10,
            d11, d12, d13, d14, d15, d16, d17, d18, d19, d20,
            d21, d22, d23, d24, d25, d26, d27, d28, d29, d30, d31
            FROM package_downloads
            WHERE package_version_id = ? AND year = ?"#,
            package_version_id,
            year
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    async fn query_package_downloads_by_package(
        &self,
        package_id: i64,
        start_year: u16,
        start_month: u8,
        end_year: u16,
        end_month: u8,
    ) -> Result<Vec<(i64, String, PackageDownloadRow)>> {
        let rows = sqlx::query!(
            r#"SELECT pd.id, pd.package_version_id, pv.version, pd.year, pd.month,
            pd.d01, pd.d02, pd.d03, pd.d04, pd.d05, pd.d06, pd.d07, pd.d08, pd.d09, pd.d10,
            pd.d11, pd.d12, pd.d13, pd.d14, pd.d15, pd.d16, pd.d17, pd.d18, pd.d19, pd.d20,
            pd.d21, pd.d22, pd.d23, pd.d24, pd.d25, pd.d26, pd.d27, pd.d28, pd.d29, pd.d30, pd.d31
            FROM package_downloads pd
            JOIN package_versions pv ON pv.id = pd.package_version_id
            WHERE pv.package_id = ?
            AND (pd.year > ? OR (pd.year = ? AND pd.month >= ?))
            AND (pd.year < ? OR (pd.year = ? AND pd.month <= ?))"#,
            package_id,
            start_year,
            start_year,
            start_month,
            end_year,
            end_year,
            end_month
        )
        .fetch_all(&self.pool)
        .await?;

        let mut result = Vec::new();
        for row in rows {
            let dl_row = PackageDownloadRow {
                id: row.id,
                package_version_id: row.package_version_id,
                year: row.year,
                month: row.month,
                d01: row.d01,
                d02: row.d02,
                d03: row.d03,
                d04: row.d04,
                d05: row.d05,
                d06: row.d06,
                d07: row.d07,
                d08: row.d08,
                d09: row.d09,
                d10: row.d10,
                d11: row.d11,
                d12: row.d12,
                d13: row.d13,
                d14: row.d14,
                d15: row.d15,
                d16: row.d16,
                d17: row.d17,
                d18: row.d18,
                d19: row.d19,
                d20: row.d20,
                d21: row.d21,
                d22: row.d22,
                d23: row.d23,
                d24: row.d24,
                d25: row.d25,
                d26: row.d26,
                d27: row.d27,
                d28: row.d28,
                d29: row.d29,
                d30: row.d30,
                d31: row.d31,
            };
            result.push((dl_row.package_version_id, row.version, dl_row));
        }
        Ok(result)
    }

    // ── upstream_package_downloads ──

    async fn upsert_upstream_download(
        &self,
        package_id: i64,
        year: u16,
        month: u8,
        day: u8,
        count: u64,
    ) -> Result<()> {
        match day {
            1 => sqlx::query!(
                r#"INSERT INTO upstream_package_downloads (package_id, year, month, d01) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d01 = ?"#,
                package_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            2 => sqlx::query!(
                r#"INSERT INTO upstream_package_downloads (package_id, year, month, d02) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d02 = ?"#,
                package_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            3 => sqlx::query!(
                r#"INSERT INTO upstream_package_downloads (package_id, year, month, d03) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d03 = ?"#,
                package_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            4 => sqlx::query!(
                r#"INSERT INTO upstream_package_downloads (package_id, year, month, d04) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d04 = ?"#,
                package_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            5 => sqlx::query!(
                r#"INSERT INTO upstream_package_downloads (package_id, year, month, d05) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d05 = ?"#,
                package_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            6 => sqlx::query!(
                r#"INSERT INTO upstream_package_downloads (package_id, year, month, d06) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d06 = ?"#,
                package_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            7 => sqlx::query!(
                r#"INSERT INTO upstream_package_downloads (package_id, year, month, d07) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d07 = ?"#,
                package_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            8 => sqlx::query!(
                r#"INSERT INTO upstream_package_downloads (package_id, year, month, d08) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d08 = ?"#,
                package_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            9 => sqlx::query!(
                r#"INSERT INTO upstream_package_downloads (package_id, year, month, d09) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d09 = ?"#,
                package_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            10 => sqlx::query!(
                r#"INSERT INTO upstream_package_downloads (package_id, year, month, d10) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d10 = ?"#,
                package_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            11 => sqlx::query!(
                r#"INSERT INTO upstream_package_downloads (package_id, year, month, d11) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d11 = ?"#,
                package_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            12 => sqlx::query!(
                r#"INSERT INTO upstream_package_downloads (package_id, year, month, d12) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d12 = ?"#,
                package_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            13 => sqlx::query!(
                r#"INSERT INTO upstream_package_downloads (package_id, year, month, d13) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d13 = ?"#,
                package_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            14 => sqlx::query!(
                r#"INSERT INTO upstream_package_downloads (package_id, year, month, d14) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d14 = ?"#,
                package_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            15 => sqlx::query!(
                r#"INSERT INTO upstream_package_downloads (package_id, year, month, d15) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d15 = ?"#,
                package_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            16 => sqlx::query!(
                r#"INSERT INTO upstream_package_downloads (package_id, year, month, d16) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d16 = ?"#,
                package_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            17 => sqlx::query!(
                r#"INSERT INTO upstream_package_downloads (package_id, year, month, d17) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d17 = ?"#,
                package_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            18 => sqlx::query!(
                r#"INSERT INTO upstream_package_downloads (package_id, year, month, d18) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d18 = ?"#,
                package_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            19 => sqlx::query!(
                r#"INSERT INTO upstream_package_downloads (package_id, year, month, d19) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d19 = ?"#,
                package_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            20 => sqlx::query!(
                r#"INSERT INTO upstream_package_downloads (package_id, year, month, d20) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d20 = ?"#,
                package_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            21 => sqlx::query!(
                r#"INSERT INTO upstream_package_downloads (package_id, year, month, d21) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d21 = ?"#,
                package_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            22 => sqlx::query!(
                r#"INSERT INTO upstream_package_downloads (package_id, year, month, d22) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d22 = ?"#,
                package_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            23 => sqlx::query!(
                r#"INSERT INTO upstream_package_downloads (package_id, year, month, d23) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d23 = ?"#,
                package_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            24 => sqlx::query!(
                r#"INSERT INTO upstream_package_downloads (package_id, year, month, d24) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d24 = ?"#,
                package_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            25 => sqlx::query!(
                r#"INSERT INTO upstream_package_downloads (package_id, year, month, d25) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d25 = ?"#,
                package_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            26 => sqlx::query!(
                r#"INSERT INTO upstream_package_downloads (package_id, year, month, d26) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d26 = ?"#,
                package_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            27 => sqlx::query!(
                r#"INSERT INTO upstream_package_downloads (package_id, year, month, d27) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d27 = ?"#,
                package_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            28 => sqlx::query!(
                r#"INSERT INTO upstream_package_downloads (package_id, year, month, d28) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d28 = ?"#,
                package_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            29 => sqlx::query!(
                r#"INSERT INTO upstream_package_downloads (package_id, year, month, d29) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d29 = ?"#,
                package_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            30 => sqlx::query!(
                r#"INSERT INTO upstream_package_downloads (package_id, year, month, d30) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d30 = ?"#,
                package_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            31 => sqlx::query!(
                r#"INSERT INTO upstream_package_downloads (package_id, year, month, d31) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE d31 = ?"#,
                package_id,
                year,
                month,
                count,
                count
            )
            .execute(&self.pool)
            .await?,
            _ => anyhow::bail!("invalid day: {day}"),
        };
        Ok(())
    }

    async fn query_upstream_downloads(
        &self,
        package_id: i64,
        start_year: u16,
        start_month: u8,
        end_year: u16,
        end_month: u8,
    ) -> Result<Vec<UpstreamPackageDownloadRow>> {
        let rows = sqlx::query_as!(
            UpstreamPackageDownloadRow,
            r#"SELECT id, package_id, year, month,
            d01, d02, d03, d04, d05, d06, d07, d08, d09, d10,
            d11, d12, d13, d14, d15, d16, d17, d18, d19, d20,
            d21, d22, d23, d24, d25, d26, d27, d28, d29, d30, d31
            FROM upstream_package_downloads
            WHERE package_id = ?
            AND (year > ? OR (year = ? AND month >= ?))
            AND (year < ? OR (year = ? AND month <= ?))"#,
            package_id,
            start_year,
            start_year,
            start_month,
            end_year,
            end_year,
            end_month
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }
}

async fn refresh_prerelease_ranks_tx(conn: &mut MySqlConnection, package_id: i64) -> Result<()> {
    let versions = sqlx::query!(
        r#"SELECT id, version, prerelease_rank
           FROM package_versions WHERE package_id = ? FOR UPDATE"#,
        package_id
    )
    .fetch_all(&mut *conn)
    .await?;
    let names: Vec<_> = versions.iter().map(|row| row.version.as_str()).collect();
    let ranks = crate::npm::version::prerelease_ranks(&names);
    let changes: Vec<_> = versions
        .iter()
        .zip(ranks)
        .filter(|(row, rank)| row.prerelease_rank != *rank)
        .map(|(row, rank)| (row.id, rank))
        .collect();
    if changes.is_empty() {
        return Ok(());
    }
    let changes = serde_json::to_string(&changes)?;
    sqlx::query!(
        r#"UPDATE package_versions AS pv
           JOIN JSON_TABLE(?, '$[*]' COLUMNS (
               id BIGINT PATH '$[0]',
               prerelease_rank BIGINT UNSIGNED PATH '$[1]'
           )) AS ranks ON ranks.id = pv.id
           SET pv.prerelease_rank = ranks.prerelease_rank
           WHERE pv.package_id = ?"#,
        changes,
        package_id
    )
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn sync_maintainers_tx(
    tx: &mut sqlx::Transaction<'_, MySql>,
    package_id: i64,
    user_ids: &[i64],
    source: &str,
) -> Result<()> {
    sqlx::query!(
        r#"DELETE FROM maintainers WHERE package_id = ? AND source = ?"#,
        package_id,
        source
    )
    .execute(&mut **tx)
    .await?;
    for &user_id in user_ids {
        sqlx::query!(
            r#"INSERT IGNORE INTO maintainers (package_id, user_id, source) VALUES (?, ?, ?)"#,
            package_id,
            user_id,
            source
        )
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

async fn sync_tags_tx(
    tx: &mut sqlx::Transaction<'_, MySql>,
    package_id: i64,
    tags: &HashMap<String, String>,
) -> Result<()> {
    let existing = sqlx::query_as!(
        PackageTagRow,
        r#"SELECT id, package_id, tag, version FROM package_tags WHERE package_id = ?"#,
        package_id
    )
    .fetch_all(&mut **tx)
    .await?;

    let existing_map: HashMap<String, String> =
        existing.into_iter().map(|t| (t.tag, t.version)).collect();

    for (tag, version) in tags {
        if let Some(existing_ver) = existing_map.get(tag) {
            if existing_ver != version {
                sqlx::query!(
                    r#"UPDATE package_tags SET version = ? WHERE package_id = ? AND tag = ?"#,
                    version,
                    package_id,
                    tag
                )
                .execute(&mut **tx)
                .await?;
            }
        } else {
            sqlx::query!(
                r#"INSERT INTO package_tags (package_id, tag, version) VALUES (?, ?, ?)"#,
                package_id,
                tag,
                version
            )
            .execute(&mut **tx)
            .await?;
        }
    }

    for existing_tag in existing_map.keys() {
        if !tags.contains_key(existing_tag) {
            sqlx::query!(
                r#"DELETE FROM package_tags WHERE package_id = ? AND tag = ?"#,
                package_id,
                existing_tag
            )
            .execute(&mut **tx)
            .await?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod sync_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    #[test]
    fn checksum_transition_allows_only_backfills_and_unchanged_values() {
        assert_eq!(
            checksum_transition(None, Some("new")),
            ChecksumTransition::Backfill
        );
        assert_eq!(
            checksum_transition(Some("same"), Some("same")),
            ChecksumTransition::Unchanged
        );
        assert_eq!(
            checksum_transition(None, None),
            ChecksumTransition::Unchanged
        );
        assert_eq!(
            checksum_transition(Some("old"), Some("new")),
            ChecksumTransition::Conflict
        );
        assert_eq!(
            checksum_transition(Some("old"), None),
            ChecksumTransition::Conflict
        );
    }

    #[test]
    fn validate_tarball_digests_checks_backfilled_metadata() {
        let data = b"proxide";
        let sha1_digest = Sha1::digest(data);
        let sha512_digest = Sha512::digest(data);
        let shasum = hex::encode(sha1_digest);
        let integrity = format!(
            "sha512-{}",
            base64::engine::general_purpose::STANDARD.encode(sha512_digest)
        );

        assert!(
            validate_tarball_digests(
                &Sha1::digest(data),
                &Sha512::digest(data),
                Some(&shasum),
                Some(&integrity),
            )
            .is_ok()
        );
        assert!(
            validate_tarball_digests(
                &Sha1::digest(b"different"),
                &Sha512::digest(b"different"),
                Some(&shasum),
                Some(&integrity),
            )
            .is_err()
        );
    }
}
