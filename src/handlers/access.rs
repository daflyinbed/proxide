use crate::authorization::PermissionMutation;
use crate::error::{WebError, WebResult};
use crate::handlers::orgs::require_org_member;
use crate::handlers::{ensure_local_package, lock_package};
use crate::middleware::auth::{
    OptionalAuth, RequireAnyAuth, RequireAuth, ensure_package_access_manager, package_permissions,
};
use crate::state::{AppState, LockOwner};
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use utoipa::ToSchema;

#[utoipa::path(
    get,
    tag = "registry",
    path = "/-/package/{fullname}/collaborators",
    params(
        ("fullname" = String, Path, description = "Package full name, e.g. lodash or @babel/core"),
    ),
    responses(
        (status = OK, description = "Map of collaborator name to access level", body = serde_json::Value),
        (status = FORBIDDEN, body = crate::error::ApiErrorDetail),
    ),
)]
pub async fn list_collaborators(
    State(state): State<AppState>,
    OptionalAuth(auth): OptionalAuth,
    Path(fullname): Path<String>,
) -> WebResult<Json<serde_json::Value>> {
    let pkg = state
        .repo
        .get_package_by_name(&fullname)
        .await
        .map_err(WebError::CustomApiError)?
        .ok_or_else(|| WebError::NotFound(format!("{fullname} not found")))?;

    let permissions = package_permissions(&state, auth.as_ref(), &pkg).await?;
    if !permissions.read && !permissions.manage_access {
        return Err(WebError::NotFound("package not found".into()));
    }

    let collaborators = state
        .repo
        .list_collaborator_permissions(pkg.id)
        .await
        .map_err(WebError::CustomApiError)?;
    let res: BTreeMap<String, String> = collaborators.into_iter().collect();
    Ok(Json(serde_json::to_value(res).unwrap()))
}

pub async fn build_user_packages(
    state: &AppState,
    auth: Option<&crate::middleware::auth::AuthContext>,
    username: &str,
) -> WebResult<Json<serde_json::Value>> {
    let user = state
        .repo
        .get_user_by_name(username)
        .await
        .map_err(WebError::CustomApiError)?
        .ok_or_else(|| WebError::NotFound(format!("User \"{username}\" not found")))?;

    let pkgs = state
        .repo
        .list_packages_by_user_id(user.id)
        .await
        .map_err(WebError::CustomApiError)?;
    let target_permissions = state
        .repo
        .batch_package_permissions(user.id, &pkgs.iter().map(|p| p.id).collect::<Vec<_>>())
        .await
        .map_err(WebError::CustomApiError)?;
    let viewer_permissions = state
        .repo
        .batch_package_permissions(
            auth.map_or(0, |a| a.user.id),
            &pkgs.iter().map(|p| p.id).collect::<Vec<_>>(),
        )
        .await
        .map_err(WebError::CustomApiError)?;
    let mut res: BTreeMap<String, String> = BTreeMap::new();
    for pkg in pkgs {
        let token_allowed = auth
            .map(|a| a.allows_scope(pkg.scope.as_deref()))
            .transpose()?
            .unwrap_or(true);
        if viewer_permissions.get(&pkg.id).is_some_and(|p| p.read)
            && (pkg.is_public() || token_allowed)
        {
            let write = target_permissions.get(&pkg.id).is_some_and(|p| p.write);
            res.insert(pkg.name, if write { "write" } else { "read" }.into());
        }
    }
    Ok(Json(serde_json::to_value(res).unwrap()))
}

#[utoipa::path(
    get,
    tag = "auth",
    path = "/-/user/{username}/package",
    params(
        ("username" = String, Path, description = "User name"),
    ),
    responses(
        (status = OK, description = "Map of package full name to access level", body = serde_json::Value),
        (status = NOT_FOUND, body = crate::error::ApiErrorDetail),
    ),
)]
pub async fn list_packages_by_user(
    State(state): State<AppState>,
    OptionalAuth(auth): OptionalAuth,
    Path(username): Path<String>,
) -> WebResult<Json<serde_json::Value>> {
    build_user_packages(&state, auth.as_ref(), &username).await
}

#[utoipa::path(
    get,
    tag = "registry",
    path = "/-/package/{fullname}/visibility",
    params(
        ("fullname" = String, Path, description = "Package full name, e.g. lodash or @babel/core"),
    ),
    responses(
        (status = OK, description = "Package visibility", body = VisibilityResponse),
        (status = FORBIDDEN, body = crate::error::ApiErrorDetail),
    ),
)]
pub async fn get_visibility(
    State(state): State<AppState>,
    OptionalAuth(auth): OptionalAuth,
    Path(fullname): Path<String>,
) -> WebResult<Json<VisibilityResponse>> {
    let pkg = state
        .repo
        .get_package_by_name(&fullname)
        .await
        .map_err(WebError::CustomApiError)?
        .ok_or_else(|| WebError::NotFound(format!("{fullname} not found")))?;

    let permissions = package_permissions(&state, auth.as_ref(), &pkg).await?;
    if !permissions.read && !permissions.manage_access {
        return Err(WebError::NotFound("package not found".into()));
    }

    Ok(Json(VisibilityResponse {
        public: pkg.is_public(),
    }))
}

#[derive(Debug, Serialize, ToSchema)]
pub struct VisibilityResponse {
    pub public: bool,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct AccessRequest {
    #[serde(default)]
    pub access: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct AccessResponse {
    ok: bool,
}

#[utoipa::path(
    post,
    tag = "registry",
    path = "/-/package/{fullname}/access",
    params(
        ("fullname" = String, Path, description = "Package full name, e.g. lodash or @babel/core"),
    ),
    request_body = AccessRequest,
    responses(
        (status = OK, description = "Access updated", body = AccessResponse),
        (status = BAD_REQUEST, body = crate::error::ApiErrorDetail),
        (status = UNAUTHORIZED, body = crate::error::ApiErrorDetail),
        (status = FORBIDDEN, body = crate::error::ApiErrorDetail),
        (status = NOT_FOUND, body = crate::error::ApiErrorDetail),
    ),
)]
pub async fn set_access(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path(fullname): Path<String>,
    Json(body): Json<AccessRequest>,
) -> WebResult<Json<AccessResponse>> {
    let fullname = fullname.trim().to_string();
    let access = body
        .access
        .as_deref()
        .ok_or_else(|| WebError::BadRequest("missing access".to_string()))?;

    let normalized = match access {
        "public" => "public",
        "restricted" | "private" => "restricted",
        other => return Err(WebError::BadRequest(format!("invalid access: {other}"))),
    };

    let _unlock = lock_package(&state, &fullname, LockOwner::Access)?;

    let pkg = state
        .repo
        .get_package_by_name(&fullname)
        .await
        .map_err(WebError::CustomApiError)?
        .ok_or_else(|| WebError::NotFound(format!("{fullname} not found")))?;

    ensure_local_package(pkg.source.as_deref(), &fullname)?;
    if pkg.scope.is_none() && normalized != "public" {
        return Err(WebError::BadRequest(
            "unscoped packages are always public; restricted access requires a scope".to_string(),
        ));
    }
    ensure_package_access_manager(&state, &auth, &pkg).await?;

    let pkg_id = pkg.id;

    state
        .repo
        .apply_permission_mutation(
            &auth.administrator(),
            PermissionMutation::SetAccess {
                package_id: pkg_id,
                access: normalized.into(),
            },
        )
        .await
        .map_err(WebError::CustomApiError)?;

    log::info!(
        action = "set_access";
        "name={fullname} access={normalized} user={}",
        auth.user.name
    );

    Ok(Json(AccessResponse { ok: true }))
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct TeamPackageRequest {
    pub package: String,
    #[serde(default)]
    pub permissions: Option<String>,
}

async fn resolve_team(
    state: &AppState,
    scope: &str,
    team: &str,
) -> WebResult<crate::repository::TeamRow> {
    let org = state
        .repo
        .get_org_by_name(scope)
        .await
        .map_err(WebError::CustomApiError)?
        .ok_or_else(|| WebError::NotFound(format!("Organization \"{scope}\" not found")))?;
    state
        .repo
        .get_team_by_org_name(org.id, team)
        .await
        .map_err(WebError::CustomApiError)?
        .ok_or_else(|| WebError::NotFound(format!("Team \"{scope}:{team}\" not found")))
}

#[utoipa::path(
    get,
    tag = "registry",
    path = "/-/team/{scope}/{team}/package",
    params(
        ("scope" = String, Path, description = "Organization scope (without @)"),
        ("team" = String, Path, description = "Team name"),
    ),
    responses(
        (status = OK, description = "Map of package name to permission", body = serde_json::Value),
        (status = UNAUTHORIZED, body = crate::error::ApiErrorDetail),
        (status = FORBIDDEN, body = crate::error::ApiErrorDetail),
        (status = NOT_FOUND, body = crate::error::ApiErrorDetail),
    ),
)]
pub async fn list_team_packages(
    State(state): State<AppState>,
    RequireAnyAuth(auth): RequireAnyAuth,
    Path((scope, team)): Path<(String, String)>,
) -> WebResult<Json<serde_json::Value>> {
    require_org_member(&state, &auth, &scope).await?;
    let team_row = resolve_team(&state, &scope, &team).await?;
    let pkgs = state
        .repo
        .list_packages_for_team(team_row.id)
        .await
        .map_err(WebError::CustomApiError)?;

    let mut res: BTreeMap<String, String> = BTreeMap::new();
    let ids: Vec<_> = pkgs.iter().map(|(pkg, _)| pkg.id).collect();
    let permissions = state
        .repo
        .batch_package_permissions(auth.user.id, &ids)
        .await
        .map_err(WebError::CustomApiError)?;
    for (pkg, perm) in pkgs {
        let permission = permissions.get(&pkg.id).cloned().unwrap_or_default();
        let allowed_scope = auth.allows_scope(pkg.scope.as_deref())?;
        if (permission.read && (pkg.is_public() || allowed_scope))
            || (permission.manage_access && allowed_scope)
        {
            res.insert(pkg.name, perm);
        }
    }
    Ok(Json(serde_json::to_value(res).unwrap()))
}

#[utoipa::path(
    put,
    tag = "registry",
    path = "/-/team/{scope}/{team}/package",
    params(
        ("scope" = String, Path, description = "Organization scope (without @)"),
        ("team" = String, Path, description = "Team name"),
    ),
    request_body = TeamPackageRequest,
    responses(
        (status = OK, description = "Permission granted", body = AccessResponse),
        (status = BAD_REQUEST, body = crate::error::ApiErrorDetail),
        (status = UNAUTHORIZED, body = crate::error::ApiErrorDetail),
        (status = FORBIDDEN, body = crate::error::ApiErrorDetail),
        (status = NOT_FOUND, body = crate::error::ApiErrorDetail),
    ),
)]
pub async fn grant_team_package(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path((scope, team)): Path<(String, String)>,
    Json(body): Json<TeamPackageRequest>,
) -> WebResult<Json<AccessResponse>> {
    let permission = match body.permissions.as_deref() {
        Some("read-only") | Some("read") => "read",
        Some("read-write") | Some("write") => "write",
        Some(other) => {
            return Err(WebError::BadRequest(format!(
                "invalid permission: \"{other}\", must be one of: read-only, read-write"
            )));
        }
        None => {
            return Err(WebError::BadRequest(
                "permissions field is required".to_string(),
            ));
        }
    };

    require_org_member(&state, &auth, &scope).await?;
    let team_row = resolve_team(&state, &scope, &team).await?;

    let pkg = state
        .repo
        .get_package_by_name(&body.package)
        .await
        .map_err(WebError::CustomApiError)?
        .ok_or_else(|| WebError::NotFound(format!("{} not found", body.package)))?;

    ensure_package_access_manager(&state, &auth, &pkg).await?;

    if pkg.source.is_some() {
        return Err(WebError::Forbidden(format!(
            "package \"{}\" is synced from upstream, team permissions are not applicable",
            body.package
        )));
    }

    if pkg.scope.as_deref() != Some(scope.as_str()) {
        return Err(WebError::Forbidden(format!(
            "package \"{}\" does not belong to scope \"{scope}\"",
            body.package
        )));
    }

    state
        .repo
        .apply_permission_mutation(
            &auth.administrator(),
            PermissionMutation::GrantTeam {
                package_id: pkg.id,
                team_id: team_row.id,
                permission: Some(permission.into()),
            },
        )
        .await
        .map_err(WebError::CustomApiError)?;

    log::info!(
        action = "team_grant_package";
        "scope={scope} team={team} pkg={} perm={permission} actor={}",
        body.package, auth.user.name
    );

    Ok(Json(AccessResponse { ok: true }))
}

#[utoipa::path(
    delete,
    tag = "registry",
    path = "/-/team/{scope}/{team}/package",
    params(
        ("scope" = String, Path, description = "Organization scope (without @)"),
        ("team" = String, Path, description = "Team name"),
    ),
    request_body = TeamPackageRequest,
    responses(
        (status = NO_CONTENT, description = "Permission revoked"),
        (status = BAD_REQUEST, body = crate::error::ApiErrorDetail),
        (status = UNAUTHORIZED, body = crate::error::ApiErrorDetail),
        (status = FORBIDDEN, body = crate::error::ApiErrorDetail),
        (status = NOT_FOUND, body = crate::error::ApiErrorDetail),
    ),
)]
pub async fn revoke_team_package(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path((scope, team)): Path<(String, String)>,
    Json(body): Json<TeamPackageRequest>,
) -> WebResult<StatusCode> {
    require_org_member(&state, &auth, &scope).await?;
    let team_row = resolve_team(&state, &scope, &team).await?;

    let pkg = state
        .repo
        .get_package_by_name(&body.package)
        .await
        .map_err(WebError::CustomApiError)?
        .ok_or_else(|| WebError::NotFound(format!("{} not found", body.package)))?;

    ensure_package_access_manager(&state, &auth, &pkg).await?;

    if pkg.source.is_some() {
        return Err(WebError::Forbidden(format!(
            "package \"{}\" is synced from upstream, team permissions are not applicable",
            body.package
        )));
    }

    if pkg.scope.as_deref() != Some(scope.as_str()) {
        return Err(WebError::Forbidden(format!(
            "package \"{}\" does not belong to scope \"{scope}\"",
            body.package
        )));
    }

    state
        .repo
        .apply_permission_mutation(
            &auth.administrator(),
            PermissionMutation::GrantTeam {
                package_id: pkg.id,
                team_id: team_row.id,
                permission: None,
            },
        )
        .await
        .map_err(WebError::CustomApiError)?;

    log::info!(
        action = "team_revoke_package";
        "scope={scope} team={team} pkg={} actor={}",
        body.package, auth.user.name
    );

    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct UserPermissionRequest {
    pub permission: String,
}

async fn change_user_permission(
    state: &AppState,
    auth: &crate::middleware::auth::AuthContext,
    fullname: &str,
    username: &str,
    permission: Option<String>,
) -> WebResult<()> {
    let pkg = state
        .repo
        .get_package_by_name(fullname)
        .await
        .map_err(WebError::CustomApiError)?
        .ok_or_else(|| WebError::NotFound(format!("{fullname} not found")))?;
    crate::middleware::auth::ensure_package_write_access(state, auth, &pkg).await?;
    let user = state
        .repo
        .get_user_by_name(username)
        .await
        .map_err(WebError::CustomApiError)?
        .ok_or_else(|| WebError::NotFound("local user not found".into()))?;
    state
        .repo
        .apply_permission_mutation(
            &auth.administrator(),
            PermissionMutation::GrantUser {
                package_id: pkg.id,
                user_id: user.id,
                permission,
            },
        )
        .await
        .map_err(WebError::CustomApiError)?;
    Ok(())
}

#[utoipa::path(
    put,
    tag = "registry",
    path = "/-/package/{fullname}/collaborators/{username}",
    params(("fullname" = String, Path), ("username" = String, Path)),
    request_body = UserPermissionRequest,
    responses((status = OK, body = AccessResponse), (status = FORBIDDEN, body = crate::error::ApiErrorDetail)),
)]
pub async fn grant_user_permission(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path((fullname, username)): Path<(String, String)>,
    Json(body): Json<UserPermissionRequest>,
) -> WebResult<Json<AccessResponse>> {
    change_user_permission(&state, &auth, &fullname, &username, Some(body.permission)).await?;
    Ok(Json(AccessResponse { ok: true }))
}

#[utoipa::path(
    delete,
    tag = "registry",
    path = "/-/package/{fullname}/collaborators/{username}",
    params(("fullname" = String, Path), ("username" = String, Path)),
    responses((status = NO_CONTENT), (status = FORBIDDEN, body = crate::error::ApiErrorDetail)),
)]
pub async fn revoke_user_permission(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path((fullname, username)): Path<(String, String)>,
) -> WebResult<StatusCode> {
    change_user_permission(&state, &auth, &fullname, &username, None).await?;
    Ok(StatusCode::NO_CONTENT)
}
