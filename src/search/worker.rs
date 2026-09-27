use super::{BackendError, SearchIndex, TaskPage, build_current, store::SearchStore};
use crate::repository::Repository;
use anyhow::{Result, ensure};
use reqwest::{Method, StatusCode};
use serde_json::Value;
use std::{collections::HashMap, sync::Arc, time::Duration};

pub async fn submit_once(repo: &dyn Repository, index: &SearchIndex) -> Result<bool> {
    let Some(mut gate) = repo.try_acquire_process_lock("search-submit").await? else {
        return Ok(false);
    };
    let store = repo.search_store();
    if store.state().await?.paused != 0 {
        return Ok(false);
    }
    let mut after = 0;
    loop {
        let batches = store.batches(after).await?;
        if batches.is_empty() {
            break;
        }
        for batch in batches {
            after = batch.id;
            if batch.task_uid.is_none() {
                store
                    .retry(batch.id, "submission interrupted before task UID was saved")
                    .await?;
            }
        }
    }
    let Some(batch) = store.claim(index.config.max_inflight).await? else {
        return Ok(false);
    };
    let document = match build_current(repo, batch.package_id).await {
        Ok(doc) => doc,
        Err(e) => {
            store
                .retry(batch.id, &format!("build failed: {e:#}"))
                .await?;
            return Ok(true);
        }
    };
    gate.check().await?;
    if store.state().await?.paused != 0 {
        store.retry(batch.id, "search paused").await?;
        return Ok(false);
    }
    let request = store.request_started(&mut gate).await?;
    match index.write(batch.package_id, document.as_ref()).await {
        Ok(uid) => {
            store.request_finished(request).await?;
            gate.check().await?;
            store.submitted(batch.id, uid).await?;
            log::info!(action = "search_submitted"; "batch={} package_id={} uid={uid}", batch.id, batch.package_id);
        }
        Err(e) => {
            if e.downcast_ref::<BackendError>()
                .is_some_and(BackendError::definitive_rejection)
            {
                store.request_finished(request).await?;
            }
            store
                .retry(batch.id, &format!("submit failed: {e:#}"))
                .await?;
        }
    }
    gate.release().await?;
    Ok(true)
}

async fn task_statuses(index: &SearchIndex, uids: &[u64]) -> Result<HashMap<u64, String>> {
    let filter = uids
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let mut next = None;
    let mut statuses = HashMap::new();
    loop {
        let from = next.map(|uid| format!("&from={uid}")).unwrap_or_default();
        let page: TaskPage = serde_json::from_value(
            index
                .request(
                    Method::GET,
                    &format!("/tasks?uids={filter}&limit=100{from}"),
                    None,
                )
                .await?,
        )?;
        for task in page.results {
            if uids.contains(&task.uid) {
                statuses.insert(task.uid, task.status);
            }
        }
        match page.next {
            Some(cursor) => {
                ensure!(
                    next.is_none_or(|previous| cursor < previous),
                    "task pagination did not advance"
                );
                next = Some(cursor);
            }
            None => break,
        }
    }
    for uid in uids {
        if statuses.contains_key(uid) {
            continue;
        }
        match index.task(*uid).await {
            Ok(task) => {
                statuses.insert(*uid, task.status);
            }
            Err(e)
                if e.downcast_ref::<BackendError>()
                    .is_some_and(|e| e.is(StatusCode::NOT_FOUND, "task_not_found")) =>
            {
                log::warn!(action = "search_task_not_found"; "uid={uid}; confirmed without proof of index application");
                statuses.insert(*uid, "task_not_found".into());
            }
            Err(e) => log::warn!(action = "search_poll_failed"; "uid={uid} {e:#}"),
        }
    }
    Ok(statuses)
}

pub async fn poll_once(repo: &dyn Repository, index: &SearchIndex) -> Result<()> {
    let Some(mut gate) = repo.try_acquire_process_lock("search-poll").await? else {
        return Ok(());
    };
    let store = repo.search_store();
    let mut after = 0;
    loop {
        if store.state().await?.paused != 0 {
            break;
        }
        let batches = store.batches(after).await?;
        if batches.is_empty() {
            break;
        }
        after = batches.last().unwrap().id;
        let uids: Vec<_> = batches.iter().filter_map(|b| b.task_uid).collect();
        if uids.is_empty() {
            continue;
        }
        let statuses = task_statuses(index, &uids).await?;
        gate.check().await?;
        if store.state().await?.paused != 0 {
            break;
        }
        for batch in batches {
            let Some(status) = batch.task_uid.and_then(|uid| statuses.get(&uid)) else {
                continue;
            };
            store.mark_polled(batch.id).await?;
            match status.as_str() {
                "succeeded" | "task_not_found" => {
                    let age = store.confirmation_age(batch.id).await?;
                    store.finish(batch.id).await?;
                    log::info!(action = "search_confirmed"; "batch={} status={} confirmation_age_us={age}", batch.id, status);
                }
                "failed" | "canceled" => store.retry(batch.id, status).await?,
                "enqueued" | "processing" => {}
                other => log::warn!(action = "search_poll_failed"; "unknown task status {other}"),
            }
        }
    }
    gate.release().await?;
    store.log_health(index.config.max_inflight).await?;
    Ok(())
}

pub async fn reconcile_once(repo: &dyn Repository, index: &SearchIndex) -> Result<()> {
    let Some(mut gate) = repo.try_acquire_process_lock("search-reconcile").await? else {
        return Ok(());
    };
    let store = repo.search_store();
    if store.state().await?.paused != 0 {
        return Ok(());
    }
    let Some((cursor, ids)) = store.refresh_page().await? else {
        return Ok(());
    };
    for id in &ids {
        if store.state().await?.paused != 0 {
            return Ok(());
        }
        let expected = match build_current(repo, *id).await {
            Ok(doc) => doc,
            Err(e) => {
                store.enqueue_if_absent(*id).await?;
                log::warn!(action = "search_reconcile"; "package_id={id} {e:#}");
                continue;
            }
        };
        let actual = match index
            .request(
                Method::GET,
                &format!("/indexes/{}/documents/{id}", index.uid),
                None,
            )
            .await
        {
            Ok(doc) => Some(doc),
            Err(e)
                if e.downcast_ref::<BackendError>()
                    .is_some_and(|e| e.is(StatusCode::NOT_FOUND, "document_not_found")) =>
            {
                None
            }
            Err(e) => return Err(e),
        };
        if expected.map(serde_json::to_value).transpose()? != actual {
            store.enqueue_if_absent(*id).await?;
            log::info!(action = "search_reconcile_difference"; "package_id={id}");
        }
    }
    gate.check().await?;
    if let Some(last) = ids.last() {
        store.advance_refresh(cursor, *last).await?;
    } else {
        let mut offset = 0;
        loop {
            if store.state().await?.paused != 0 {
                return Ok(());
            }
            let page = index
                .request(
                    Method::GET,
                    &format!(
                        "/indexes/{}/documents?offset={offset}&limit=100&fields=id",
                        index.uid
                    ),
                    None,
                )
                .await?;
            let hits = page
                .get("results")
                .and_then(Value::as_array)
                .ok_or_else(|| anyhow::anyhow!("invalid document listing"))?;
            if hits.is_empty() {
                break;
            }
            for hit in hits {
                let id = hit
                    .get("id")
                    .and_then(Value::as_str)
                    .and_then(|s| s.parse::<i64>().ok())
                    .filter(|id| *id > 0)
                    .ok_or_else(|| {
                        anyhow::anyhow!("invalid index document ID; reindex required")
                    })?;
                if store.current(id).await?.is_none() {
                    store.enqueue_if_absent(id).await?;
                }
            }
            offset += hits.len();
        }
        gate.check().await?;
        store
            .complete_refresh(index.config.refresh_interval_secs)
            .await?;
    }
    gate.release().await?;
    Ok(())
}

pub async fn run(repo: Arc<dyn Repository>, index: Arc<SearchIndex>) -> Result<()> {
    let submit = async {
        loop {
            match submit_once(&*repo, &index).await {
                Ok(true) => continue,
                Ok(false) => {}
                Err(e) => log::warn!(action = "search_submit_loop"; "{e:#}"),
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    let poll = async {
        loop {
            if let Err(e) = poll_once(&*repo, &index).await {
                log::warn!(action = "search_poll_loop"; "{e:#}");
            }
            tokio::time::sleep(Duration::from_secs(index.config.poll_interval_secs)).await;
        }
    };
    let maintenance = async {
        loop {
            if let Ok(state) = repo.search_store().state().await
                && state.rebuilding != 0
                && let Ok(Some(lock)) = repo.try_acquire_process_lock("search-rebuild").await
            {
                let _ = repo
                    .search_store()
                    .mark_incomplete("rebuild process interrupted; run reindex-search again")
                    .await;
                let _ = lock.release().await;
            }
            if let Err(e) = reconcile_once(&*repo, &index).await {
                log::warn!(action = "search_reconcile_loop"; "{e:#}");
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    };
    tokio::select! { () = submit => {}, () = poll => {}, () = maintenance => {} }
    Ok(())
}

impl SearchStore {
    pub async fn enqueue_if_absent(&self, id: i64) -> Result<()> {
        sqlx::query!("INSERT INTO search_jobs (package_id) SELECT ? WHERE NOT EXISTS (SELECT 1 FROM search_jobs WHERE package_id = ?)", id, id).execute(&self.pool).await?;
        Ok(())
    }

    async fn refresh_page(&self) -> Result<Option<(i64, Vec<i64>)>> {
        let state = sqlx::query!(
            "SELECT refresh_cursor FROM search_state WHERE id = 1 AND refresh_after <= NOW()"
        )
        .fetch_optional(&self.pool)
        .await?;
        let Some(state) = state else { return Ok(None) };
        let rows = sqlx::query!(
            "SELECT id FROM packages WHERE id > ? ORDER BY id LIMIT 100",
            state.refresh_cursor
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(Some((
            state.refresh_cursor,
            rows.into_iter().map(|r| r.id).collect(),
        )))
    }

    async fn advance_refresh(&self, previous: i64, next: i64) -> Result<()> {
        sqlx::query!(
            "UPDATE search_state SET refresh_cursor = ? WHERE id = 1 AND refresh_cursor = ?",
            next,
            previous
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn complete_refresh(&self, interval: u64) -> Result<()> {
        sqlx::query!("UPDATE search_state SET refresh_cursor = 0, refresh_after = TIMESTAMPADD(SECOND, ?, NOW()) WHERE id = 1", interval).execute(&self.pool).await?;
        Ok(())
    }

    pub async fn log_health(&self, limit: u32) -> Result<()> {
        let jobs = sqlx::query!("SELECT COUNT(*) AS unconfirmed, CAST(COALESCE(SUM(batch_id IS NULL), 0) AS SIGNED) AS `pending!: i64`, CAST(COALESCE(SUM(attempts > 0), 0) AS SIGNED) AS `failed!: i64`, CAST(COALESCE(SUM(attempts), 0) AS SIGNED) AS `retries!: i64`, COALESCE(TIMESTAMPDIFF(SECOND, MIN(created_at), NOW()), 0) AS `oldest!: i64` FROM search_jobs").fetch_one(&self.pool).await?;
        let batches = sqlx::query!("SELECT COUNT(*) AS inflight, COALESCE(MAX(TIMESTAMPDIFF(SECOND, COALESCE(polled_at, created_at), NOW())), 0) AS `poll_lag!: i64` FROM search_batches").fetch_one(&self.pool).await?;
        log::info!(action = "search_health"; "unconfirmed={} pending={} inflight={}/{limit} failed={} retries={} oldest_unconfirmed_secs={} poll_lag_secs={}", jobs.unconfirmed, jobs.pending, batches.inflight, jobs.failed, jobs.retries, jobs.oldest, batches.poll_lag);
        Ok(())
    }
}
