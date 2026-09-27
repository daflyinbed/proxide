use crate::authorization::PermissionMutation;
use crate::error::{WebError, WebResult};
use crate::middleware::auth::{AuthContext, OptionalAuth, RequireAnyAuth, RequireAuth};
use crate::repository::{OrgMemberRow, OrganizationRow};
use crate::state::AppState;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use utoipa::ToSchema;

#[derive(Debug, Deserialize, ToSchema)]
pub struct OrgMemberRequest {
    pub user: String,
    #[serde(default)]
    pub role: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct OrgSummary {
    pub name: String,
    pub size: i64,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct MembershipDetail {
    pub org: OrgSummary,
    pub user: String,
    pub role: String,
}

async fn resolve_org_membership(
    state: &AppState,
    auth: &AuthContext,
    org_name: &str,
) -> WebResult<(OrganizationRow, Option<OrgMemberRow>)> {
    state
        .config
        .auth
        .namespace_policy()
        .map_err(WebError::CustomApiError)?
        .require_local_scope(org_name)
        .map_err(WebError::CustomApiError)?;
    if !auth.allows_scope(Some(org_name))? {
        return Err(WebError::Forbidden(
            "token scope does not allow this organization".into(),
        ));
    }
    let ns = state
        .repo
        .get_namespace(org_name)
        .await
        .map_err(WebError::CustomApiError)?
        .ok_or_else(|| WebError::NotFound("organization namespace not found".into()))?;
    if ns.disabled != 0 || ns.org_id.is_none() {
        return Err(WebError::NotFound(
            "organization namespace not found".into(),
        ));
    }
    let org = state
        .repo
        .get_org_by_name(org_name)
        .await
        .map_err(WebError::CustomApiError)?
        .ok_or_else(|| WebError::NotFound(format!("Organization \"{org_name}\" not found")))?;
    let membership = state
        .repo
        .get_org_member(org.id, auth.user.id)
        .await
        .map_err(WebError::CustomApiError)?;
    Ok((org, membership))
}

fn validate_role(role: &str) -> WebResult<()> {
    match role {
        "owner" | "admin" | "developer" => Ok(()),
        other => Err(WebError::BadRequest(format!(
            "invalid role: \"{other}\", must be one of: owner, admin, developer"
        ))),
    }
}

pub async fn require_org_manager(
    state: &AppState,
    auth: &AuthContext,
    org_name: &str,
) -> WebResult<OrganizationRow> {
    let (org, membership) = resolve_org_membership(state, auth, org_name).await?;
    match membership.as_ref().map(|member| member.role.as_str()) {
        Some("owner") | Some("admin") => Ok(org),
        _ => Err(WebError::Forbidden(format!(
            "\"{}\" is not an owner or admin of organization \"{org_name}\"",
            auth.user.name
        ))),
    }
}

pub async fn require_org_owner(
    state: &AppState,
    auth: &AuthContext,
    org_name: &str,
) -> WebResult<OrganizationRow> {
    let (org, membership) = resolve_org_membership(state, auth, org_name).await?;
    if membership.is_some_and(|member| member.role == "owner") {
        Ok(org)
    } else {
        Err(WebError::Forbidden(format!(
            "\"{}\" is not an owner of organization \"{org_name}\"",
            auth.user.name
        )))
    }
}

pub async fn require_org_member(
    state: &AppState,
    auth: &AuthContext,
    org_name: &str,
) -> WebResult<OrganizationRow> {
    let (org, membership) = resolve_org_membership(state, auth, org_name).await?;
    if membership.is_some() {
        Ok(org)
    } else {
        Err(WebError::Forbidden(format!(
            "\"{}\" is not a member of organization \"{org_name}\"",
            auth.user.name
        )))
    }
}

#[utoipa::path(
    get,
    tag = "org",
    path = "/-/org/{org}/user",
    params(
        ("org" = String, Path, description = "Organization name (scope without @)"),
    ),
    responses(
        (status = OK, description = "Roster: username → role", body = serde_json::Value),
        (status = UNAUTHORIZED, body = crate::error::ApiErrorDetail),
        (status = FORBIDDEN, body = crate::error::ApiErrorDetail),
        (status = NOT_FOUND, body = crate::error::ApiErrorDetail),
    ),
)]
pub async fn roster(
    State(state): State<AppState>,
    RequireAnyAuth(auth): RequireAnyAuth,
    Path(org): Path<String>,
) -> WebResult<Json<serde_json::Value>> {
    let org_row = require_org_member(&state, &auth, &org).await?;

    let members = state
        .repo
        .list_org_member_roster(org_row.id)
        .await
        .map_err(WebError::CustomApiError)?;

    let res: BTreeMap<String, String> = members.into_iter().collect();
    Ok(Json(serde_json::to_value(res).unwrap()))
}

#[utoipa::path(
    put,
    tag = "org",
    path = "/-/org/{org}/user",
    params(
        ("org" = String, Path, description = "Organization name (scope without @)"),
    ),
    request_body = OrgMemberRequest,
    responses(
        (status = CREATED, description = "Member added/updated", body = MembershipDetail),
        (status = BAD_REQUEST, body = crate::error::ApiErrorDetail),
        (status = UNAUTHORIZED, body = crate::error::ApiErrorDetail),
        (status = FORBIDDEN, body = crate::error::ApiErrorDetail),
        (status = NOT_FOUND, body = crate::error::ApiErrorDetail),
    ),
)]
pub async fn set_member(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path(org_name): Path<String>,
    Json(body): Json<OrgMemberRequest>,
) -> WebResult<(StatusCode, Json<MembershipDetail>)> {
    let org_row = require_org_owner(&state, &auth, &org_name).await?;

    let role = body.role.as_deref().unwrap_or("developer");
    validate_role(role)?;

    let user = state
        .repo
        .get_user_by_name(&body.user)
        .await
        .map_err(WebError::CustomApiError)?
        .ok_or_else(|| {
            WebError::BadRequest(format!(
                "User \"{}\" does not exist; users must register before being added to an org",
                body.user
            ))
        })?;

    state
        .repo
        .apply_permission_mutation(
            &auth.administrator(),
            PermissionMutation::SetMember {
                org_id: org_row.id,
                user_id: user.id,
                role: Some(role.into()),
            },
        )
        .await
        .map_err(WebError::CustomApiError)?;

    let size = state
        .repo
        .count_org_members(org_row.id)
        .await
        .map_err(WebError::CustomApiError)?;

    log::info!(
        action = "org_set_member";
        "org={org_name} user={} role={role} actor={}",
        body.user, auth.user.name
    );

    Ok((
        StatusCode::CREATED,
        Json(MembershipDetail {
            org: OrgSummary {
                name: org_name,
                size,
            },
            user: body.user,
            role: role.to_string(),
        }),
    ))
}

#[utoipa::path(
    delete,
    tag = "org",
    path = "/-/org/{org}/user",
    params(
        ("org" = String, Path, description = "Organization name (scope without @)"),
    ),
    request_body = OrgMemberRequest,
    responses(
        (status = NO_CONTENT, description = "Member removed"),
        (status = BAD_REQUEST, body = crate::error::ApiErrorDetail),
        (status = UNAUTHORIZED, body = crate::error::ApiErrorDetail),
        (status = FORBIDDEN, body = crate::error::ApiErrorDetail),
        (status = CONFLICT, body = crate::error::ApiErrorDetail),
        (status = NOT_FOUND, body = crate::error::ApiErrorDetail),
    ),
)]
pub async fn rm_member(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path(org_name): Path<String>,
    Json(body): Json<OrgMemberRequest>,
) -> WebResult<StatusCode> {
    let org_row = require_org_owner(&state, &auth, &org_name).await?;

    let user = state
        .repo
        .get_user_by_name(&body.user)
        .await
        .map_err(WebError::CustomApiError)?
        .ok_or_else(|| WebError::NotFound(format!("User \"{}\" not found", body.user)))?;

    state
        .repo
        .get_org_member(org_row.id, user.id)
        .await
        .map_err(WebError::CustomApiError)?
        .ok_or_else(|| {
            WebError::NotFound(format!(
                "User \"{}\" is not a member of organization \"{org_name}\"",
                body.user
            ))
        })?;

    state
        .repo
        .apply_permission_mutation(
            &auth.administrator(),
            PermissionMutation::SetMember {
                org_id: org_row.id,
                user_id: user.id,
                role: None,
            },
        )
        .await
        .map_err(WebError::CustomApiError)?;

    log::info!(
        action = "org_rm_member";
        "org={org_name} user={} actor={}",
        body.user, auth.user.name
    );

    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    get,
    tag = "org",
    path = "/-/org/{org}/package",
    params(
        ("org" = String, Path, description = "Organization name (scope without @)"),
    ),
    responses(
        (status = OK, description = "Packages in the org viewable by current user (delegates to per-user listing when the name is not an org)", body = serde_json::Value),
        (status = NOT_FOUND, body = crate::error::ApiErrorDetail, description = "Neither an org nor a user with that name exists"),
    ),
)]
pub async fn org_packages(
    State(state): State<AppState>,
    OptionalAuth(auth): OptionalAuth,
    Path(org): Path<String>,
) -> WebResult<Json<serde_json::Value>> {
    let org_row = match state
        .repo
        .get_org_by_name(&org)
        .await
        .map_err(WebError::CustomApiError)?
    {
        Some(o) => o,
        None => {
            return crate::handlers::access::build_user_packages(&state, auth.as_ref(), &org).await;
        }
    };

    let viewer_id = auth.as_ref().map_or(0, |auth| auth.user.id);
    let pkgs = state
        .repo
        .list_all_packages_in_org(org_row.id)
        .await
        .map_err(WebError::CustomApiError)?;
    let permissions = state
        .repo
        .batch_package_permissions(viewer_id, &pkgs.iter().map(|p| p.id).collect::<Vec<_>>())
        .await
        .map_err(WebError::CustomApiError)?;
    let mut res: BTreeMap<String, String> = BTreeMap::new();
    for pkg in pkgs {
        let allowed = auth
            .as_ref()
            .map(|auth| auth.allows_scope(pkg.scope.as_deref()))
            .transpose()?
            .unwrap_or(true);
        if let Some(permission) = permissions.get(&pkg.id) {
            if (permission.read && (pkg.is_public() || allowed))
                || (permission.manage_access && allowed)
            {
                res.insert(
                    pkg.name,
                    if permission.write && allowed {
                        "write"
                    } else {
                        "read"
                    }
                    .into(),
                );
            }
        }
    }
    Ok(Json(serde_json::to_value(res).unwrap()))
}
