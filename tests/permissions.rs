use base64::Engine;
use proxide::authorization::{Administrator, PermissionMutation};
use proxide::config::Config;
use proxide::middleware::auth::hash_token;
use proxide::state::AppState;
use reqwest::{Client, Method, Response, StatusCode};
use serde_json::{Value, json};
use sqlx::{ConnectOptions, MySqlPool};
use std::path::PathBuf;
use wiremock::MockServer;

struct Fixture {
    state: AppState,
    client: Client,
    base: String,
    server: tokio::task::JoinHandle<()>,
    dir: PathBuf,
    upstream: MockServer,
}

impl Fixture {
    async fn new(pool: MySqlPool) -> Self {
        let dir =
            std::env::temp_dir().join(format!("proxide-permissions-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("objects")).unwrap();
        let upstream = MockServer::start().await;
        let uri = pool.connect_options().to_url_lossy().to_string();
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
upstreamRegistry = {upstream:?}
pollerEnabled = false
[auth]
allowScopes = ["acme", "alice", "bob", "uninitialized", "unscoped"]
admins = ["platform-admin"]
[cdn]
unpackedDir = {unpacked:?}
"#,
            tarballs = dir.join("tarballs").to_string_lossy(),
            objects = dir.join("objects").to_string_lossy(),
            unpacked = dir.join("unpacked").to_string_lossy(),
            upstream = upstream.uri()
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
            client: Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            base,
            server,
            dir,
            upstream,
        }
    }

    async fn request(&self, method: Method, path: &str, token: &str, body: Value) -> Response {
        let path = regex::Regex::new(r"/(@[^/]+)/")
            .unwrap()
            .replace_all(path, "/$1%2F");
        let mut request = self.client.request(method, format!("{}{path}", self.base));
        if !token.is_empty() {
            request = request.bearer_auth(token);
        }
        request.json(&body).send().await.unwrap()
    }

    async fn login(&self, name: &str) -> String {
        let response = self
            .request(
                Method::PUT,
                &format!("/npm/-/user/org.couchdb.user:{name}"),
                "",
                json!({"name":name,"password":"password123"}),
            )
            .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        response.json::<Value>().await.unwrap()["token"]
            .as_str()
            .unwrap()
            .to_string()
    }

    async fn user_id(&self, name: &str) -> i64 {
        self.state
            .repo
            .get_user_by_name(name)
            .await
            .unwrap()
            .unwrap()
            .id
    }

    async fn org(&self, owner: &str) -> i64 {
        self.state
            .repo
            .create_org_with_owner("acme", self.user_id(owner).await, "developers")
            .await
            .unwrap()
    }

    async fn add_member(&self, org_id: i64, user: &str, role: &str) {
        self.state
            .repo
            .apply_permission_mutation(
                &Administrator::Operator,
                PermissionMutation::SetMember {
                    org_id,
                    user_id: self.user_id(user).await,
                    role: Some(role.into()),
                },
            )
            .await
            .unwrap();
    }

    async fn publish(
        &self,
        token: &str,
        name: &str,
        version: &str,
        access: Option<&str>,
    ) -> Response {
        let bytes = tarball(name, version);
        let filename = format!("{}-{version}.tgz", name.rsplit('/').next().unwrap());
        let mut payload = json!({
            "name": name,
            "dist-tags": {"latest": version},
            "versions": {version: {"name":name,"version":version,"dist":{}}},
            "_attachments": {filename: {"data": base64::engine::general_purpose::STANDARD.encode(&bytes),"length":bytes.len()}}
        });
        if let Some(access) = access {
            payload["access"] = json!(access);
        }
        self.client
            .put(format!("{}/npm/{name}", self.base))
            .bearer_auth(token)
            .header("npm-command", "publish")
            .json(&payload)
            .send()
            .await
            .unwrap()
    }

    async fn expect(
        &self,
        method: Method,
        path: &str,
        token: &str,
        body: Value,
        status: u16,
    ) -> Value {
        let response = self.request(method, path, token, body).await;
        let actual = response.status().as_u16();
        let text = response.text().await.unwrap();
        assert_eq!(actual, status, "{path}: {text}");
        serde_json::from_str(&text).unwrap_or(Value::Null)
    }

    async fn read_paths(&self, token: &str, name: &str, status: u16) {
        let short = name.rsplit('/').next().unwrap();
        for path in [
            format!("/npm/{name}"),
            format!("/npm/{name}/1.0.0"),
            format!("/npm/{name}/-/{short}-1.0.0.tgz"),
            format!("/npm/-/package/{name}/dist-tags"),
            format!("/fast/full/{name}"),
            format!("/fast/versions/{name}"),
            format!("/fast/resolve/{name}"),
            format!("/jsdelivr/npm/{name}@1.0.0/index.js"),
            format!("/jsdelivr/api/npm/{name}@1.0.0"),
            format!("/api/downloads/point/last-day/{name}"),
            format!("/api/downloads/range/last-day/{name}"),
        ] {
            let response = self.request(Method::GET, &path, token, Value::Null).await;
            assert_eq!(
                response.status().as_u16(),
                status,
                "{path}: {}",
                response.text().await.unwrap()
            );
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn tarball(name: &str, version: &str) -> Vec<u8> {
    let gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut tar = tar::Builder::new(gzip);
    for (path, data) in [
        (
            "package/package.json",
            serde_json::to_vec(&json!({"name":name,"version":version})).unwrap(),
        ),
        ("package/index.js", b"module.exports = 42;\n".to_vec()),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(&mut header, path, data.as_slice()).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

#[sqlx::test]
async fn namespace_partition_prevents_local_proxying_and_upstream_writes(pool: MySqlPool) {
    let f = Fixture::new(pool).await;
    let admin = f.login("platform-admin").await;
    for name in ["unscoped", "@outside/a", "@uninitialized/a"] {
        assert_eq!(
            f.publish(&admin, name, "1.0.0", None).await.status(),
            StatusCode::FORBIDDEN
        );
    }
    f.read_paths("", "@uninitialized/a", 404).await;
    f.expect(
        Method::PUT,
        "/npm/-/package/@uninitialized/a/syncs",
        "",
        json!({}),
        403,
    )
    .await;
    assert!(
        f.state
            .repo
            .enqueue_sync_task("@uninitialized/a", "test")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        f.state
            .repo
            .bulk_enqueue_sync_tasks(&["lodash".into(), "@acme/a".into()], "test")
            .await
            .unwrap(),
        1
    );
    assert!(f.upstream.received_requests().await.unwrap().is_empty());
    assert!(
        f.state
            .repo
            .get_namespace("uninitialized")
            .await
            .unwrap()
            .is_none()
    );
}

#[sqlx::test]
async fn team_membership_and_grants_control_all_content_reads(pool: MySqlPool) {
    let f = Fixture::new(pool).await;
    let owner = f.login("owner").await;
    let developer = f.login("developer").await;
    let platform = f.login("platform-admin").await;
    let org = f.org("owner").await;
    f.add_member(org, "developer", "developer").await;
    assert_eq!(
        f.publish(&developer, "@acme/a", "1.0.0", None)
            .await
            .status(),
        StatusCode::OK
    );
    f.read_paths(&developer, "@acme/a", 200).await;
    f.read_paths(&platform, "@acme/a", 404).await;
    f.expect(
        Method::DELETE,
        "/npm/-/team/acme/developers/user",
        &owner,
        json!({"user":"developer"}),
        204,
    )
    .await;
    f.add_member(org, "developer", "admin").await;
    f.read_paths(&developer, "@acme/a", 404).await;
    f.expect(
        Method::GET,
        "/npm/-/org/acme/package",
        &developer,
        Value::Null,
        200,
    )
    .await;
    f.expect(
        Method::PUT,
        "/npm/-/team/acme/developers/user",
        &owner,
        json!({"user":"developer"}),
        201,
    )
    .await;
    f.read_paths(&developer, "@acme/a", 200).await;
    f.expect(
        Method::DELETE,
        "/npm/-/team/acme/developers",
        &owner,
        Value::Null,
        400,
    )
    .await;
    f.expect(
        Method::DELETE,
        "/npm/-/org/acme/user",
        &owner,
        json!({"user":"developer"}),
        204,
    )
    .await;
    f.read_paths(&developer, "@acme/a", 404).await;
    assert_eq!(
        f.publish(&developer, "@acme/a", "1.0.0", None)
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        f.publish(&developer, "@acme/a", "1.0.1", None)
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    assert!(f.upstream.received_requests().await.unwrap().is_empty());
}

#[sqlx::test]
async fn team_union_access_management_and_readonly_tokens(pool: MySqlPool) {
    let f = Fixture::new(pool).await;
    let owner = f.login("owner").await;
    let dev = f.login("developer").await;
    let org = f.org("owner").await;
    f.add_member(org, "developer", "developer").await;
    assert_eq!(
        f.publish(&dev, "@acme/a", "1.0.0", None).await.status(),
        StatusCode::OK
    );
    f.expect(
        Method::PUT,
        "/npm/-/org/acme/team",
        &owner,
        json!({"name":"readers"}),
        201,
    )
    .await;
    f.expect(
        Method::PUT,
        "/npm/-/team/acme/readers/user",
        &owner,
        json!({"user":"developer"}),
        201,
    )
    .await;
    f.expect(
        Method::PUT,
        "/npm/-/team/acme/readers/package",
        &dev,
        json!({"package":"@acme/a","permissions":"read-only"}),
        200,
    )
    .await;
    f.expect(
        Method::DELETE,
        "/npm/-/team/acme/developers/package",
        &dev,
        json!({"package":"@acme/a"}),
        204,
    )
    .await;
    f.read_paths(&dev, "@acme/a", 200).await;
    assert_eq!(
        f.publish(&dev, "@acme/a", "1.0.1", None).await.status(),
        StatusCode::FORBIDDEN
    );
    f.read_paths(&owner, "@acme/a", 404).await;
    f.expect(
        Method::PUT,
        "/npm/-/team/acme/developers/package",
        &owner,
        json!({"package":"@acme/a","permissions":"read-write"}),
        200,
    )
    .await;
    f.expect(
        Method::POST,
        "/npm/-/package/@acme/a/access",
        &dev,
        json!({"access":"public"}),
        200,
    )
    .await;
    let response = f
        .request(
            Method::GET,
            "/jsdelivr/npm/@acme/a@1.0.0/index.js",
            "",
            Value::Null,
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "private, no-store");
    f.expect(
        Method::POST,
        "/npm/-/package/@acme/a/access",
        &dev,
        json!({"access":"restricted"}),
        200,
    )
    .await;
    let readonly = f
        .expect(
            Method::POST,
            "/npm/-/npm/v1/tokens",
            &dev,
            json!({"password":"password123","readonly":true}),
            200,
        )
        .await;
    let readonly = readonly["token"].as_str().unwrap();
    for path in [
        "/npm/-/whoami",
        "/npm/-/npm/v1/user",
        "/npm/-/npm/v1/tokens",
        "/npm/-/org/acme/user",
        "/npm/-/org/acme/team",
        "/npm/-/team/acme/developers/user",
        "/npm/-/team/acme/developers/package",
        "/npm/-/org/acme/package",
    ] {
        f.expect(Method::GET, path, readonly, Value::Null, 200)
            .await;
    }
    f.read_paths(readonly, "@acme/a", 200).await;
    f.expect(
        Method::POST,
        "/npm/-/package/@acme/a/access",
        readonly,
        json!({"access":"public"}),
        403,
    )
    .await;
    f.expect(
        Method::PUT,
        "/npm/-/org/acme/user",
        &dev,
        json!({"user":"owner","role":"developer"}),
        403,
    )
    .await;
}

#[sqlx::test]
async fn access_management_hides_unreadable_packages(pool: MySqlPool) {
    let f = Fixture::new(pool).await;
    let owner = f.login("owner").await;
    let member = f.login("member").await;
    let alice = f.login("alice").await;
    let org = f.org("owner").await;
    f.add_member(org, "member", "developer").await;
    f.state
        .repo
        .bind_user_namespace("alice", f.user_id("alice").await)
        .await
        .unwrap();
    for (token, name) in [(&owner, "@acme/hidden"), (&alice, "@alice/hidden")] {
        assert_eq!(
            f.publish(token, name, "1.0.0", None).await.status(),
            StatusCode::OK
        );
    }
    f.expect(
        Method::DELETE,
        "/npm/-/team/acme/developers/package",
        &owner,
        json!({"package":"@acme/hidden"}),
        204,
    )
    .await;

    for name in [
        "@acme/hidden",
        "@acme/absent",
        "@alice/hidden",
        "@alice/absent",
    ] {
        let expected = json!({"error":format!("[NOT_FOUND] {name} not found")});
        let response = f
            .expect(
                Method::POST,
                &format!("/npm/-/package/{name}/access"),
                &member,
                json!({"access":"public"}),
                404,
            )
            .await;
        assert_eq!(response, expected);
        for method in [Method::PUT, Method::DELETE] {
            let response = f
                .expect(
                    method.clone(),
                    "/npm/-/team/acme/developers/package",
                    &member,
                    json!({"package":name,"permissions":"write"}),
                    404,
                )
                .await;
            assert_eq!(response, expected);
            let response = f
                .expect(
                    method,
                    &format!("/npm/-/package/{name}/collaborators/member"),
                    &member,
                    json!({"permission":"write"}),
                    404,
                )
                .await;
            assert_eq!(response, expected);
        }
    }

    for (token, status) in [(&member, 404), (&owner, 200)] {
        f.expect(Method::GET, "/npm/@acme/hidden", token, Value::Null, 404)
            .await;
        f.expect(
            Method::POST,
            "/npm/-/package/@acme/hidden/access",
            token,
            json!({"access":"restricted"}),
            status,
        )
        .await;
    }
    f.expect(
        Method::PUT,
        "/npm/-/team/acme/developers/package",
        &owner,
        json!({"package":"@acme/hidden","permissions":"read"}),
        200,
    )
    .await;
    f.expect(Method::GET, "/npm/@acme/hidden", &member, Value::Null, 200)
        .await;
    f.expect(
        Method::POST,
        "/npm/-/package/@acme/hidden/access",
        &member,
        json!({"access":"public"}),
        403,
    )
    .await;
    for method in [Method::PUT, Method::DELETE] {
        f.expect(
            method,
            "/npm/-/team/acme/developers/package",
            &member,
            json!({"package":"@acme/hidden","permissions":"write"}),
            403,
        )
        .await;
    }
}

#[sqlx::test]
async fn personal_collaborators_do_not_own_the_namespace(pool: MySqlPool) {
    let f = Fixture::new(pool.clone()).await;
    let alice = f.login("alice").await;
    let bob = f.login("bob").await;
    f.state
        .repo
        .bind_user_namespace("alice", f.user_id("alice").await)
        .await
        .unwrap();
    assert_eq!(
        f.publish(&bob, "@alice/a", "1.0.0", None).await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        f.publish(&alice, "@alice/a", "1.0.0", None).await.status(),
        StatusCode::OK
    );
    let response = f
        .request(
            Method::PUT,
            "/npm/-/package/@alice/a/collaborators/bob",
            &alice,
            json!({"permission":"read"}),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let request_id = response.headers()["x-request-id"].to_str().unwrap();
    let event = sqlx::query!(
        "SELECT action, target FROM audit_events WHERE request_id = ?",
        request_id
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(event.action, "grant_user");
    assert_eq!(event.target, "@alice/a");
    f.read_paths(&bob, "@alice/a", 200).await;
    assert_eq!(
        f.publish(&bob, "@alice/a", "1.0.1", None).await.status(),
        StatusCode::FORBIDDEN
    );
    f.expect(
        Method::PUT,
        "/npm/-/package/@alice/a/collaborators/bob",
        &alice,
        json!({"permission":"write"}),
        200,
    )
    .await;
    assert_eq!(
        f.publish(&bob, "@alice/a", "1.0.1", None).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        f.publish(&bob, "@alice/new", "1.0.0", None).await.status(),
        StatusCode::FORBIDDEN
    );
    f.expect(
        Method::DELETE,
        "/npm/-/package/@alice/a/collaborators/alice",
        &bob,
        Value::Null,
        204,
    )
    .await;
    f.read_paths(&alice, "@alice/a", 404).await;
    f.expect(
        Method::DELETE,
        "/npm/-/package/@alice/a/collaborators/bob",
        &bob,
        Value::Null,
        409,
    )
    .await;
    let key = hash_token("scoped-token");
    f.state
        .repo
        .create_token(
            &key,
            "scoped",
            f.user_id("bob").await,
            false,
            Some("[\"acme\"]"),
            None,
            None,
        )
        .await
        .unwrap();
    f.read_paths("scoped-token", "@alice/a", 404).await;
    let expired_key = hash_token("expired-token");
    f.state
        .repo
        .create_token(
            &expired_key,
            "expired",
            f.user_id("bob").await,
            false,
            None,
            None,
            Some(chrono::Utc::now().naive_utc() - chrono::Duration::seconds(1)),
        )
        .await
        .unwrap();
    f.read_paths("expired-token", "@alice/a", 404).await;
    f.expect(
        Method::POST,
        "/npm/-/npm/v1/tokens",
        &bob,
        json!({"password":"password123","cidr_whitelist":["127.0.0.0/8"]}),
        400,
    )
    .await;
}

#[sqlx::test]
async fn prepared_mutation_rechecks_membership_under_namespace_lock(pool: MySqlPool) {
    let f = Fixture::new(pool.clone()).await;
    f.login("owner").await;
    let dev = f.login("developer").await;
    let org = f.org("owner").await;
    f.add_member(org, "developer", "developer").await;
    assert_eq!(
        f.publish(&dev, "@acme/a", "1.0.0", None).await.status(),
        StatusCode::OK
    );
    let pkg = f
        .state
        .repo
        .get_package_by_name("@acme/a")
        .await
        .unwrap()
        .unwrap();
    let full = f
        .state
        .repo
        .get_content(pkg.full_dist_id.unwrap())
        .await
        .unwrap()
        .0;
    let abbrev = f
        .state
        .repo
        .get_content(pkg.abbreviated_dist_id.unwrap())
        .await
        .unwrap()
        .0;
    let token = f
        .state
        .repo
        .find_token_by_key(&hash_token(&dev))
        .await
        .unwrap()
        .unwrap();
    let params = proxide::repository::LocalManifestCommitParams {
        actor: proxide::authorization::Actor {
            user_id: token.user_id,
            token_id: token.id,
            request_id: "concurrent-revoke".into(),
        },
        expected_revision: pkg.revision,
        package_id: pkg.id,
        expected_full_dist_id: pkg.full_dist_id,
        tags: [("latest".into(), "1.0.0".into())].into_iter().collect(),
        maintainers: None,
        delete_version_id: None,
        abbrev_manifest: f.state.repo.prepare_json_dist(abbrev).await.unwrap(),
        full_manifest: f.state.repo.prepare_json_dist(full).await.unwrap(),
    };
    let mut revoke = pool.begin().await.unwrap();
    sqlx::query!(
        "SELECT id FROM namespaces WHERE id = ? FOR UPDATE",
        pkg.namespace_id
    )
    .fetch_one(&mut *revoke)
    .await
    .unwrap();
    let repo = f.state.repo.clone();
    let pending = tokio::spawn(async move { repo.commit_local_manifest(params).await });
    tokio::task::yield_now().await;
    sqlx::query!(
        "DELETE FROM org_members WHERE org_id = ? AND user_id = ?",
        org,
        token.user_id
    )
    .execute(&mut *revoke)
    .await
    .unwrap();
    revoke.commit().await.unwrap();
    assert!(pending.await.unwrap().is_err());
    f.read_paths(&dev, "@acme/a", 404).await;
    let after = f
        .state
        .repo
        .get_package_by_name("@acme/a")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.revision, pkg.revision);
    let user_id = f.user_id("developer").await;
    sqlx::query!(
        "INSERT INTO maintainers (package_id, user_id, source) VALUES (?, ?, 'manual')",
        pkg.id,
        user_id
    )
    .execute(&pool)
    .await
    .unwrap();
    f.read_paths(&dev, "@acme/a", 404).await;
}

#[sqlx::test]
async fn last_owner_and_policy_conflicts_are_enforced(pool: MySqlPool) {
    let f = Fixture::new(pool).await;
    let first = f.login("owner").await;
    let second = f.login("second").await;
    let org = f.org("owner").await;
    f.add_member(org, "second", "owner").await;
    let (a, b) = tokio::join!(
        f.request(
            Method::DELETE,
            "/npm/-/org/acme/user",
            &first,
            json!({"user":"owner"})
        ),
        f.request(
            Method::DELETE,
            "/npm/-/org/acme/user",
            &second,
            json!({"user":"second"})
        ),
    );
    let mut statuses = [a.status().as_u16(), b.status().as_u16()];
    statuses.sort();
    assert_eq!(statuses, [204, 409]);
    assert_eq!(f.state.repo.count_org_owners(org).await.unwrap(), 1);
    let mut config = f.state.config.clone();
    config.auth.allow_scopes.push("other".into());
    let other = AppState::new(config).await.unwrap();
    assert!(
        other
            .repo
            .migrate()
            .await
            .unwrap_err()
            .to_string()
            .contains("allowScopes")
    );
    let mirrored = f
        .state
        .repo
        .upsert_user("alice", None, "npmjs")
        .await
        .unwrap();
    assert!(
        f.state
            .repo
            .bind_user_namespace("alice", mirrored)
            .await
            .is_err()
    );
}

#[sqlx::test]
async fn stale_owner_update_cannot_restore_revoked_collaborators(pool: MySqlPool) {
    let f = Fixture::new(pool).await;
    let alice = f.login("alice").await;
    f.login("bob").await;
    f.state
        .repo
        .bind_user_namespace("alice", f.user_id("alice").await)
        .await
        .unwrap();
    assert_eq!(
        f.publish(&alice, "@alice/a", "1.0.0", None).await.status(),
        StatusCode::OK
    );
    let stale = f
        .expect(Method::GET, "/npm/@alice/a", &alice, Value::Null, 200)
        .await;
    f.expect(
        Method::PUT,
        "/npm/-/package/@alice/a/collaborators/bob",
        &alice,
        json!({"permission":"read"}),
        200,
    )
    .await;
    let response = f
        .client
        .put(format!(
            "{}/npm/@alice/a/-rev/{}",
            f.base,
            stale["_rev"].as_str().unwrap()
        ))
        .bearer_auth(&alice)
        .header("npm-command", "owner")
        .json(&json!({"maintainers":[{"name":"alice"},{"name":"bob"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let current = f
        .expect(Method::GET, "/npm/@alice/a", &alice, Value::Null, 200)
        .await;
    let response = f
        .client
        .put(format!(
            "{}/npm/@alice/a/-rev/{}",
            f.base,
            current["_rev"].as_str().unwrap()
        ))
        .bearer_auth(&alice)
        .header("npm-command", "owner")
        .json(&json!({"maintainers":[{"name":"alice"},{"name":"bob"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let permissions = f
        .expect(
            Method::GET,
            "/npm/-/package/@alice/a/collaborators",
            &alice,
            Value::Null,
            200,
        )
        .await;
    assert_eq!(permissions["bob"], "write");
}

async fn npm(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    let dir = dir.to_owned();
    let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
    tokio::task::spawn_blocking(move || {
        let mut command = std::process::Command::new("timeout");
        command
            .args(["45s", "vp", "env", "exec", "npm"])
            .args(args)
            .current_dir(&dir)
            .env("NPM_CONFIG_USERCONFIG", dir.join(".npmrc"))
            .env("NPM_CONFIG_GLOBALCONFIG", dir.join("global.npmrc"))
            .env("NPM_CONFIG_CACHE", dir.join("cache"))
            .env("NPM_CONFIG_UPDATE_NOTIFIER", "false");
        command.output().unwrap()
    })
    .await
    .unwrap()
}

#[sqlx::test]
#[ignore = "requires vp with npm 10.9.7"]
async fn npm_cli_publish_owner_access_and_team_contract(pool: MySqlPool) {
    let f = Fixture::new(pool).await;
    let alice = f.login("alice").await;
    f.login("bob").await;
    f.state
        .repo
        .bind_user_namespace("alice", f.user_id("alice").await)
        .await
        .unwrap();
    f.org("alice").await;
    let dir = f.dir.join("cli");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(".npmrc"),
        format!(
            "registry={}/npm/\n//{}/npm/:_authToken={}\n",
            f.base,
            f.base.trim_start_matches("http://"),
            alice
        ),
    )
    .unwrap();
    std::fs::write(dir.join("global.npmrc"), "").unwrap();
    std::fs::write(
        dir.join("package.json"),
        serde_json::to_vec(&json!({"name":"@alice/cli","version":"1.0.0","files":["index.js"]}))
            .unwrap(),
    )
    .unwrap();
    std::fs::write(dir.join("index.js"), "module.exports = 42;\n").unwrap();
    let version = npm(&dir, &["--version"]).await;
    assert_eq!(String::from_utf8_lossy(&version.stdout).trim(), "10.9.7");
    for args in [
        vec!["publish", "--access", "restricted", "--ignore-scripts"],
        vec!["owner", "add", "bob", "@alice/cli"],
        vec!["owner", "ls", "@alice/cli"],
        vec!["owner", "rm", "bob", "@alice/cli"],
        vec!["access", "set", "status=public", "@alice/cli"],
        vec!["team", "create", "acme:readers"],
        vec!["team", "ls", "acme"],
    ] {
        let output = npm(&dir, &args).await;
        assert!(
            output.status.success(),
            "npm {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert_eq!(
        f.state
            .repo
            .get_package_by_name("@alice/cli")
            .await
            .unwrap()
            .unwrap()
            .access,
        "public"
    );
    std::fs::write(
        dir.join("package.json"),
        serde_json::to_vec(&json!({"name":"@acme/cli","version":"1.0.0","files":["index.js"]}))
            .unwrap(),
    )
    .unwrap();
    for args in [
        vec!["publish", "--access", "restricted", "--ignore-scripts"],
        vec!["access", "grant", "read-only", "acme:readers", "@acme/cli"],
        vec!["access", "revoke", "acme:readers", "@acme/cli"],
    ] {
        let output = npm(&dir, &args).await;
        assert!(
            output.status.success(),
            "npm {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let output = npm(&dir, &["owner", "add", "bob", "@acme/cli"]).await;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("npm team/npm access"));
}

#[sqlx::test]
async fn search_jobs_follow_committed_content_and_visibility_not_acl(pool: MySqlPool) {
    let f = Fixture::new(pool.clone()).await;
    let alice = f.login("alice").await;
    f.login("bob").await;
    f.state
        .repo
        .bind_user_namespace("alice", f.user_id("alice").await)
        .await
        .unwrap();
    let response = f
        .publish(&alice, "@alice/search-jobs", "1.0.0", Some("restricted"))
        .await;
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    let pkg = f
        .state
        .repo
        .get_package_by_name("@alice/search-jobs")
        .await
        .unwrap()
        .unwrap();
    let jobs = sqlx::query!(
        "SELECT COUNT(*) AS count FROM search_jobs WHERE package_id = ?",
        pkg.id
    )
    .fetch_one(&pool)
    .await
    .unwrap()
    .count;
    assert_eq!(jobs, 1);
    f.expect(
        Method::PUT,
        "/npm/-/package/@alice/search-jobs/collaborators/bob",
        &alice,
        json!({"permission":"read"}),
        200,
    )
    .await;
    assert_eq!(
        sqlx::query!(
            "SELECT COUNT(*) AS count FROM search_jobs WHERE package_id = ?",
            pkg.id
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .count,
        jobs
    );
    f.expect(
        Method::POST,
        "/npm/-/package/@alice/search-jobs/access",
        &alice,
        json!({"access":"public"}),
        200,
    )
    .await;
    let response = f
        .publish(&alice, "@alice/search-jobs", "1.0.0", Some("public"))
        .await;
    assert_eq!(response.status(), 409);
    assert_eq!(
        sqlx::query!(
            "SELECT COUNT(*) AS count FROM search_jobs WHERE package_id = ?",
            pkg.id
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .count,
        jobs + 1
    );
    let current = f
        .state
        .repo
        .get_package_by_name("@alice/search-jobs")
        .await
        .unwrap()
        .unwrap();
    let token = f
        .state
        .repo
        .find_token_by_key(&hash_token(&alice))
        .await
        .unwrap()
        .unwrap();
    f.state
        .repo
        .delete_local_package(
            &proxide::authorization::Actor {
                user_id: f.user_id("alice").await,
                token_id: token.id,
                request_id: "search-test".into(),
            },
            current.revision,
            current.id,
            current.full_dist_id,
        )
        .await
        .unwrap();
    assert!(
        f.state
            .repo
            .get_package_by_name("@alice/search-jobs")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        sqlx::query!(
            "SELECT COUNT(*) AS count FROM search_jobs WHERE package_id = ?",
            pkg.id
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .count,
        jobs + 2
    );
}
