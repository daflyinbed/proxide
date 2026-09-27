use super::document::SearchMaintainer;
use crate::namespace::{NamespacePolicy, Origin, package_scope};
use anyhow::{Result, ensure};
use sqlx::{MySql, MySqlPool, Transaction};
use std::collections::HashMap;

#[derive(Clone)]
pub struct SearchStore {
    pub(crate) pool: MySqlPool,
    pub policy: NamespacePolicy,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct PublicPackage {
    pub id: i64,
    pub name: String,
    pub scope: Option<String>,
    pub source: Option<String>,
    pub access: String,
    pub namespace_id: Option<i64>,
    pub namespace_name: Option<String>,
    pub disabled: Option<i8>,
    pub full_dist_id: Option<i64>,
}

impl PublicPackage {
    pub fn eligible(&self, policy: &NamespacePolicy) -> Result<bool> {
        ensure!(self.id > 0, "invalid package ID");
        ensure!(
            package_scope(&self.name)? == self.scope.as_deref(),
            "scope mismatch"
        );
        let local = policy.classify(&self.name)? == Origin::Local;
        ensure!(
            local == self.source.is_none(),
            "namespace source conflict: {}",
            self.name
        );
        ensure!(
            matches!(self.access.as_str(), "public" | "restricted"),
            "unknown access"
        );
        if local {
            ensure!(
                self.namespace_id.is_some()
                    && self.namespace_name == self.scope
                    && self.disabled.is_some(),
                "invalid namespace binding"
            );
            Ok(self.access == "public" && self.disabled == Some(0))
        } else {
            ensure!(
                self.namespace_id.is_none()
                    && self.source.as_ref().is_some_and(|s| !s.trim().is_empty())
                    && self.access == "public",
                "invalid upstream package"
            );
            Ok(true)
        }
    }
}

pub struct DisplayPackage {
    pub current: PublicPackage,
    pub version: String,
    pub date: String,
    pub maintainers: Vec<SearchMaintainer>,
}

#[derive(Debug, sqlx::FromRow)]
pub struct SearchState {
    pub ready: i8,
    pub paused: i8,
    pub rebuilding: i8,
    pub rebuild_bound: i64,
    pub rebuild_error: Option<String>,
}

#[derive(Debug, sqlx::FromRow)]
pub struct Batch {
    pub id: i64,
    pub package_id: i64,
    pub task_uid: Option<u64>,
}

pub async fn enqueue(tx: &mut Transaction<'_, MySql>, package_id: i64) -> Result<()> {
    sqlx::query!(
        "INSERT INTO search_jobs (package_id) VALUES (?)",
        package_id
    )
    .execute(&mut **tx)
    .await?;
    Ok(())
}

impl SearchStore {
    pub fn new(pool: MySqlPool, policy: NamespacePolicy) -> Self {
        Self { pool, policy }
    }

    pub async fn state(&self) -> Result<SearchState> {
        Ok(sqlx::query_as!(SearchState, "SELECT ready, paused, rebuilding, rebuild_bound, rebuild_error FROM search_state WHERE id = 1").fetch_one(&self.pool).await?)
    }

    pub(crate) async fn snapshot(&self) -> Result<Transaction<'static, MySql>> {
        let mut conn = self.pool.acquire().await?;
        sqlx::query!("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
            .execute(&mut *conn)
            .await?;
        let mut tx = Transaction::begin(conn, None).await?;
        let digest = sqlx::query!("SELECT CONVERT(digest USING utf8mb4) AS `digest!: String` FROM namespace_policy WHERE id = 1").fetch_one(&mut *tx).await?;
        ensure!(
            digest.digest == self.policy.digest(),
            "namespace policy mismatch"
        );
        Ok(tx)
    }

    pub(crate) async fn packages(
        tx: &mut Transaction<'_, MySql>,
        ids: &[i64],
    ) -> Result<Vec<PublicPackage>> {
        let ids = serde_json::to_string(ids)?;
        Ok(sqlx::query_as!(PublicPackage, r#"SELECT p.id, p.name, p.scope, p.source, p.access, p.namespace_id, p.full_dist_id,
            CONVERT(n.name USING utf8mb4) AS `namespace_name: String`, n.disabled
            FROM packages p JOIN JSON_TABLE(?, '$[*]' COLUMNS(id BIGINT PATH '$')) ids ON ids.id = p.id
            LEFT JOIN namespaces n ON n.id = p.namespace_id ORDER BY p.id"#, ids).fetch_all(&mut **tx).await?)
    }

    pub async fn verify_policy(&self) -> Result<()> {
        self.snapshot().await?.commit().await?;
        Ok(())
    }

    pub async fn current(&self, id: i64) -> Result<Option<PublicPackage>> {
        let mut tx = self.snapshot().await?;
        let row = Self::packages(&mut tx, &[id]).await?.pop();
        tx.commit().await?;
        Ok(row)
    }

    pub async fn display(&self, ids: &[i64]) -> Result<HashMap<i64, DisplayPackage>> {
        ensure!(ids.len() <= 250, "search page too large");
        self.display_snapshot(ids, self.snapshot().await?).await
    }

    async fn display_snapshot(
        &self,
        ids: &[i64],
        mut tx: Transaction<'_, MySql>,
    ) -> Result<HashMap<i64, DisplayPackage>> {
        let mut packages = HashMap::new();
        for row in Self::packages(&mut tx, ids).await? {
            match row.eligible(&self.policy) {
                Ok(true) => {
                    packages.insert(row.id, row);
                }
                Ok(false) => {
                    log::info!(action = "search_hit_dropped"; "package_id={} no longer public", row.id)
                }
                Err(e) => log::warn!(action = "search_hit_dropped"; "package_id={} {e:#}", row.id),
            }
        }
        let ids = serde_json::to_string(&packages.keys().copied().collect::<Vec<_>>())?;
        let versions = sqlx::query!(r#"SELECT p.id, v.version AS `version: String`, DATE_FORMAT(v.publish_time, '%Y-%m-%dT%H:%i:%s.%fZ') AS `publish_time: String`
            FROM packages p JOIN JSON_TABLE(?, '$[*]' COLUMNS(id BIGINT PATH '$')) ids ON ids.id = p.id
            LEFT JOIN package_tags t ON t.package_id = p.id AND t.tag = 'latest'
            LEFT JOIN package_versions v ON v.id = IF(t.id IS NOT NULL,
                (SELECT lv.id FROM package_versions lv WHERE lv.package_id = p.id AND BINARY lv.version = BINARY t.version LIMIT 1),
                (SELECT fv.id FROM package_versions fv WHERE fv.package_id = p.id AND fv.padding_version IS NOT NULL
                 ORDER BY fv.padding_version DESC, fv.is_pre_release ASC, fv.prerelease_rank DESC, BINARY fv.version DESC LIMIT 1))"#, ids)
            .fetch_all(&mut *tx).await?;
        let maintainers = sqlx::query!(r#"SELECT DISTINCT p.id, u.name FROM packages p
            JOIN JSON_TABLE(?, '$[*]' COLUMNS(id BIGINT PATH '$')) ids ON ids.id = p.id
            JOIN maintainers m ON m.package_id = p.id JOIN users u ON u.id = m.user_id WHERE p.source IS NOT NULL
            UNION
            SELECT DISTINCT p.id, u.name FROM packages p
            JOIN JSON_TABLE(?, '$[*]' COLUMNS(id BIGINT PATH '$')) ids ON ids.id = p.id
            JOIN package_acl a ON a.package_id = p.id AND a.can_write = 1 JOIN users u ON u.id = a.user_id WHERE p.source IS NULL
            ORDER BY id, name"#, ids, ids).fetch_all(&mut *tx).await?;
        tx.commit().await?;
        let mut result = HashMap::new();
        for row in versions {
            let Some(current) = packages.remove(&row.id) else {
                continue;
            };
            let (Some(version), Some(raw_date)) = (row.version, row.publish_time) else {
                log::warn!(action = "search_hit_dropped"; "package_id={} missing version or date", row.id);
                continue;
            };
            let date = chrono::DateTime::parse_from_rfc3339(&raw_date);
            if crate::npm::version::parse_version(&version).is_none()
                || !date
                    .as_ref()
                    .is_ok_and(|d| (1..=9999).contains(&chrono::Datelike::year(d)))
            {
                log::warn!(action = "search_hit_dropped"; "package_id={} invalid version or date", row.id);
                continue;
            }
            result.insert(
                row.id,
                DisplayPackage {
                    current,
                    version,
                    date: date
                        .unwrap()
                        .to_utc()
                        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                    maintainers: vec![],
                },
            );
        }
        for row in maintainers {
            if let Some(pkg) = result.get_mut(&row.id) {
                pkg.maintainers
                    .push(SearchMaintainer { username: row.name });
            }
        }
        Ok(result)
    }

    pub async fn claim(&self, max_inflight: u32) -> Result<Option<Batch>> {
        let mut tx = self.pool.begin().await?;
        let state = sqlx::query!("SELECT paused FROM search_state WHERE id = 1 FOR UPDATE")
            .fetch_one(&mut *tx)
            .await?;
        if state.paused != 0 {
            return Ok(None);
        }
        let count = sqlx::query!("SELECT COUNT(*) AS count FROM search_batches")
            .fetch_one(&mut *tx)
            .await?
            .count;
        if count >= i64::from(max_inflight) {
            return Ok(None);
        }
        let job = sqlx::query!(r#"SELECT j.id, j.package_id FROM search_jobs j WHERE j.batch_id IS NULL AND j.available_at <= NOW(6)
            AND NOT EXISTS (SELECT 1 FROM search_batches b WHERE b.package_id = j.package_id)
            AND NOT EXISTS (SELECT 1 FROM search_jobs deferred WHERE deferred.package_id = j.package_id AND deferred.available_at > NOW(6))
            ORDER BY j.id LIMIT 1 FOR UPDATE"#).fetch_optional(&mut *tx).await?;
        let Some(job) = job else { return Ok(None) };
        let id = sqlx::query!(
            "INSERT INTO search_batches (package_id) VALUES (?)",
            job.package_id
        )
        .execute(&mut *tx)
        .await?
        .last_insert_id() as i64;
        sqlx::query!("UPDATE search_jobs SET batch_id = ? WHERE package_id = ? AND batch_id IS NULL AND available_at <= NOW(6)", id, job.package_id).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(Some(Batch {
            id,
            package_id: job.package_id,
            task_uid: None,
        }))
    }

    pub async fn submitted(&self, batch: i64, uid: u64) -> Result<()> {
        ensure!(
            sqlx::query!(
                "UPDATE search_batches SET task_uid = ? WHERE id = ? AND task_uid IS NULL",
                uid,
                batch
            )
            .execute(&self.pool)
            .await?
            .rows_affected()
                == 1,
            "claim lost"
        );
        Ok(())
    }

    pub async fn batches(&self, after: i64) -> Result<Vec<Batch>> {
        Ok(sqlx::query_as!(Batch, "SELECT id, package_id, task_uid FROM search_batches WHERE id > ? ORDER BY id LIMIT 100", after).fetch_all(&self.pool).await?)
    }

    pub async fn finish(&self, batch: i64) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query!("DELETE FROM search_jobs WHERE batch_id = ?", batch)
            .execute(&mut *tx)
            .await?;
        sqlx::query!("DELETE FROM search_batches WHERE id = ?", batch)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn confirmation_age(&self, batch: i64) -> Result<i64> {
        Ok(sqlx::query!("SELECT COALESCE(TIMESTAMPDIFF(MICROSECOND, MIN(created_at), NOW(6)), 0) AS `age!: i64` FROM search_jobs WHERE batch_id = ?", batch).fetch_one(&self.pool).await?.age)
    }

    pub async fn retry(&self, batch: i64, error: &str) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query!("UPDATE search_jobs SET attempts = attempts + 1, available_at = TIMESTAMPADD(SECOND, LEAST(3600, POW(2, LEAST(attempts, 11))), NOW(6)), last_error = ?, batch_id = NULL WHERE batch_id = ?", error, batch).execute(&mut *tx).await?;
        sqlx::query!("DELETE FROM search_batches WHERE id = ?", batch)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        log::warn!(action = "search_retry"; "batch={batch} {error}");
        Ok(())
    }

    pub async fn request_started(&self, gate: &mut crate::repository::ProcessLock) -> Result<i64> {
        Ok(sqlx::query!("INSERT INTO search_requests () VALUES ()")
            .execute(gate.connection().await?)
            .await?
            .last_insert_id() as i64)
    }

    pub async fn request_finished(&self, id: i64) -> Result<()> {
        sqlx::query!("DELETE FROM search_requests WHERE id = ?", id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn mark_polled(&self, id: i64) -> Result<()> {
        sqlx::query!(
            "UPDATE search_batches SET polled_at = NOW(6) WHERE id = ?",
            id
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[sqlx::test]
    async fn public_display_snapshot_cannot_mix_in_private_versions(pool: MySqlPool) {
        let policy = NamespacePolicy::new(&["alice".into()]).unwrap();
        let digest = policy.digest();
        let scopes = policy.json();
        sqlx::query!(
            "INSERT INTO namespace_policy (id, digest, scopes) VALUES (1, ?, ?)",
            digest,
            scopes
        )
        .execute(&pool)
        .await
        .unwrap();
        let user = sqlx::query!("INSERT INTO users (name) VALUES ('alice')")
            .execute(&pool)
            .await
            .unwrap()
            .last_insert_id() as i64;
        let ns = sqlx::query!(
            "INSERT INTO namespaces (name, user_id) VALUES ('alice', ?)",
            user
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_id() as i64;
        let id = sqlx::query!("INSERT INTO packages (name, scope, access, namespace_id) VALUES ('@alice/example', 'alice', 'public', ?)", ns).execute(&pool).await.unwrap().last_insert_id() as i64;
        sqlx::query!("INSERT INTO package_versions (package_id, version, publish_time) VALUES (?, '1.0.0', '2026-01-01')", id).execute(&pool).await.unwrap();
        sqlx::query!(
            "INSERT INTO package_tags (package_id, tag, version) VALUES (?, 'latest', '1.0.0')",
            id
        )
        .execute(&pool)
        .await
        .unwrap();
        let store = SearchStore::new(pool.clone(), policy);
        let view = store.snapshot().await.unwrap();
        let mut change = pool.begin().await.unwrap();
        sqlx::query!("UPDATE packages SET access = 'restricted' WHERE id = ?", id)
            .execute(&mut *change)
            .await
            .unwrap();
        sqlx::query!("INSERT INTO package_versions (package_id, version, publish_time) VALUES (?, '2.0.0', '2026-09-24')", id).execute(&mut *change).await.unwrap();
        sqlx::query!(
            "UPDATE package_tags SET version = '2.0.0' WHERE package_id = ?",
            id
        )
        .execute(&mut *change)
        .await
        .unwrap();
        sqlx::query!("INSERT INTO package_user_permissions (package_id, user_id, permission) VALUES (?, ?, 'write')", id, user).execute(&mut *change).await.unwrap();
        change.commit().await.unwrap();
        let display = store.display_snapshot(&[id], view).await.unwrap();
        assert_eq!(display[&id].version, "1.0.0");
        assert_eq!(display[&id].date, "2026-01-01T00:00:00.000Z");
        assert!(display[&id].maintainers.is_empty());
        assert!(store.display(&[id]).await.unwrap().is_empty());
    }
}
