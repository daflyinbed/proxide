use super::*;
use crate::config::LocalConfig;
use crate::repository::SyncVersionInput;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

struct Fixture {
    repo: MysqlRepository,
    directory: PathBuf,
}

impl Fixture {
    async fn new(pool: Pool<MySql>) -> Self {
        let directory = std::env::temp_dir().join(format!("proxide-sync-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let storage = Storage::new(&StorageConfig::Local(LocalConfig {
            directory: directory.to_string_lossy().into_owned(),
            compress_json: false,
            zstd_level: 0,
        }))
        .unwrap();
        let repo = MysqlRepository {
            pool,
            storage,
            policy: NamespacePolicy::default(),
        };
        repo.initialize_policy().await.unwrap();
        Self { repo, directory }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

async fn snapshot(repo: &MysqlRepository, version: &str) -> SyncPackageCommitParams {
    let manifest = repo
        .prepare_json_dist(serde_json::to_vec(&serde_json::json!({"version": version})).unwrap())
        .await
        .unwrap();
    SyncPackageCommitParams {
        name: "pkg".to_string(),
        scope: None,
        description: None,
        source: "npm".to_string(),
        maintainer_user_ids: vec![],
        versions: vec![SyncVersionInput {
            version: version.to_string(),
            publish_time: None,
            is_pre_release: false,
            padding_version: Some(crate::npm::pad_version(version)),
            tar_shasum: None,
            tar_integrity: None,
        }],
        tags: HashMap::from([("latest".to_string(), version.to_string())]),
        abbrev_manifest: manifest.clone(),
        full_manifest: manifest,
    }
}

#[sqlx::test]
async fn db_sync_preserves_followup_and_processes_other_packages(pool: Pool<MySql>) {
    let fixture = Fixture::new(pool).await;
    let repo = &fixture.repo;
    repo.enqueue_sync_task("pkg", "test").await.unwrap();
    let mut first = repo.claim_sync_task().await.unwrap().unwrap();
    let old_snapshot = snapshot(repo, "1.0.0").await;
    let followup_id = repo
        .enqueue_sync_task("pkg", "test")
        .await
        .unwrap()
        .unwrap();
    assert!(
        repo.enqueue_sync_task("pkg", "test")
            .await
            .unwrap()
            .is_none()
    );
    repo.enqueue_sync_task("other", "test").await.unwrap();

    let mut other = repo.claim_sync_task().await.unwrap().unwrap();
    assert_eq!(other.task.name, "other");
    assert!(repo.claim_sync_task().await.unwrap().is_none());
    let pending = sqlx::query!(
        "SELECT status, attempts FROM sync_tasks WHERE id = ?",
        followup_id
    )
    .fetch_one(&repo.pool)
    .await
    .unwrap();
    assert_eq!(pending.status, "pending");
    assert_eq!(pending.attempts, 0);
    repo.complete_sync_task(&mut other, None).await.unwrap();
    other.release().await.unwrap();

    repo.commit_sync_package(&mut first, old_snapshot)
        .await
        .unwrap();
    repo.complete_sync_task(&mut first, None).await.unwrap();
    first.release().await.unwrap();

    let mut followup = repo.claim_sync_task().await.unwrap().unwrap();
    assert_eq!(followup.task.id, followup_id);
    assert_eq!(followup.task.attempts, 1);
    repo.commit_sync_package(&mut followup, snapshot(repo, "1.0.1").await)
        .await
        .unwrap();
    repo.complete_sync_task(&mut followup, None).await.unwrap();
    followup.release().await.unwrap();
    let package = repo.get_package_by_name("pkg").await.unwrap().unwrap();
    let versions = repo.list_versions(package.id).await.unwrap();
    assert_eq!(versions.len(), 1);
    assert_eq!(versions[0].version, "1.0.1");
}

#[sqlx::test]
async fn db_sync_concurrent_claims_serialize_duplicate_pending_tasks(pool: Pool<MySql>) {
    let fixture = Fixture::new(pool).await;
    let repo = &fixture.repo;
    sqlx::query!(
        "INSERT INTO sync_tasks (name, source) VALUES ('pkg', 'test'), ('pkg', 'test'), ('other', 'test'), ('other', 'test')"
    )
    .execute(&repo.pool)
    .await
    .unwrap();

    let results = futures::future::join_all((0..8).map(|_| repo.claim_sync_task())).await;
    let mut claims: Vec<_> = results
        .into_iter()
        .filter_map(|result| result.unwrap())
        .collect();
    while let Some(claim) = repo.claim_sync_task().await.unwrap() {
        claims.push(claim);
    }
    assert_eq!(claims.len(), 2);
    assert_ne!(claims[0].task.name, claims[1].task.name);
    for mut claim in claims {
        repo.complete_sync_task(&mut claim, None).await.unwrap();
        claim.release().await.unwrap();
    }
}

#[sqlx::test]
async fn db_sync_skips_locked_head_without_claiming_its_followup(pool: Pool<MySql>) {
    let fixture = Fixture::new(pool).await;
    let repo = &fixture.repo;
    let id = repo
        .enqueue_sync_task("pkg", "test")
        .await
        .unwrap()
        .unwrap();
    sqlx::query!("INSERT INTO sync_tasks (name, source) VALUES ('pkg', 'test')")
        .execute(&repo.pool)
        .await
        .unwrap();
    repo.enqueue_sync_task("other", "test").await.unwrap();
    let mut claiming = repo.pool.begin().await.unwrap();
    sqlx::query!("SELECT id FROM sync_tasks WHERE id = ? FOR UPDATE", id)
        .fetch_one(&mut *claiming)
        .await
        .unwrap();

    let mut other = tokio::time::timeout(std::time::Duration::from_secs(2), repo.claim_sync_task())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(other.task.name, "other");
    assert!(repo.claim_sync_task().await.unwrap().is_none());
    claiming.rollback().await.unwrap();
    repo.complete_sync_task(&mut other, None).await.unwrap();
    other.release().await.unwrap();
    let mut first = repo.claim_sync_task().await.unwrap().unwrap();
    assert_eq!(first.task.id, id);
    repo.complete_sync_task(&mut first, None).await.unwrap();
    first.release().await.unwrap();
}

#[sqlx::test]
async fn db_sync_retry_keeps_followup_pending(pool: Pool<MySql>) {
    let fixture = Fixture::new(pool).await;
    let repo = &fixture.repo;
    let first_id = repo
        .enqueue_sync_task("pkg", "test")
        .await
        .unwrap()
        .unwrap();
    let mut first = repo.claim_sync_task().await.unwrap().unwrap();
    let followup_id = repo
        .enqueue_sync_task("pkg", "test")
        .await
        .unwrap()
        .unwrap();
    repo.complete_sync_task(&mut first, Some("temporary failure"))
        .await
        .unwrap();
    first.release().await.unwrap();

    let mut retry = repo.claim_sync_task().await.unwrap().unwrap();
    assert_eq!(retry.task.id, first_id);
    assert_eq!(retry.task.attempts, 2);
    assert!(repo.claim_sync_task().await.unwrap().is_none());
    repo.fail_task_no_retry(&mut retry, "locally owned")
        .await
        .unwrap();
    retry.release().await.unwrap();
    let mut followup = repo.claim_sync_task().await.unwrap().unwrap();
    assert_eq!(followup.task.id, followup_id);
    assert_eq!(followup.task.attempts, 1);
    repo.complete_sync_task(&mut followup, None).await.unwrap();
    followup.release().await.unwrap();
}

#[sqlx::test]
async fn db_sync_recovery_skips_live_tasks_and_reclaims_released_tasks(pool: Pool<MySql>) {
    let fixture = Fixture::new(pool).await;
    let repo = &fixture.repo;
    repo.enqueue_sync_task("pkg", "test").await.unwrap();
    let claim = repo.claim_sync_task().await.unwrap().unwrap();
    let id = claim.task.id;
    sqlx::query!(
        "UPDATE sync_tasks SET started_at = '2000-01-01' WHERE id = ?",
        id
    )
    .execute(&repo.pool)
    .await
    .unwrap();
    assert_eq!(repo.requeue_stale_tasks(60).await.unwrap(), 0);
    claim.release().await.unwrap();
    assert_eq!(repo.requeue_stale_tasks(60).await.unwrap(), 1);
    let mut recovered = repo.claim_sync_task().await.unwrap().unwrap();
    assert_eq!(recovered.task.id, id);
    assert_eq!(recovered.task.attempts, 2);
    repo.complete_sync_task(&mut recovered, None).await.unwrap();
    recovered.release().await.unwrap();
}

#[sqlx::test]
async fn db_sync_lost_lock_cannot_commit_or_finish_reclaimed_task(pool: Pool<MySql>) {
    let fixture = Fixture::new(pool).await;
    let repo = &fixture.repo;
    repo.enqueue_sync_task("pkg", "test").await.unwrap();
    let mut old = repo.claim_sync_task().await.unwrap().unwrap();
    let old_snapshot = snapshot(repo, "1.0.0").await;
    let id = old.task.id;
    sqlx::query!(
        "UPDATE sync_tasks SET started_at = '2000-01-01' WHERE id = ?",
        id
    )
    .execute(&repo.pool)
    .await
    .unwrap();
    sqlx::query!("SELECT RELEASE_LOCK(?) AS released", old.lock.name)
        .fetch_one(old.lock.connection.as_mut().unwrap())
        .await
        .unwrap();
    assert_eq!(repo.requeue_stale_tasks(60).await.unwrap(), 1);

    let mut current = repo.claim_sync_task().await.unwrap().unwrap();
    repo.commit_sync_package(&mut current, snapshot(repo, "1.0.1").await)
        .await
        .unwrap();
    assert!(
        repo.commit_sync_package(&mut old, old_snapshot)
            .await
            .is_err()
    );
    assert!(repo.complete_sync_task(&mut old, None).await.is_err());
    assert!(
        repo.fail_task_no_retry(&mut old, "old error")
            .await
            .is_err()
    );
    let task = sqlx::query!("SELECT status, attempts FROM sync_tasks WHERE id = ?", id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
    assert_eq!(task.status, "running");
    assert_eq!(task.attempts, 2);
    repo.complete_sync_task(&mut current, None).await.unwrap();
    current.release().await.unwrap();
    let package = repo.get_package_by_name("pkg").await.unwrap().unwrap();
    let versions = repo.list_versions(package.id).await.unwrap();
    assert_eq!(versions.len(), 1);
    assert_eq!(versions[0].version, "1.0.1");
}

#[sqlx::test]
async fn db_sync_timeout_retries_releases_lock_and_keeps_consumer_running(pool: Pool<MySql>) {
    let fixture = Fixture::new(pool).await;
    let repo: Arc<dyn Repository> = Arc::new(fixture.repo.clone());
    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/hung"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(60)))
        .expect(3)
        .mount(&upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/healthy"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "name": "healthy", "versions": {}, "dist-tags": {}
        })))
        .expect(1)
        .mount(&upstream)
        .await;
    let mut config: crate::config::Config =
        toml::from_str(include_str!("../../../e2e/proxide.e2e.toml")).unwrap();
    config.auth = crate::config::AuthConfig::default();
    config.worker.upstream_registry = upstream.uri();
    config.worker.task_timeout_secs = 1;
    config.worker.consumer_poll_interval_ms = 10;
    repo.enqueue_sync_task("hung", "test").await.unwrap();
    repo.enqueue_sync_task("healthy", "test").await.unwrap();

    let consumer = tokio::spawn(crate::worker::run_task_consumer(
        repo.clone(),
        config,
        reqwest::Client::new(),
        None,
    ));
    let result = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let statuses = repo.count_tasks_by_status().await.unwrap();
            if statuses.get("failed") == Some(&1) && statuses.get("done") == Some(&1) {
                break;
            }
            assert!(
                !consumer.is_finished(),
                "consumer exited after task timeout"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    consumer.abort();
    let _ = consumer.await;
    result.expect("consumer did not retry and move on after task timeout");
    assert!(repo.get_package_by_name("hung").await.unwrap().is_none());
    assert!(repo.get_package_by_name("healthy").await.unwrap().is_some());
    upstream.verify().await;
}
