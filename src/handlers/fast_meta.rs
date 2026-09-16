use crate::error::{WebError, WebResult};
use crate::handlers::version_resolution;
use crate::middleware::auth::ensure_package_readable;
use crate::npm::types::{
    AbbreviatedPackument, FastMetaFull, FastMetaResolved, FastMetaVersions, Packument, VersionMeta,
};
use crate::repository::PackageRow;
use crate::state::AppState;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use std::collections::HashMap;

fn parse_specifier(pkg: &str) -> (String, String) {
    if let Some(at_pos) = pkg.rfind('@')
        && at_pos > 0
    {
        return (pkg[..at_pos].to_string(), pkg[at_pos + 1..].to_string());
    }
    (pkg.to_string(), "latest".to_string())
}

pub(crate) async fn get_package_row(state: &AppState, fullname: &str) -> WebResult<PackageRow> {
    state
        .repo
        .get_package_by_name(fullname)
        .await
        .map_err(WebError::CustomApiError)?
        .ok_or_else(|| WebError::NotFound(format!("{fullname} not found")))
}

pub(crate) async fn fetch_abbreviated_packument(
    state: &AppState,
    pkg: &PackageRow,
) -> WebResult<AbbreviatedPackument> {
    let dist_id = pkg
        .abbreviated_dist_id
        .ok_or_else(|| WebError::CustomApiError(anyhow::anyhow!("manifest not synced")))?;

    let (data, _) = state
        .repo
        .get_content(dist_id)
        .await
        .map_err(WebError::ServiceUnavailable)?;

    serde_json::from_slice(&data).map_err(|e| WebError::ServiceUnavailable(e.into()))
}

pub(crate) async fn fetch_full_packument(
    state: &AppState,
    pkg: &PackageRow,
) -> WebResult<Packument> {
    let dist_id = pkg
        .full_dist_id
        .ok_or_else(|| WebError::CustomApiError(anyhow::anyhow!("manifest not synced")))?;

    let (data, _) = state
        .repo
        .get_content(dist_id)
        .await
        .map_err(WebError::ServiceUnavailable)?;

    serde_json::from_slice(&data).map_err(|e| WebError::ServiceUnavailable(e.into()))
}

#[utoipa::path(
    get,
    tag = "fast-meta",
    path = "/resolve/{pkg}",
    params(
        ("pkg" = String, Path, description = "Package name with optional @version specifier"),
    ),
    responses(
        (status = OK, description = "Resolved version info", body = FastMetaResolved),
        (status = NOT_FOUND, body = crate::error::ApiErrorDetail),
        (status = INTERNAL_SERVER_ERROR, body = crate::error::ApiErrorDetail),
    ),
)]
pub async fn resolve_version(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(pkg): Path<String>,
) -> WebResult<Json<FastMetaResolved>> {
    let (fullname, specifier) = parse_specifier(&pkg);
    let pkg_row = get_package_row(&state, &fullname).await?;
    ensure_package_readable(&state, &headers, &pkg_row).await?;
    let tags = crate::handlers::load_tag_map(&state, pkg_row.id).await?;
    let resolved = version_resolution::resolve_version(&*state.repo, pkg_row.id, &specifier, &tags)
        .await
        .map_err(WebError::CustomApiError)?
        .ok_or_else(|| WebError::NotFound(format!("{fullname}@{specifier} not resolved")))?;
    let resolved_version = resolved.version;
    let packument = fetch_abbreviated_packument(&state, &pkg_row).await?;

    let published_at = packument
        .time
        .as_ref()
        .and_then(|t| t.get(&resolved_version))
        .cloned();

    Ok(Json(FastMetaResolved {
        name: fullname,
        specifier,
        version: resolved_version,
        published_at,
        last_synced: None,
    }))
}

#[utoipa::path(
    get,
    tag = "fast-meta",
    path = "/versions/{pkg}",
    params(
        ("pkg" = String, Path, description = "Package name with optional @version specifier"),
    ),
    responses(
        (status = OK, description = "Matching versions", body = FastMetaVersions),
        (status = NOT_FOUND, body = crate::error::ApiErrorDetail),
        (status = INTERNAL_SERVER_ERROR, body = crate::error::ApiErrorDetail),
    ),
)]
pub async fn get_versions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(pkg): Path<String>,
) -> WebResult<Json<FastMetaVersions>> {
    let (fullname, specifier) = parse_specifier(&pkg);
    let pkg_row = get_package_row(&state, &fullname).await?;
    ensure_package_readable(&state, &headers, &pkg_row).await?;
    let dist_tags = crate::handlers::load_tag_map(&state, pkg_row.id).await?;
    let versions = if specifier == "latest" {
        state.repo.list_versions(pkg_row.id).await
    } else {
        version_resolution::matching_versions(&*state.repo, pkg_row.id, &specifier, &dist_tags)
            .await
    }
    .map_err(WebError::CustomApiError)?;

    Ok(Json(FastMetaVersions {
        name: fullname,
        specifier,
        dist_tags,
        versions: versions.into_iter().map(|row| row.version).collect(),
        last_synced: None,
    }))
}

#[utoipa::path(
    get,
    tag = "fast-meta",
    path = "/full/{pkg}",
    params(
        ("pkg" = String, Path, description = "Package name"),
    ),
    responses(
        (status = OK, description = "Full package metadata", body = FastMetaFull),
        (status = NOT_FOUND, body = crate::error::ApiErrorDetail),
        (status = INTERNAL_SERVER_ERROR, body = crate::error::ApiErrorDetail),
    ),
)]
pub async fn get_full(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(pkg): Path<String>,
) -> WebResult<Json<FastMetaFull>> {
    let (fullname, _) = parse_specifier(&pkg);
    let pkg_row = get_package_row(&state, &fullname).await?;
    ensure_package_readable(&state, &headers, &pkg_row).await?;
    let packument = fetch_full_packument(&state, &pkg_row).await?;

    let dist_tags = packument.dist_tags.clone();
    let versions_meta = extract_versions_meta(&packument);
    let time_created = packument.time.get("created").cloned();
    let time_modified = packument.time.get("modified").cloned();

    Ok(Json(FastMetaFull {
        name: fullname,
        dist_tags,
        versions_meta,
        time_created,
        time_modified,
        last_synced: None,
    }))
}

fn extract_versions_meta(packument: &Packument) -> HashMap<String, VersionMeta> {
    packument
        .versions
        .iter()
        .map(|(ver, pv)| {
            (
                ver.clone(),
                VersionMeta {
                    time: packument.time.get(ver).cloned(),
                    engines: pv.engines.clone(),
                    deprecated: pv.deprecated.clone(),
                    integrity: pv.dist.integrity.clone(),
                    provenance: None,
                },
            )
        })
        .collect()
}
