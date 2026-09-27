use crate::error::{WebError, WebResult};
use crate::handlers::jsdelivr_util::{
    ensure_version_files_single_flight, parse_pkg_spec_path, resolve_version,
};
use crate::state::AppState;
use crate::unpacked::ManifestFile;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use serde::Serialize;
use std::collections::BTreeMap;
use utoipa::{IntoParams, ToSchema};

const CACHE_META: &str = "public, s-maxage=600, max-age=60";
const CACHE_META_PRIVATE: &str = "private, no-store";
const LIST_ATTEMPTS: usize = 3;

#[derive(Debug, Default, PartialEq, Eq, serde::Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Structure {
    Flat,
    #[default]
    Tree,
}

#[derive(Debug, Default, serde::Deserialize, IntoParams)]
pub struct StructureQuery {
    #[serde(default)]
    pub structure: Structure,
}

#[utoipa::path(
    get,
    tag = "cdn",
    path = "/{*rest}",
    params(
        ("rest" = String, Path, description = "Package spec, e.g. lodash@4.17.21"),
        StructureQuery,
    ),
    responses(
        (status = OK, description = "Version file listing (tree or flat JSON)", body = VersionFilesResponse),
        (status = TEMPORARY_REDIRECT, description = "Redirect to resolved version"),
        (status = NOT_FOUND, body = crate::error::ApiErrorDetail),
        (status = INTERNAL_SERVER_ERROR, body = crate::error::ApiErrorDetail),
    ),
)]
pub async fn version_files(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(rest): Path<String>,
    Query(query): Query<StructureQuery>,
) -> WebResult<Response> {
    if !state.config.cdn.enabled {
        return Err(WebError::NotFound("cdn is disabled".to_string()));
    }

    let (fullname, spec, _) = parse_pkg_spec_path(&rest);
    if fullname.is_empty() {
        return Err(WebError::NotFound("package name is empty".to_string()));
    }

    let resolved = resolve_version(&state, &headers, &fullname, &spec).await?;

    if spec != resolved.resolved {
        let location = format!("/jsdelivr/api/npm/{fullname}@{}", resolved.resolved);
        return Ok(Redirect::temporary(&location).into_response());
    }

    let mut manifest = None;
    for _ in 0..LIST_ATTEMPTS {
        ensure_version_files_single_flight(&state, &fullname, &resolved).await?;
        if let Some(m) = state.unpacked.get(resolved.version_row.id) {
            manifest = Some(m);
            break;
        }
    }
    let files = &manifest
        .ok_or_else(|| {
            WebError::CustomApiError(anyhow::anyhow!(
                "unpacked manifest for version {} unavailable",
                resolved.version_row.id
            ))
        })?
        .files;

    let flat = matches!(query.structure, Structure::Flat);

    let body = VersionFilesResponse {
        kind: "npm",
        name: fullname,
        version: resolved.resolved,
        files: if flat {
            VersionFiles::Flat(files.iter().map(flat_file).collect())
        } else {
            VersionFiles::Tree(build_tree(files))
        },
    };

    let mut response = Json(body).into_response();
    response.headers_mut().insert(
        "cache-control",
        if resolved.is_public && !resolved.is_local {
            CACHE_META
        } else {
            CACHE_META_PRIVATE
        }
        .parse()
        .unwrap(),
    );
    Ok(response)
}

fn flat_file(f: &ManifestFile) -> FlatFile {
    FlatFile {
        name: format!("/{}", f.path),
        hash: f.hash.clone(),
        size: f.size as i64,
    }
}

#[derive(Serialize, ToSchema)]
struct FlatFile {
    name: String,
    hash: String,
    size: i64,
}

#[derive(Serialize, ToSchema)]
struct TreeNode {
    #[serde(rename = "type")]
    node_type: &'static str,
    name: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schema(no_recursion)]
    files: Vec<TreeNode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    size: Option<i64>,
}

#[derive(Serialize, ToSchema)]
struct VersionFilesResponse {
    #[serde(rename = "type")]
    kind: &'static str,
    name: String,
    version: String,
    files: VersionFiles,
}

#[derive(Serialize, ToSchema)]
#[serde(untagged)]
enum VersionFiles {
    Flat(Vec<FlatFile>),
    Tree(Vec<TreeNode>),
}

enum BuilderNode {
    Dir(BTreeMap<String, BuilderNode>),
    File(String, i64),
}

fn build_tree(files: &[ManifestFile]) -> Vec<TreeNode> {
    let mut root: BTreeMap<String, BuilderNode> = BTreeMap::new();
    for f in files {
        let segments: Vec<&str> = f.path.split('/').collect();
        insert(&mut root, &segments, &f.hash, f.size as i64);
    }
    serialize_children(&root)
}

fn insert(map: &mut BTreeMap<String, BuilderNode>, segments: &[&str], hash: &str, size: i64) {
    if segments.is_empty() {
        return;
    }
    let head = segments[0];
    if segments.len() == 1 {
        map.insert(head.to_string(), BuilderNode::File(hash.to_string(), size));
        return;
    }
    let child = map
        .entry(head.to_string())
        .or_insert_with(|| BuilderNode::Dir(BTreeMap::new()));
    if let BuilderNode::Dir(children) = child {
        insert(children, &segments[1..], hash, size);
    }
}

fn serialize_children(map: &BTreeMap<String, BuilderNode>) -> Vec<TreeNode> {
    map.iter()
        .map(|(name, node)| match node {
            BuilderNode::Dir(children) => TreeNode {
                node_type: "directory",
                name: name.clone(),
                files: serialize_children(children),
                hash: None,
                size: None,
            },
            BuilderNode::File(hash, size) => TreeNode {
                node_type: "file",
                name: name.clone(),
                files: Vec::new(),
                hash: Some(hash.clone()),
                size: Some(*size),
            },
        })
        .collect()
}
