use super::{
    BackendError, SearchIndex, TaskPage,
    store::{SearchStore, enqueue},
    worker,
};
use crate::repository::{ProcessLock, Repository};
use anyhow::{Context, Result, ensure};
use reqwest::{Method, StatusCode};
use serde_json::json;
use std::time::Duration;

async fn gate(repo: &dyn Repository, name: &str, timeout: Duration) -> Result<ProcessLock> {
    tokio::time::timeout(timeout, async {
        loop {
            if let Some(lock) = repo.try_acquire_process_lock(name).await? {
                return Ok(lock);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .with_context(|| format!("timed out draining {name}; search remains unavailable"))?
}

pub async fn reindex_all(
    repo: &dyn Repository,
    index: &SearchIndex,
    recover_reset: bool,
) -> Result<()> {
    let mut owner = repo
        .try_acquire_process_lock("search-rebuild")
        .await?
        .context("another search rebuild is running")?;
    let store = repo.search_store();
    store.begin_reset().await?;
    let result = rebuild(repo, index, &store, &mut owner, recover_reset).await;
    if let Err(ref e) = result {
        if owner.check().await.is_ok() {
            store.mark_incomplete(&format!("{e:#}")).await?;
        }
        log::error!(action = "search_rebuild_incomplete"; "{e:#}");
    }
    owner.release().await?;
    result
}

async fn tracked_submit(
    owner: &mut ProcessLock,
    store: &SearchStore,
    index: &SearchIndex,
    method: Method,
    path: &str,
    body: Option<serde_json::Value>,
) -> Result<u64> {
    let request = store.request_started(owner).await?;
    let result = index.submit(method, path, body).await;
    if result.is_ok()
        || result
            .as_ref()
            .err()
            .and_then(|e| e.downcast_ref::<BackendError>())
            .is_some_and(BackendError::definitive_rejection)
    {
        store.request_finished(request).await?;
    }
    result
}

async fn rebuild(
    repo: &dyn Repository,
    index: &SearchIndex,
    store: &SearchStore,
    owner: &mut ProcessLock,
    recover_reset: bool,
) -> Result<()> {
    let timeout = Duration::from_secs(index.config.rebuild_timeout_secs);
    let mut submit = gate(repo, "search-submit", timeout).await?;
    let mut poll = gate(repo, "search-poll", timeout).await?;
    let mut reconcile = gate(repo, "search-reconcile", timeout).await?;
    owner.check().await?;
    store.check_drained(recover_reset).await?;
    store.clear_old_jobs().await?;
    let path = format!(
        "/tasks/cancel?indexUids={}&statuses=enqueued,processing",
        index.uid
    );
    let task = tracked_submit(owner, store, index, Method::POST, &path, None).await?;
    index.wait(task).await?;
    let pending: TaskPage = serde_json::from_value(
        index
            .request(
                Method::GET,
                &format!(
                    "/tasks?indexUids={}&statuses=enqueued,processing&limit=1",
                    index.uid
                ),
                None,
            )
            .await?,
    )?;
    ensure!(
        pending.results.is_empty() && pending.next.is_none(),
        "old index tasks are still running"
    );
    owner.check().await?;
    match index
        .request(Method::GET, &format!("/indexes/{}", index.uid), None)
        .await
    {
        Ok(_) => {
            let task = tracked_submit(
                owner,
                store,
                index,
                Method::DELETE,
                &format!("/indexes/{}", index.uid),
                None,
            )
            .await?;
            index.wait(task).await?;
        }
        Err(e)
            if e.downcast_ref::<BackendError>()
                .is_some_and(|e| e.is(StatusCode::NOT_FOUND, "index_not_found")) => {}
        Err(e) => return Err(e),
    }
    owner.check().await?;
    let task = tracked_submit(
        owner,
        store,
        index,
        Method::POST,
        "/indexes",
        Some(json!({"uid": index.uid, "primaryKey": "id"})),
    )
    .await?;
    index.wait(task).await?;
    let task = tracked_submit(
        owner,
        store,
        index,
        Method::PATCH,
        &format!("/indexes/{}/settings", index.uid),
        Some(index.settings()),
    )
    .await?;
    index.wait(task).await?;
    index.verify_settings().await?;
    owner.check().await?;
    store.settings_ready().await?;
    let mut bound = 0;
    let mut total = 0;
    for local in [true, false] {
        let mut cursor = 0;
        loop {
            owner.check().await?;
            let ids = store.scan(cursor, local).await?;
            if ids.is_empty() {
                break;
            }
            cursor = *ids.last().unwrap();
            let (last, count) = store.enqueue_public(&ids).await?;
            if last > 0 {
                bound = last;
            }
            total += count;
            log::info!(action = "search_rebuild_enqueue"; "local={local} cursor={cursor} enqueued={total}");
        }
    }
    submit.check().await?;
    poll.check().await?;
    reconcile.check().await?;
    store.resume(bound).await?;
    submit.release().await?;
    poll.release().await?;
    reconcile.release().await?;
    tokio::time::timeout(timeout, async {
        loop {
            owner.check().await?;
            let (remaining, failed) = store.remaining(bound).await?;
            log::info!(action = "search_rebuild_progress"; "enqueued={total} bound={bound} remaining={remaining} failed={failed}");
            if remaining == 0 { return Ok::<_, anyhow::Error>(()) }
            for _ in 0..index.config.max_inflight {
                if !worker::submit_once(repo, index).await? { break }
            }
            worker::poll_once(repo, index).await?;
            tokio::time::sleep(Duration::from_secs(index.config.poll_interval_secs)).await;
        }
    }).await.context("search rebuild incomplete: timed out waiting for queued jobs")??;
    store.mark_complete().await?;
    log::info!(action = "search_rebuild_complete"; "enqueued={total} bound={bound}");
    Ok(())
}

impl SearchStore {
    async fn begin_reset(&self) -> Result<()> {
        sqlx::query!("UPDATE search_state SET ready = FALSE, paused = TRUE, rebuilding = TRUE, rebuild_bound = 0, rebuild_error = NULL WHERE id = 1").execute(&self.pool).await?;
        Ok(())
    }

    async fn check_drained(&self, recover: bool) -> Result<()> {
        if recover {
            sqlx::query!("DELETE FROM search_requests")
                .execute(&self.pool)
                .await?;
        }
        let requests = sqlx::query!("SELECT COUNT(*) AS count FROM search_requests")
            .fetch_one(&self.pool)
            .await?
            .count;
        ensure!(
            requests == 0,
            "uncertain HTTP submissions remain; stop all search processes and drain/restart proxies and Meilisearch before re-running with --recover-reset"
        );
        Ok(())
    }

    async fn clear_old_jobs(&self) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query!("DELETE FROM search_jobs")
            .execute(&mut *tx)
            .await?;
        sqlx::query!("DELETE FROM search_batches")
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn settings_ready(&self) -> Result<()> {
        sqlx::query!("UPDATE search_state SET ready = TRUE WHERE id = 1")
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn scan(&self, after: i64, local: bool) -> Result<Vec<i64>> {
        Ok(sqlx::query!(
            "SELECT id FROM packages WHERE id > ? AND (source IS NULL) = ? ORDER BY id LIMIT 500",
            after,
            local
        )
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(|r| r.id)
        .collect())
    }

    async fn enqueue_public(&self, ids: &[i64]) -> Result<(i64, usize)> {
        let mut tx = self.snapshot().await?;
        let mut bound = 0;
        let mut count = 0;
        for pkg in Self::packages(&mut tx, ids).await? {
            if !pkg.eligible(&self.policy)? {
                continue;
            }
            enqueue(&mut tx, pkg.id).await?;
            bound = sqlx::query!("SELECT LAST_INSERT_ID() AS `id!: u64`")
                .fetch_one(&mut *tx)
                .await?
                .id as i64;
            count += 1;
        }
        tx.commit().await?;
        Ok((bound, count))
    }

    async fn resume(&self, bound: i64) -> Result<()> {
        sqlx::query!("UPDATE search_state SET paused = FALSE, rebuild_bound = ?, refresh_cursor = 0, refresh_after = NOW() WHERE id = 1", bound).execute(&self.pool).await?;
        Ok(())
    }

    pub async fn remaining(&self, bound: i64) -> Result<(i64, i64)> {
        let row = sqlx::query!("SELECT COUNT(*) AS remaining, CAST(COALESCE(SUM(attempts > 0), 0) AS SIGNED) AS `failed!: i64` FROM search_jobs WHERE id <= ?", bound).fetch_one(&self.pool).await?;
        Ok((row.remaining, row.failed))
    }

    async fn mark_complete(&self) -> Result<()> {
        sqlx::query!("UPDATE search_state SET rebuilding = FALSE WHERE id = 1")
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub(crate) async fn mark_incomplete(&self, error: &str) -> Result<()> {
        sqlx::query!(
            "UPDATE search_state SET rebuilding = FALSE, rebuild_error = ? WHERE id = 1 AND rebuilding = TRUE",
            error
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}
