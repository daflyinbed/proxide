use proxide::{
    config::Config,
    search::{
        SearchIndex,
        document::{parse_hit, public_filter},
        rebuild::reindex_all,
        store::{SearchStore, enqueue},
        worker::{poll_once, submit_once},
    },
    state::AppState,
};
use reqwest::{Client, Method};
use serde_json::{Value, json};
use sqlx::{ConnectOptions, MySqlPool};
use std::{path::PathBuf, sync::Arc};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path, query_param},
};

struct Fixture {
    state: AppState,
    pool: MySqlPool,
    meili: MockServer,
    base: String,
    server: tokio::task::JoinHandle<()>,
    dir: PathBuf,
}

impl Fixture {
    async fn new(pool: MySqlPool) -> Self {
        let dir = std::env::temp_dir().join(format!("proxide-search-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("objects")).unwrap();
        let meili = MockServer::start().await;
        let config: Config = toml::from_str(&format!(
            r#"
[database]
uri = {uri:?}
[server]
port = 0
rootUrl = "http://localhost"
tarballCacheDir = {tarballs:?}
[storage.Local]
directory = {objects:?}
[log]
level = "error"
[worker]
pollerEnabled = false
[auth]
allowScopes = ["alice", "acme"]
admins = ["platform-admin"]
[cdn]
enabled = false
unpackedDir = {unpacked:?}
[search]
meiliUrl = {meili:?}
indexName = "test"
requestTimeoutSecs = 1
rebuildTimeoutSecs = 2
pollIntervalSecs = 1
maxInflight = 2
"#,
            uri = pool.connect_options().to_url_lossy().to_string(),
            tarballs = dir.join("tarballs").to_string_lossy(),
            objects = dir.join("objects").to_string_lossy(),
            unpacked = dir.join("unpacked").to_string_lossy(),
            meili = meili.uri()
        ))
        .unwrap();
        let state = AppState::new(config).await.unwrap();
        state.repo.migrate().await.unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let router = proxide::routes::build_router(state.clone());
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        Self {
            state,
            pool,
            meili,
            base,
            server,
            dir,
        }
    }

    fn store(&self) -> SearchStore {
        self.state.repo.search_store()
    }
    fn index(&self) -> &SearchIndex {
        self.state.search.as_ref().unwrap()
    }

    async fn ready(&self) {
        sqlx::query!("UPDATE search_state SET ready = TRUE, paused = FALSE WHERE id = 1")
            .execute(&self.pool)
            .await
            .unwrap();
        Mock::given(method("GET"))
            .and(path("/indexes/test/settings"))
            .respond_with(ResponseTemplate::new(200).set_body_json(self.index().settings()))
            .mount(&self.meili)
            .await;
        Mock::given(method("GET"))
            .and(path("/indexes/test"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"primaryKey":"id"})))
            .mount(&self.meili)
            .await;
    }

    async fn package(&self, name: &str, access: &str) -> i64 {
        let scope = proxide::namespace::package_scope(name).unwrap();
        let local = scope == Some("alice");
        let ns = if local {
            sqlx::query!("INSERT IGNORE INTO users (name) VALUES ('alice')")
                .execute(&self.pool)
                .await
                .unwrap();
            let id = sqlx::query!("SELECT id FROM users WHERE name = 'alice'")
                .fetch_one(&self.pool)
                .await
                .unwrap()
                .id;
            Some(
                match self.state.repo.get_namespace("alice").await.unwrap() {
                    Some(ns) => ns.id,
                    None => self
                        .state
                        .repo
                        .bind_user_namespace("alice", id)
                        .await
                        .unwrap(),
                },
            )
        } else {
            None
        };
        let source = if local { None } else { Some("npm") };
        let manifest = json!({"name":name,"description":"public description","keywords":["example"],"versions":{},"dist-tags":{}});
        let dist = self
            .state
            .repo
            .prepare_json_dist(serde_json::to_vec(&manifest).unwrap())
            .await
            .unwrap();
        let id = sqlx::query!("INSERT INTO packages (name, scope, source, access, namespace_id, full_dist_id) VALUES (?, ?, ?, ?, ?, ?)", name, scope, source, access, ns, dist.id()).execute(&self.pool).await.unwrap().last_insert_id() as i64;
        self.version(id, "1.0.0", 0).await;
        id
    }

    async fn version(&self, id: i64, version: &str, rank: u64) {
        let padding = proxide::npm::pad_version(version);
        let pre = version.contains('-');
        sqlx::query!("INSERT INTO package_versions (package_id, version, publish_time, padding_version, is_pre_release, prerelease_rank) VALUES (?, ?, '2026-09-24 01:02:03', ?, ?, ?)", id, version, padding, pre, rank).execute(&self.pool).await.unwrap();
    }

    async fn hit(&self, id: i64) -> Value {
        let p = self.store().current(id).await.unwrap().unwrap();
        json!({"id":id.to_string(),"search_schema_version":1,"origin":if p.source.is_none() {"local"} else {"upstream"},"has_scope":p.scope.is_some(),"scope":p.scope.unwrap_or_default(),"access":"public","package":{"name":p.name,"description":"indexed description","keywords":["example"]},"downloads":{"upstream":0,"local":0}})
    }

    async fn results(&self, hits: Vec<Value>, total: usize) {
        Mock::given(method("POST"))
            .and(path("/indexes/test/search"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"hits":hits,"estimatedTotalHits":total})),
            )
            .mount(&self.meili)
            .await;
    }

    async fn query(&self, params: &str, token: &str) -> reqwest::Response {
        Client::new()
            .get(format!(
                "{}/npm/-/v1/search?text=example{params}",
                self.base
            ))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
    }

    async fn job(&self, id: i64) {
        let mut tx = self.pool.begin().await.unwrap();
        enqueue(&mut tx, id).await.unwrap();
        tx.commit().await.unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[sqlx::test]
async fn public_search_filters_stale_private_hits_and_preserves_estimate(pool: MySqlPool) {
    let f = Fixture::new(pool).await;
    let private = f.package("@alice/private", "restricted").await;
    let public = f.package("example", "public").await;
    f.ready().await;
    f.results(
        vec![
            f.hit(private).await,
            json!({"id":"broken"}),
            f.hit(public).await,
        ],
        42,
    )
    .await;
    let mut previous = None;
    for token in ["", "invalid-token", "platform-admin", "alice"] {
        let response = f
            .query("&size=20&quality=1&popularity=1&maintenance=1", token)
            .await;
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["cache-control"], "private, no-store");
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["total"], 42);
        assert_eq!(body["totalRelation"], "estimated");
        assert_eq!(body["searchWindow"], 1000);
        assert_eq!(body["objects"].as_array().unwrap().len(), 1);
        let package = &body["objects"][0]["package"];
        assert_eq!(package["name"], "example");
        assert_eq!(package["version"], "1.0.0");
        assert_eq!(package["maintainers"], json!([]));
        assert_eq!(package["date"], "2026-09-24T01:02:03.000Z");
        assert_eq!(package.as_object().unwrap().len(), 6);
        assert_eq!(body["objects"][0].as_object().unwrap().len(), 1);
        if let Some(previous) = &previous {
            assert_eq!(&body, previous);
        }
        previous = Some(body);
    }
    for request in f
        .meili
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.method == Method::POST)
    {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["filter"], public_filter(&f.store().policy));
    }
}

#[sqlx::test]
async fn batch_display_selects_semver_and_rejects_dangling_latest(pool: MySqlPool) {
    let f = Fixture::new(pool).await;
    let id = f.package("example", "public").await;
    for (version, rank) in [
        ("2.9.0", 0),
        ("2.10.0-beta.2", 0),
        ("2.10.0-beta.11", 1),
        ("2.10.0-beta.11+z", 1),
    ] {
        f.version(id, version, rank).await;
    }
    let store = f.store();
    assert_eq!(
        store.display(&[id]).await.unwrap()[&id].version,
        "2.10.0-beta.11+z"
    );
    sqlx::query!(
        "INSERT INTO package_tags (package_id, tag, version) VALUES (?, 'latest', '1.0.0')",
        id
    )
    .execute(&f.pool)
    .await
    .unwrap();
    assert_eq!(store.display(&[id]).await.unwrap()[&id].version, "1.0.0");
    sqlx::query!(
        "UPDATE package_tags SET version = 'missing' WHERE package_id = ?",
        id
    )
    .execute(&f.pool)
    .await
    .unwrap();
    assert!(store.display(&[id]).await.unwrap().is_empty());
}

#[sqlx::test]
async fn search_window_and_malformed_backend_are_distinct_errors(pool: MySqlPool) {
    let f = Fixture::new(pool).await;
    assert_eq!(f.query("", "").await.status(), 503);
    f.ready().await;
    assert_eq!(f.query("&from=1000", "").await.status(), 400);
    Mock::given(method("POST"))
        .and(path("/indexes/test/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"hits":[]})))
        .mount(&f.meili)
        .await;
    assert_eq!(f.query("", "").await.status(), 503);
    f.meili.reset().await;
    f.ready().await;
    f.results(vec![], 0).await;
    assert_eq!(f.query("&from=999&size=250", "").await.status(), 200);
    let requests = f.meili.received_requests().await.unwrap();
    let query = requests.iter().find(|r| r.method == Method::POST).unwrap();
    let body: Value = serde_json::from_slice(&query.body).unwrap();
    assert_eq!(body["offset"], 999);
    assert_eq!(body["limit"], 1);
}

#[sqlx::test]
async fn queue_claims_are_bounded_and_confirm_only_claimed_jobs(pool: MySqlPool) {
    let f = Fixture::new(pool).await;
    f.ready().await;
    for id in 1..=3 {
        f.job(id).await;
    }
    let a = f.store();
    let b = f.store();
    let c = f.store();
    let (a, b, c) = tokio::join!(a.claim(2), b.claim(2), c.claim(2));
    let batches: Vec<_> = [a.unwrap(), b.unwrap(), c.unwrap()]
        .into_iter()
        .flatten()
        .collect();
    assert_eq!(batches.len(), 2);
    let batch = &batches[0];
    f.job(batch.package_id).await;
    f.store().submitted(batch.id, 20).await.unwrap();
    assert!(f.store().claim(2).await.unwrap().is_none());
    f.store().finish(batch.id).await.unwrap();
    let left = sqlx::query!(
        "SELECT COUNT(*) AS count FROM search_jobs WHERE package_id = ?",
        batch.package_id
    )
    .fetch_one(&f.pool)
    .await
    .unwrap()
    .count;
    assert_eq!(left, 1);
    let new = f.store().claim(2).await.unwrap().unwrap();
    assert_ne!(new.id, batch.id);
    f.store().retry(new.id, "failed").await.unwrap();
    assert_ne!(
        f.store().claim(2).await.unwrap().unwrap().package_id,
        new.package_id
    );
}

#[sqlx::test]
async fn restricted_submission_never_reads_private_manifest_and_poll_releases_slot(
    pool: MySqlPool,
) {
    let f = Fixture::new(pool).await;
    let id = f.package("@alice/private", "restricted").await;
    sqlx::query!("UPDATE packages SET full_dist_id = NULL WHERE id = ?", id)
        .execute(&f.pool)
        .await
        .unwrap();
    f.ready().await;
    f.job(id).await;
    Mock::given(method("DELETE"))
        .and(path(format!("/indexes/test/documents/{id}")))
        .respond_with(ResponseTemplate::new(202).set_body_json(json!({"taskUid":7})))
        .expect(1)
        .mount(&f.meili)
        .await;
    assert!(submit_once(&*f.state.repo, f.index()).await.unwrap());
    let batches = f.store().batches(0).await.unwrap();
    assert_eq!(batches[0].task_uid, Some(7));
    f.job(id).await;
    Mock::given(method("GET"))
        .and(path("/tasks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results":[],"next":null})))
        .mount(&f.meili)
        .await;
    Mock::given(method("GET"))
        .and(path("/tasks/7"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({"code":"task_not_found"})))
        .mount(&f.meili)
        .await;
    poll_once(&*f.state.repo, f.index()).await.unwrap();
    assert!(f.store().batches(0).await.unwrap().is_empty());
    assert_eq!(
        sqlx::query!("SELECT COUNT(*) AS count FROM search_jobs")
            .fetch_one(&f.pool)
            .await
            .unwrap()
            .count,
        1
    );
}

#[sqlx::test]
async fn ordinary_404_does_not_confirm_and_failed_tasks_retry(pool: MySqlPool) {
    let f = Fixture::new(pool).await;
    f.ready().await;
    f.job(42).await;
    let batch = f.store().claim(2).await.unwrap().unwrap();
    f.store().submitted(batch.id, 7).await.unwrap();
    Mock::given(method("GET"))
        .and(path("/tasks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results":[],"next":null})))
        .mount(&f.meili)
        .await;
    Mock::given(method("GET"))
        .and(path("/tasks/7"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({"code":"unknown"})))
        .mount(&f.meili)
        .await;
    poll_once(&*f.state.repo, f.index()).await.unwrap();
    assert_eq!(f.store().batches(0).await.unwrap().len(), 1);
    f.meili.reset().await;
    Mock::given(method("GET"))
        .and(path("/tasks"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"results":[{"uid":7,"status":"failed"}],"next":null})),
        )
        .mount(&f.meili)
        .await;
    poll_once(&*f.state.repo, f.index()).await.unwrap();
    assert!(f.store().batches(0).await.unwrap().is_empty());
    let job = sqlx::query!("SELECT attempts, last_error FROM search_jobs")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(job.attempts, 1);
    assert_eq!(job.last_error.as_deref(), Some("failed"));
}

#[sqlx::test]
async fn uncertain_submission_blocks_reset_without_losing_jobs(pool: MySqlPool) {
    let f = Fixture::new(pool).await;
    f.ready().await;
    f.job(42).await;
    Mock::given(method("DELETE"))
        .and(path("/indexes/test/documents/42"))
        .respond_with(
            ResponseTemplate::new(202)
                .set_body_json(json!({"taskUid":7}))
                .set_delay(std::time::Duration::from_secs(2)),
        )
        .mount(&f.meili)
        .await;
    assert!(submit_once(&*f.state.repo, f.index()).await.unwrap());
    assert!(f.store().batches(0).await.unwrap().is_empty());
    assert!(
        reindex_all(&*f.state.repo, f.index(), false)
            .await
            .unwrap_err()
            .to_string()
            .contains("uncertain HTTP")
    );
    let state = f.store().state().await.unwrap();
    assert_eq!(state.ready, 0);
    assert_eq!(state.paused, 1);
    assert_eq!(
        sqlx::query!("SELECT COUNT(*) AS count FROM search_jobs")
            .fetch_one(&f.pool)
            .await
            .unwrap()
            .count,
        1
    );
}

#[test]
fn strict_public_hit_contract_and_empty_scope_filter() {
    let policy = proxide::namespace::NamespacePolicy::default();
    assert_eq!(
        public_filter(&policy),
        "search_schema_version = 1 AND access = public AND origin = upstream"
    );
    let hit = json!({"id":"1","search_schema_version":1,"origin":"upstream","has_scope":false,"scope":"","access":"public","package":{"name":"example"},"downloads":{"upstream":0,"local":0}});
    assert!(parse_hit(hit.clone(), &policy).is_ok());
    for field in ["id", "access", "search_schema_version", "origin"] {
        let mut malformed = hit.clone();
        malformed.as_object_mut().unwrap().remove(field);
        assert!(parse_hit(malformed, &policy).is_err());
    }
    let mut invalid = hit;
    invalid["id"] = json!("01");
    assert!(parse_hit(invalid, &policy).is_err());
}

#[sqlx::test]
async fn polling_follows_remote_pages_and_local_batch_pages(pool: MySqlPool) {
    let f = Fixture::new(pool).await;
    f.ready().await;
    for id in 1..=102 {
        f.job(id).await;
        let batch = f.store().claim(200).await.unwrap().unwrap();
        f.store().submitted(batch.id, id as u64).await.unwrap();
    }
    Mock::given(method("GET"))
        .and(path("/tasks"))
        .and(query_param("from", "1"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"results":[{"uid":1,"status":"succeeded"}],"next":null})),
        )
        .with_priority(1)
        .mount(&f.meili)
        .await;
    let first: Vec<Value> = (2..=102)
        .map(|id| json!({"uid":id,"status":"succeeded"}))
        .collect();
    Mock::given(method("GET"))
        .and(path("/tasks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results":first,"next":1})))
        .with_priority(2)
        .mount(&f.meili)
        .await;
    poll_once(&*f.state.repo, f.index()).await.unwrap();
    assert!(f.store().batches(0).await.unwrap().is_empty());
    assert_eq!(f.store().remaining(i64::MAX).await.unwrap().0, 0);
}

#[sqlx::test]
async fn rebuild_cancellation_failure_keeps_queries_unavailable(pool: MySqlPool) {
    let f = Fixture::new(pool).await;
    f.ready().await;
    f.job(42).await;
    let old = sqlx::query!("SELECT id FROM search_jobs")
        .fetch_one(&f.pool)
        .await
        .unwrap()
        .id;
    Mock::given(method("POST"))
        .and(path("/tasks/cancel"))
        .respond_with(ResponseTemplate::new(202).set_body_json(json!({"taskUid":1})))
        .mount(&f.meili)
        .await;
    Mock::given(method("GET"))
        .and(path("/tasks/1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"uid":1,"status":"failed"})))
        .mount(&f.meili)
        .await;
    assert!(reindex_all(&*f.state.repo, f.index(), false).await.is_err());
    assert_eq!(f.query("", "").await.status(), 503);
    f.job(42).await;
    assert!(
        sqlx::query!("SELECT id FROM search_jobs")
            .fetch_one(&f.pool)
            .await
            .unwrap()
            .id
            > old
    );
    assert!(
        f.meili
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|r| r.method != Method::DELETE)
    );
}

#[sqlx::test]
async fn enqueue_changes_is_atomic_and_deletion_is_source_guarded(pool: MySqlPool) {
    let f = Fixture::new(pool).await;
    let local = f.package("@alice/local", "public").await;
    let upstream = f.package("example", "public").await;
    f.state
        .repo
        .enqueue_changes(
            None,
            "1",
            &[("example".into(), true), ("@alice/local".into(), true)],
        )
        .await
        .unwrap();
    assert_eq!(f.state.repo.get_cursor().await.unwrap().unwrap().since, "1");
    assert!(
        f.state
            .repo
            .enqueue_changes(Some("wrong"), "2", &[("other".into(), false)])
            .await
            .is_err()
    );
    assert_eq!(
        sqlx::query!("SELECT COUNT(*) AS count FROM sync_tasks")
            .fetch_one(&f.pool)
            .await
            .unwrap()
            .count,
        1
    );
    let mut claim = f.state.repo.claim_sync_task().await.unwrap().unwrap();
    assert_eq!(claim.task.source, "poller-delete");
    let pkg = f
        .state
        .repo
        .get_package_by_name("example")
        .await
        .unwrap()
        .unwrap();
    f.state
        .repo
        .commit_upstream_delete(&mut claim, "npm", Some(&pkg))
        .await
        .unwrap();
    assert!(f.store().current(upstream).await.unwrap().is_none());
    assert!(f.store().current(local).await.unwrap().is_some());
    assert_eq!(
        sqlx::query!("SELECT package_id FROM search_jobs")
            .fetch_one(&f.pool)
            .await
            .unwrap()
            .package_id,
        upstream
    );
    claim.release().await.unwrap();
}

#[sqlx::test]
async fn newer_upstream_event_prevents_late_delete(pool: MySqlPool) {
    let f = Fixture::new(pool).await;
    let id = f.package("example", "public").await;
    f.state
        .repo
        .enqueue_changes(None, "1", &[("example".into(), true)])
        .await
        .unwrap();
    let mut claim = f.state.repo.claim_sync_task().await.unwrap().unwrap();
    let pkg = f
        .state
        .repo
        .get_package_by_name("example")
        .await
        .unwrap()
        .unwrap();
    f.state
        .repo
        .enqueue_changes(Some("1"), "2", &[("example".into(), false)])
        .await
        .unwrap();
    f.state
        .repo
        .commit_upstream_delete(&mut claim, "npm", Some(&pkg))
        .await
        .unwrap();
    assert!(f.store().current(id).await.unwrap().is_some());
    claim.release().await.unwrap();
}

async fn npm(dir: &std::path::Path, args: Vec<String>) -> std::process::Output {
    let dir = dir.to_owned();
    tokio::task::spawn_blocking(move || {
        std::process::Command::new("timeout")
            .args(["45s", "vp", "env", "exec", "npm"])
            .args(args)
            .current_dir(&dir)
            .env("NPM_CONFIG_USERCONFIG", dir.join(".npmrc"))
            .env("NPM_CONFIG_GLOBALCONFIG", dir.join("global.npmrc"))
            .env("NPM_CONFIG_CACHE", dir.join("cache"))
            .env("NPM_CONFIG_UPDATE_NOTIFIER", "false")
            .output()
            .unwrap()
    })
    .await
    .unwrap()
}

#[sqlx::test]
#[ignore = "requires local Meilisearch and vp with npm 10.9.7"]
async fn real_meilisearch_rebuild_and_npm_search_contract(pool: MySqlPool) {
    let mut f = Fixture::new(pool).await;
    let upstream = f.package("example", "public").await;
    let local = f.package("@alice/example", "public").await;
    let private = f.package("@alice/private", "restricted").await;
    let mut config = f.state.config.search.clone();
    config.meili_url = "http://localhost:7700".into();
    config.meili_key = "proxide".into();
    config.index_name = format!("proxide-search-test-{}", uuid::Uuid::new_v4());
    config.rebuild_timeout_secs = 30;
    let index = Arc::new(SearchIndex::new(&config).await.unwrap().unwrap());
    f.state.search = Some(index.clone());
    f.server.abort();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    f.base = format!("http://{}", listener.local_addr().unwrap());
    let router = proxide::routes::build_router(f.state.clone());
    f.server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    reindex_all(&*f.state.repo, &index, false).await.unwrap();
    let response = f.query("", "").await;
    assert_eq!(
        response.status(),
        200,
        "{}",
        response.text().await.unwrap_or_default()
    );
    let result: Value = f.query("", "").await.json().await.unwrap();
    assert_eq!(result["objects"].as_array().unwrap().len(), 2);
    let response = Client::new()
        .get(format!(
            "http://localhost:7700/indexes/{}/documents/{}",
            config.index_name, private
        ))
        .bearer_auth("proxide")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 404);
    let version = npm(&f.dir, vec!["--version".into()]).await;
    assert_eq!(String::from_utf8_lossy(&version.stdout).trim(), "10.9.7");
    for args in [
        vec![],
        vec!["--json"],
        vec!["--parseable"],
        vec!["--searchlimit=1"],
    ] {
        let mut command = vec![
            "search".into(),
            "example".into(),
            format!("--registry={}/npm/", f.base),
        ];
        command.extend(args.into_iter().map(str::to_string));
        let result = npm(&f.dir, command).await;
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(String::from_utf8_lossy(&result.stdout).contains("example"));
    }
    Mock::given(method("GET")).and(path("/-/v1/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "objects":[{"package":{"name":"mock-example","version":"1.0.0","maintainers":[{"username":"alice"}]}}]
        }))).mount(&f.meili).await;
    for mode in ["--json", "--parseable", "--searchlimit=1"] {
        let output = npm(
            &f.dir,
            vec![
                "search".into(),
                "example".into(),
                mode.into(),
                format!("--registry={}/", f.meili.uri()),
            ],
        )
        .await;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("mock-example"));
    }
    sqlx::query!(
        "UPDATE packages SET access = 'restricted' WHERE id = ?",
        local
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let result: Value = f.query("", "").await.json().await.unwrap();
    assert_eq!(result["objects"].as_array().unwrap().len(), 1);
    assert_eq!(result["total"], 2);
    f.job(local).await;
    submit_once(&*f.state.repo, &index).await.unwrap();
    for _ in 0..20 {
        poll_once(&*f.state.repo, &index).await.unwrap();
        if f.store().batches(0).await.unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    reindex_all(&*f.state.repo, &index, false).await.unwrap();
    let result: Value = f.query("", "").await.json().await.unwrap();
    assert_eq!(result["objects"].as_array().unwrap().len(), 1);
    assert_eq!(result["objects"][0]["package"]["name"], "example");
    assert!(f.store().current(upstream).await.unwrap().is_some());
    let deleted = Client::new()
        .delete(format!(
            "http://localhost:7700/indexes/{}",
            config.index_name
        ))
        .bearer_auth("proxide")
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), 202);
}

#[sqlx::test]
async fn reconciliation_repairs_stale_and_orphan_documents_without_revision_changes(
    pool: MySqlPool,
) {
    let f = Fixture::new(pool).await;
    let public = f.package("example", "public").await;
    let private = f.package("@alice/private", "restricted").await;
    sqlx::query!(
        "UPDATE packages SET full_dist_id = NULL WHERE id = ?",
        private
    )
    .execute(&f.pool)
    .await
    .unwrap();
    f.ready().await;
    Mock::given(method("GET"))
        .and(path(format!("/indexes/test/documents/{public}")))
        .respond_with(
            ResponseTemplate::new(404).set_body_json(json!({"code":"document_not_found"})),
        )
        .mount(&f.meili)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/indexes/test/documents/{private}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id":private.to_string()})))
        .mount(&f.meili)
        .await;
    Mock::given(method("GET"))
        .and(path("/indexes/test/documents"))
        .and(query_param("offset", "0"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"results":[{"id":"999999"}]})),
        )
        .mount(&f.meili)
        .await;
    Mock::given(method("GET"))
        .and(path("/indexes/test/documents"))
        .and(query_param("offset", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results":[]})))
        .mount(&f.meili)
        .await;
    proxide::search::worker::reconcile_once(&*f.state.repo, f.index())
        .await
        .unwrap();
    proxide::search::worker::reconcile_once(&*f.state.repo, f.index())
        .await
        .unwrap();
    let jobs = sqlx::query!("SELECT package_id FROM search_jobs ORDER BY package_id")
        .fetch_all(&f.pool)
        .await
        .unwrap();
    assert_eq!(
        jobs.into_iter().map(|j| j.package_id).collect::<Vec<_>>(),
        [public, private, 999999]
    );
    assert_eq!(
        sqlx::query!("SELECT CAST(SUM(revision) AS SIGNED) AS `sum!: i64` FROM packages")
            .fetch_one(&f.pool)
            .await
            .unwrap()
            .sum,
        2
    );
    assert!(
        f.meili
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|r| r.method == Method::GET)
    );
}

#[sqlx::test]
async fn namespace_disable_enqueues_and_hides_current_hits(pool: MySqlPool) {
    let f = Fixture::new(pool).await;
    let id = f.package("@alice/example", "public").await;
    assert_eq!(f.store().display(&[id]).await.unwrap().len(), 1);
    sqlx::query!("UPDATE namespaces SET disabled = TRUE WHERE name = 'alice'")
        .execute(&f.pool)
        .await
        .unwrap();
    assert!(f.store().display(&[id]).await.unwrap().is_empty());
    assert_eq!(
        sqlx::query!("SELECT package_id FROM search_jobs")
            .fetch_one(&f.pool)
            .await
            .unwrap()
            .package_id,
        id
    );
}

#[sqlx::test]
async fn rebuild_boundary_waits_for_earlier_failures_but_not_later_jobs(pool: MySqlPool) {
    let f = Fixture::new(pool).await;
    f.ready().await;
    f.job(1).await;
    f.job(2).await;
    let bound = sqlx::query!("SELECT MAX(id) AS id FROM search_jobs")
        .fetch_one(&f.pool)
        .await
        .unwrap()
        .id
        .unwrap();
    let first = f.store().claim(2).await.unwrap().unwrap();
    let last = f.store().claim(2).await.unwrap().unwrap();
    f.job(3).await;
    f.store()
        .retry(first.id, "temporary failure")
        .await
        .unwrap();
    f.store().finish(last.id).await.unwrap();
    assert_eq!(f.store().remaining(bound).await.unwrap(), (1, 1));
    sqlx::query!(
        "UPDATE search_jobs SET available_at = NOW() WHERE id <= ?",
        bound
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let retry = f.store().claim(2).await.unwrap().unwrap();
    assert_eq!(retry.package_id, first.package_id);
    f.store().finish(retry.id).await.unwrap();
    assert_eq!(f.store().remaining(bound).await.unwrap(), (0, 0));
    assert_eq!(f.store().remaining(i64::MAX).await.unwrap().0, 1);
}
