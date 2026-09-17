use crate::config::Config;
use crate::repository::Repository;
use crate::search::SearchIndex;
use crate::worker::sync_package::{self, SyncPackageError};
use std::sync::Arc;
use std::time::Duration;

pub async fn run_task_consumer(
    repo: Arc<dyn Repository>,
    config: Config,
    client: reqwest::Client,
    search: Option<Arc<SearchIndex>>,
) -> anyhow::Result<()> {
    let poll_interval = Duration::from_millis(config.worker.consumer_poll_interval_ms);
    let task_timeout = Duration::from_secs(config.worker.task_timeout_secs);

    loop {
        match repo.claim_sync_task().await {
            Ok(Some(mut claim)) => {
                let task = claim.task.clone();
                log::info!(
                    action = "sync_start";
                    "syncing package task_id={} name={} source={} attempt={}",
                    task.id, task.name, task.source, task.attempts,
                );

                let start = std::time::Instant::now();
                let result = tokio::time::timeout(
                    task_timeout,
                    sync_package::sync_package(
                        &repo,
                        &config,
                        &mut claim,
                        &client,
                        search.as_deref(),
                    ),
                )
                .await
                .unwrap_or_else(|_| {
                    Err(SyncPackageError::Other(anyhow::anyhow!(
                        "sync task timed out after {} seconds",
                        task_timeout.as_secs()
                    )))
                });
                let elapsed = start.elapsed().as_millis() as u64;

                match result {
                    Ok(()) => {
                        log::info!(
                            action = "sync_done";
                            "task_id={} name={} elapsed_ms={elapsed}",
                            task.id, task.name,
                        );
                        repo.complete_sync_task(&mut claim, None).await?;
                    }
                    Err(SyncPackageError::LocallyOwned(msg)) => {
                        log::warn!(
                            action = "sync_conflict";
                            "task_id={} name={} conflict: {msg}",
                            task.id, task.name,
                        );
                        repo.fail_task_no_retry(&mut claim, &msg).await?;
                    }
                    Err(SyncPackageError::Other(e)) => {
                        let err_str = format!("{e:#}");
                        log::warn!(
                            action = "sync_failed";
                            "task_id={} name={} attempt={}/{} error={err_str}",
                            task.id, task.name, task.attempts, task.max_attempts,
                        );
                        if task.attempts >= task.max_attempts {
                            log::error!(
                                action = "sync_dead";
                                "task exhausted retries task_id={} name={} attempts={}",
                                task.id, task.name, task.attempts,
                            );
                        }
                        repo.complete_sync_task(&mut claim, Some(&err_str)).await?;
                    }
                }

                claim.release().await?;

                if let Ok(statuses) = repo.count_tasks_by_status().await {
                    let pending = statuses.get("pending").copied().unwrap_or(0);
                    let running = statuses.get("running").copied().unwrap_or(0);
                    let done = statuses.get("done").copied().unwrap_or(0);
                    let failed = statuses.get("failed").copied().unwrap_or(0);
                    log::info!(
                        action = "queue_summary";
                        "queue status pending={pending} running={running} done={done} failed={failed}",
                    );
                }
            }
            Ok(None) => {
                tokio::time::sleep(poll_interval).await;
            }
            Err(e) => {
                log::error!(action = "claim_error"; "failed to claim task: {e:#}");
                tokio::time::sleep(poll_interval).await;
            }
        }
    }
}
