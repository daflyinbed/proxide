use crate::error::WebError;
use crate::repository::TokenRow;
use anyhow::Result;
use serde::Serialize;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct NamespaceRow {
    pub id: i64,
    pub name: String,
    pub org_id: Option<i64>,
    pub user_id: Option<i64>,
    pub disabled: i8,
}

#[derive(Debug, Clone, Default)]
pub struct PackagePermissions {
    pub read: bool,
    pub write: bool,
    pub manage_access: bool,
}

#[derive(Debug, Clone)]
pub struct Actor {
    pub user_id: i64,
    pub token_id: i64,
    pub request_id: String,
}

#[derive(Debug, Clone)]
pub enum Administrator {
    User(Actor),
    Operator,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum PermissionMutation {
    SetAccess {
        package_id: i64,
        access: String,
    },
    GrantTeam {
        package_id: i64,
        team_id: i64,
        permission: Option<String>,
    },
    GrantUser {
        package_id: i64,
        user_id: i64,
        permission: Option<String>,
    },
    SetMember {
        org_id: i64,
        user_id: i64,
        role: Option<String>,
    },
    CreateTeam {
        org_id: i64,
        name: String,
        description: Option<String>,
    },
    DeleteTeam {
        team_id: i64,
    },
    TeamMember {
        team_id: i64,
        user_id: i64,
        add: bool,
    },
}

pub fn token_allows_scope(token: &TokenRow, scope: Option<&str>) -> Result<bool> {
    if let Some(raw) = &token.allowed_scopes {
        let scopes: Vec<String> = serde_json::from_str(raw)
            .map_err(|_| WebError::Forbidden("invalid token scope restriction".into()))?;
        for allowed in &scopes {
            crate::namespace::NamespacePolicy::new(&[allowed.clone()])?;
        }
        return Ok(scope.is_some_and(|scope| scopes.iter().any(|s| s == scope)));
    }
    Ok(true)
}

pub fn validate_token_restrictions(token: &TokenRow) -> crate::error::WebResult<()> {
    if let Some(raw) = &token.cidr_whitelist {
        let cidrs: Vec<String> = serde_json::from_str(raw)
            .map_err(|_| WebError::Forbidden("invalid token CIDR restriction".into()))?;
        if !cidrs.is_empty() {
            return Err(WebError::Forbidden(
                "CIDR-restricted tokens are not supported".into(),
            ));
        }
    }
    if token
        .expired_at
        .is_some_and(|expires| expires <= chrono::Utc::now().naive_utc())
    {
        return Err(WebError::Unauthorized("Token expired".into()));
    }
    Ok(())
}
