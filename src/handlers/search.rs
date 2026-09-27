use crate::error::{WebError, WebResult};
use crate::search::document::{SearchPackage, SearchResult, parse_hit, public_filter};
use crate::state::AppState;
use axum::{
    Json,
    extract::{Query, State},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

#[derive(Debug, Deserialize, IntoParams)]
pub struct SearchQuery {
    pub text: String,
    #[serde(default)]
    pub from: usize,
    #[serde(default = "default_size")]
    pub size: usize,
}

fn default_size() -> usize {
    20
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SearchResponse {
    pub objects: Vec<SearchResult>,
    pub total: usize,
    pub total_relation: &'static str,
    pub search_window: usize,
}

#[utoipa::path(
    get, tag = "search", path = "/-/v1/search", params(SearchQuery),
    responses(
        (status = OK, description = "Public search results", body = SearchResponse),
        (status = BAD_REQUEST, body = crate::error::ApiErrorDetail),
        (status = SERVICE_UNAVAILABLE, body = crate::error::ApiErrorDetail),
        (status = NOT_IMPLEMENTED, body = crate::error::ApiErrorDetail),
    ),
)]
pub async fn search_packages(
    State(state): State<AppState>,
    query: Result<Query<SearchQuery>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let started = std::time::Instant::now();
    let result = match query {
        Ok(Query(q)) => search(&state, q).await.map(Json).into_response(),
        Err(e) => WebError::BadRequest(e.to_string()).into_response(),
    };
    log::info!(action = "search_query"; "elapsed_ms={} status={}", started.elapsed().as_millis(), result.status());
    let mut response = result;
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        "private, no-store".parse().unwrap(),
    );
    response
}

async fn search(state: &AppState, q: SearchQuery) -> WebResult<SearchResponse> {
    let index = state
        .search
        .as_ref()
        .ok_or_else(|| WebError::NotImplemented("search is not enabled".into()))?;
    let store = state.repo.search_store();
    let status = store.state().await.map_err(WebError::ServiceUnavailable)?;
    if status.ready == 0 {
        return Err(WebError::ServiceUnavailable(anyhow::anyhow!(
            "search requires reindex-search"
        )));
    }
    store
        .verify_policy()
        .await
        .map_err(WebError::ServiceUnavailable)?;
    index
        .verify_settings()
        .await
        .map_err(WebError::ServiceUnavailable)?;
    let text = q.text.trim();
    if text.is_empty() {
        return Err(WebError::BadRequest("text is required".into()));
    }
    let window = index.config.search_window;
    if q.from >= window {
        return Err(WebError::BadRequest(format!(
            "from must be below the search window of {window}"
        )));
    }
    let size = if q.size == 0 {
        default_size()
    } else {
        q.size.min(250)
    }
    .min(window - q.from);
    let page = index
        .search(text, q.from, size, &public_filter(&store.policy))
        .await
        .map_err(WebError::ServiceUnavailable)?;
    let mut hits = Vec::new();
    for hit in page.hits {
        match parse_hit(hit, &store.policy) {
            Ok(hit) => hits.push(hit),
            Err(e) => log::warn!(action = "search_hit_dropped"; "invalid index hit: {e:#}"),
        }
    }
    let ids: Vec<i64> = hits.iter().map(|h| h.id.parse().unwrap()).collect();
    let mut current = store
        .display(&ids)
        .await
        .map_err(WebError::ServiceUnavailable)?;
    let objects: Vec<_> = hits
        .into_iter()
        .filter_map(|hit| {
            let pkg = current.remove(&hit.id.parse::<i64>().unwrap())?;
            if pkg.current.name != hit.package.name {
                log::warn!(action = "search_hit_dropped"; "package_id={} name mismatch", hit.id);
                return None;
            }
            Some(SearchResult {
                package: SearchPackage {
                    name: hit.package.name,
                    version: pkg.version,
                    description: hit.package.description,
                    keywords: hit.package.keywords,
                    maintainers: pkg.maintainers,
                    date: pkg.date,
                },
            })
        })
        .collect();
    log::info!(action = "search_results"; "objects={} total={}", objects.len(), page.total);
    Ok(SearchResponse {
        objects,
        total: page.total,
        total_relation: "estimated",
        search_window: window,
    })
}
