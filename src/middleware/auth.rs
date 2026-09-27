use crate::error::{WebError, WebResult};
use crate::repository::{PackageRow, TokenRow, UserRow};
use crate::state::AppState;
use axum::extract::FromRequestParts;
use axum::http::HeaderMap;
use axum::http::request::Parts;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use sha2::{Digest, Sha256};

fn extract_bearer_token(headers: &HeaderMap) -> Option<String> {
    let auth = headers.get("authorization")?.to_str().ok()?;
    let token = auth.strip_prefix("Bearer ")?;
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_string())
}

pub fn hash_token(raw: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(raw.as_bytes());
    format!("{:x}", hasher.finalize())
}

pub async fn validate_auth(state: &AppState, headers: &HeaderMap) -> WebResult<AuthContext> {
    let ctx = validate_auth_any(state, headers).await?;

    if ctx.token.is_readonly {
        return Err(WebError::Forbidden(
            "Read-only token cannot perform this operation".to_string(),
        ));
    }

    Ok(ctx)
}

pub async fn validate_auth_any(state: &AppState, headers: &HeaderMap) -> WebResult<AuthContext> {
    let raw_token = extract_bearer_token(headers)
        .ok_or_else(|| WebError::Unauthorized("Login first".to_string()))?;

    let token_key = hash_token(&raw_token);

    let token_row = state
        .repo
        .find_token_by_key(&token_key)
        .await
        .map_err(WebError::CustomApiError)?
        .ok_or_else(|| WebError::Unauthorized("Invalid token".to_string()))?;

    crate::authorization::validate_token_restrictions(&token_row)?;

    let user = state
        .repo
        .get_user_by_id(token_row.user_id)
        .await
        .map_err(WebError::CustomApiError)?
        .ok_or_else(|| WebError::Unauthorized("User not found".to_string()))?;

    if !user.upstream_name.is_empty() {
        return Err(WebError::Unauthorized("local user required".into()));
    }
    if let Err(e) = state.repo.touch_token(token_row.id).await {
        tracing::warn!("failed to update token last_used_at: {e:#}");
    }

    Ok(AuthContext {
        user,
        token: token_row,
        request_id: headers
            .get("x-request-id")
            .and_then(|id| id.to_str().ok())
            .map(str::to_owned)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
    })
}

#[derive(Debug, Clone)]
pub struct AuthContext {
    pub user: UserRow,
    pub token: TokenRow,
    pub request_id: String,
}

pub fn is_admin(user: &UserRow, admins: &[String]) -> bool {
    admins.contains(&user.name)
}

impl AuthContext {
    pub fn actor(&self) -> crate::authorization::Actor {
        crate::authorization::Actor {
            user_id: self.user.id,
            token_id: self.token.id,
            request_id: self.request_id.clone(),
        }
    }

    pub fn administrator(&self) -> crate::authorization::Administrator {
        crate::authorization::Administrator::User(self.actor())
    }

    pub fn allows_scope(&self, scope: Option<&str>) -> WebResult<bool> {
        crate::authorization::token_allows_scope(&self.token, scope)
            .map_err(WebError::CustomApiError)
    }
}

pub async fn package_permissions(
    state: &AppState,
    auth: Option<&AuthContext>,
    pkg: &PackageRow,
) -> WebResult<crate::authorization::PackagePermissions> {
    let mut permissions = state
        .repo
        .batch_package_permissions(auth.map_or(0, |auth| auth.user.id), &[pkg.id])
        .await
        .map_err(WebError::CustomApiError)?
        .remove(&pkg.id)
        .unwrap_or_default();
    if let Some(auth) = auth {
        if !auth.allows_scope(pkg.scope.as_deref())? {
            // TODO: Before exposing scope-restricted token creation (current HTTP/login
            // paths always use allowed_scopes = None), evaluate visibility, ACL and token
            // scope in one database snapshot, including the user/org/team package lists.
            // An old public pkg combined with a newer user ACL can otherwise admit an
            // out-of-scope token after a concurrent restricted publish, letting a later
            // version lookup serve the newly published private content.
            permissions.read = pkg.is_public() && permissions.read;
            permissions.write = false;
            permissions.manage_access = false;
        }
    }
    Ok(permissions)
}

pub async fn ensure_package_readable(
    state: &AppState,
    headers: &HeaderMap,
    pkg: &PackageRow,
) -> WebResult<()> {
    let auth = match validate_auth_any(state, headers).await {
        Ok(auth) => Some(auth),
        Err(WebError::Unauthorized(_)) => None,
        Err(error) => return Err(error),
    };
    if package_permissions(state, auth.as_ref(), pkg).await?.read {
        return Ok(());
    }
    Err(WebError::NotFound(format!("{} not found", pkg.name)))
}

pub async fn ensure_package_readable_with_auth(
    state: &AppState,
    auth: &AuthContext,
    pkg: &PackageRow,
) -> WebResult<()> {
    if package_permissions(state, Some(auth), pkg).await?.read {
        return Ok(());
    }
    Err(WebError::NotFound(format!("{} not found", pkg.name)))
}

pub async fn ensure_package_write_access(
    state: &AppState,
    auth: &AuthContext,
    pkg: &PackageRow,
) -> WebResult<()> {
    let permissions = package_permissions(state, Some(auth), pkg).await?;
    if permissions.write && !auth.token.is_readonly {
        return Ok(());
    }
    if !permissions.read {
        return Err(WebError::NotFound(format!("{} not found", pkg.name)));
    }
    Err(WebError::Forbidden(
        "package write permission required".into(),
    ))
}

pub async fn ensure_package_access_manager(
    state: &AppState,
    auth: &AuthContext,
    pkg: &PackageRow,
) -> WebResult<()> {
    let permissions = package_permissions(state, Some(auth), pkg).await?;
    if permissions.manage_access && !auth.token.is_readonly {
        return Ok(());
    }
    if !permissions.read && !permissions.manage_access {
        return Err(WebError::NotFound(format!("{} not found", pkg.name)));
    }
    Err(WebError::Forbidden(
        "package access management permission required".into(),
    ))
}

pub fn generate_salt() -> String {
    let mut buf = [0u8; 30];
    getrandom::fill(&mut buf).expect("failed to generate random salt");
    hex::encode(buf)
}

pub fn compute_password_integrity(salt: &str, password: &str) -> String {
    let mut hasher = sha2::Sha512::new();
    hasher.update(salt.as_bytes());
    hasher.update(password.as_bytes());
    let hash = hasher.finalize();
    format!("sha512-{}", BASE64.encode(hash))
}

pub fn verify_password(salt: &str, integrity: &str, password: &str) -> bool {
    compute_password_integrity(salt, password) == integrity
}

pub struct RequireAuth(pub AuthContext);

impl FromRequestParts<AppState> for RequireAuth {
    type Rejection = WebError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        Ok(Self(validate_auth(state, &parts.headers).await?))
    }
}

pub struct RequireAnyAuth(pub AuthContext);

impl FromRequestParts<AppState> for RequireAnyAuth {
    type Rejection = WebError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        Ok(Self(validate_auth_any(state, &parts.headers).await?))
    }
}

pub struct OptionalAuth(pub Option<AuthContext>);

impl FromRequestParts<AppState> for OptionalAuth {
    type Rejection = WebError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        match validate_auth_any(state, &parts.headers).await {
            Ok(auth) => Ok(Self(Some(auth))),
            Err(WebError::Unauthorized(_)) => Ok(Self(None)),
            Err(e) => Err(e),
        }
    }
}
