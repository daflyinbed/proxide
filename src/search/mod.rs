pub mod document;
pub mod rebuild;
pub mod store;
pub mod worker;

use crate::{config::SearchConfig, repository::Repository};
use anyhow::{Context, Result, bail, ensure};
use chrono::Datelike;
use document::{
    PublicSearchDocument, build_public_search_document, sum_downloads, sum_local_downloads,
};
use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;

pub struct SearchIndex {
    client: reqwest::Client,
    base: String,
    key: String,
    pub(crate) uid: String,
    pub config: SearchConfig,
}

#[derive(Debug, thiserror::Error)]
#[error("Meilisearch HTTP {status}: {body}")]
pub struct BackendError {
    pub status: StatusCode,
    pub body: Value,
}

impl BackendError {
    pub(crate) fn definitive_rejection(&self) -> bool {
        self.status.is_client_error()
            && self.status != StatusCode::REQUEST_TIMEOUT
            && self.body.get("code").is_some_and(Value::is_string)
            && matches!(
                self.body.get("type").and_then(Value::as_str),
                Some("auth" | "invalid_request")
            )
    }

    pub fn is(&self, status: StatusCode, code: &str) -> bool {
        self.status == status && self.body.get("code").and_then(Value::as_str) == Some(code)
    }
}

#[derive(Deserialize)]
pub struct SearchPage {
    pub hits: Vec<Value>,
    #[serde(rename = "estimatedTotalHits")]
    pub total: usize,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RemoteTask {
    pub uid: u64,
    pub status: String,
}

#[derive(Deserialize)]
pub(crate) struct TaskPage {
    pub results: Vec<RemoteTask>,
    pub next: Option<u64>,
}

impl SearchIndex {
    pub async fn new(cfg: &SearchConfig) -> Result<Option<Self>> {
        if !cfg.is_enabled() {
            return Ok(None);
        }
        ensure!(
            !cfg.index_name.is_empty()
                && cfg
                    .index_name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
            "invalid search index name"
        );
        ensure!(
            cfg.max_inflight > 0
                && cfg.search_window > 0
                && cfg.request_timeout_secs > 0
                && cfg.poll_interval_secs > 0
                && cfg.rebuild_timeout_secs > 0
                && cfg.refresh_interval_secs > 0,
            "search limits must be positive"
        );
        Ok(Some(Self {
            client: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(cfg.request_timeout_secs))
                .build()?,
            base: cfg.meili_url.trim_end_matches('/').into(),
            key: cfg.meili_key.clone(),
            uid: cfg.index_name.clone(),
            config: cfg.clone(),
        }))
    }

    pub(crate) async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value> {
        let mut request = self.client.request(method, format!("{}{path}", self.base));
        if !self.key.is_empty() {
            request = request.bearer_auth(&self.key);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await?;
        let status = response.status();
        let body: Value = response
            .json()
            .await
            .context("invalid Meilisearch response")?;
        if !status.is_success() {
            return Err(BackendError { status, body }.into());
        }
        Ok(body)
    }

    pub(crate) async fn submit(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<u64> {
        self.request(method, path, body)
            .await?
            .get("taskUid")
            .and_then(Value::as_u64)
            .context("missing task UID")
    }

    pub fn settings(&self) -> Value {
        json!({
            "searchableAttributes": ["package.name", "package.description", "package.keywords"],
            "filterableAttributes": ["search_schema_version", "origin", "has_scope", "scope", "access"],
            "sortableAttributes": ["downloads.upstream", "downloads.local"],
            "rankingRules": ["words", "typo", "proximity", "attribute", "downloads.upstream:desc", "downloads.local:desc", "exactness"],
            "pagination": {"maxTotalHits": self.config.search_window},
            "displayedAttributes": ["*"]
        })
    }

    pub async fn verify_settings(&self) -> Result<()> {
        let settings = self
            .request(
                Method::GET,
                &format!("/indexes/{}/settings", self.uid),
                None,
            )
            .await?;
        for (name, expected) in self.settings().as_object().unwrap() {
            let actual = settings.get(name).context("missing index setting")?;
            if matches!(name.as_str(), "filterableAttributes" | "sortableAttributes") {
                let mut actual: Vec<String> = serde_json::from_value(actual.clone())?;
                let mut expected: Vec<String> = serde_json::from_value(expected.clone())?;
                actual.sort();
                expected.sort();
                ensure!(actual == expected, "incompatible index setting: {name}");
            } else {
                ensure!(actual == expected, "incompatible index setting: {name}");
            }
        }
        let metadata = self
            .request(Method::GET, &format!("/indexes/{}", self.uid), None)
            .await?;
        ensure!(
            metadata.get("primaryKey").and_then(Value::as_str) == Some("id"),
            "incompatible index primary key"
        );
        Ok(())
    }

    pub async fn search(
        &self,
        text: &str,
        offset: usize,
        limit: usize,
        filter: &str,
    ) -> Result<SearchPage> {
        serde_json::from_value(
            self.request(
                Method::POST,
                &format!("/indexes/{}/search", self.uid),
                Some(json!({"q": text, "offset": offset, "limit": limit, "filter": filter})),
            )
            .await?,
        )
        .context("invalid search response")
    }

    pub(crate) async fn task(&self, uid: u64) -> Result<RemoteTask> {
        let task: RemoteTask = serde_json::from_value(
            self.request(Method::GET, &format!("/tasks/{uid}"), None)
                .await?,
        )?;
        ensure!(task.uid == uid, "task UID mismatch");
        Ok(task)
    }

    pub(crate) async fn wait(&self, uid: u64) -> Result<()> {
        tokio::time::timeout(
            Duration::from_secs(self.config.rebuild_timeout_secs),
            async {
                loop {
                    match self.task(uid).await?.status.as_str() {
                        "succeeded" => return Ok(()),
                        "enqueued" | "processing" => {
                            tokio::time::sleep(Duration::from_millis(100)).await
                        }
                        other => bail!("task {uid} ended as {other}"),
                    }
                }
            },
        )
        .await
        .context("Meilisearch task wait timed out")?
    }

    pub(crate) async fn write(&self, id: i64, doc: Option<&PublicSearchDocument>) -> Result<u64> {
        match doc {
            Some(doc) => {
                self.submit(
                    Method::POST,
                    &format!("/indexes/{}/documents", self.uid),
                    Some(json!([doc])),
                )
                .await
            }
            None => {
                self.submit(
                    Method::DELETE,
                    &format!("/indexes/{}/documents/{id}", self.uid),
                    None,
                )
                .await
            }
        }
    }
}

pub(crate) async fn build_current(
    repo: &dyn Repository,
    id: i64,
) -> Result<Option<PublicSearchDocument>> {
    let store = repo.search_store();
    let Some(current) = store.current(id).await? else {
        return Ok(None);
    };
    if !current.eligible(&store.policy)? {
        return Ok(None);
    }
    let dist = current
        .full_dist_id
        .context("public package has no manifest")?;
    let (bytes, _) = repo.get_content(dist).await?;
    let packument = serde_json::from_slice(&bytes)?;
    let (upstream, local) = fetch_downloads(repo, id).await?;
    Ok(Some(build_public_search_document(
        &current,
        &store.policy,
        &packument,
        upstream,
        local,
    )?))
}

async fn fetch_downloads(repo: &dyn Repository, id: i64) -> Result<(u64, u64)> {
    let end = chrono::Utc::now();
    let start = end - chrono::Duration::days(364);
    let upstream = repo
        .query_upstream_downloads(
            id,
            start.year() as u16,
            start.month() as u8,
            end.year() as u16,
            end.month() as u8,
        )
        .await?;
    let local = repo
        .query_package_downloads_by_package(
            id,
            start.year() as u16,
            start.month() as u8,
            end.year() as u16,
            end.month() as u8,
        )
        .await?;
    Ok((
        sum_downloads(&upstream, start.date_naive(), end.date_naive()),
        sum_local_downloads(&local, start.date_naive(), end.date_naive()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_timeouts_are_not_definitive_rejections() {
        let timeout = BackendError {
            status: StatusCode::REQUEST_TIMEOUT,
            body: json!({"code":"timeout","type":"invalid_request"}),
        };
        assert!(!timeout.definitive_rejection());
        let proxy = BackendError {
            status: StatusCode::BAD_REQUEST,
            body: json!({"message":"proxy closed the connection"}),
        };
        assert!(!proxy.definitive_rejection());
        let auth = BackendError {
            status: StatusCode::UNAUTHORIZED,
            body: json!({"code":"invalid_api_key","type":"auth"}),
        };
        assert!(auth.definitive_rejection());
    }
}
