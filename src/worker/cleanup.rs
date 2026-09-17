use crate::config::Config;
use crate::repository::Repository;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::MissedTickBehavior;

pub async fn run_cleanup_scheduler(
    repo: Arc<dyn Repository>,
    config: Config,
) -> anyhow::Result<()> {
    let mut stale_ticker = tokio::time::interval(Duration::from_secs(
        config.worker.task_timeout_secs.clamp(1, 60),
    ));
    let mut retention_ticker = tokio::time::interval(Duration::from_secs(24 * 3600));
    stale_ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    retention_ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        let result = tokio::select! {
            _ = stale_ticker.tick() => requeue_stale_tasks(&repo, &config).await,
            _ = retention_ticker.tick() => cleanup_old_tasks(&repo, &config).await,
        };
        if let Err(e) = result {
            log::error!(action = "cleanup_error"; "cleanup failed: {e:#}");
        }
    }
}

pub async fn cleanup_once(repo: &Arc<dyn Repository>, config: &Config) -> anyhow::Result<()> {
    requeue_stale_tasks(repo, config).await?;
    cleanup_old_tasks(repo, config).await
}

async fn requeue_stale_tasks(repo: &Arc<dyn Repository>, config: &Config) -> anyhow::Result<()> {
    let stale = repo
        .requeue_stale_tasks(config.worker.task_timeout_secs)
        .await?;
    if stale > 0 {
        log::warn!(action = "requeue_stale", count = stale; "requeued stale tasks");
    }
    Ok(())
}

async fn cleanup_old_tasks(repo: &Arc<dyn Repository>, config: &Config) -> anyhow::Result<()> {
    let deleted = repo
        .cleanup_old_tasks(config.worker.task_retention_days)
        .await?;
    if deleted > 0 {
        log::info!(action = "cleanup_old", count = deleted, retention_days = config.worker.task_retention_days; "cleaned up old tasks");
    }

    Ok(())
}
