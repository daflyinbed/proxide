use super::*;
use crate::authorization::{token_allows_scope, validate_token_restrictions};
use crate::error::WebError;
use sqlx::Transaction;

impl MysqlRepository {
    pub(super) async fn initialize_policy(&self) -> Result<()> {
        let digest = self.policy.digest();
        let scopes = self.policy.json();
        sqlx::query!("INSERT INTO namespace_policy (id, digest, scopes) VALUES (1, ?, ?) ON DUPLICATE KEY UPDATE id = id", digest, scopes)
            .execute(&self.pool).await?;
        self.verify_policy().await
    }

    pub(super) async fn verify_policy(&self) -> Result<()> {
        let digest = sqlx::query_scalar!(
            "SELECT CONVERT(digest USING utf8mb4) AS `digest!: String` FROM namespace_policy WHERE id = 1"
        )
        .fetch_one(&self.pool)
        .await?;
        if digest != self.policy.digest() {
            return Err(WebError::Conflict(
                "allowScopes differs from the active namespace policy".into(),
            )
            .into());
        }
        Ok(())
    }

    pub(super) async fn lock_policy(&self, tx: &mut Transaction<'_, MySql>) -> Result<()> {
        let digest = sqlx::query_scalar!(
            "SELECT CONVERT(digest USING utf8mb4) AS `digest!: String` FROM namespace_policy WHERE id = 1 FOR SHARE"
        )
        .fetch_one(&mut **tx)
        .await?;
        if digest != self.policy.digest() {
            return Err(WebError::Conflict(
                "allowScopes differs from the active namespace policy".into(),
            )
            .into());
        }
        Ok(())
    }

    pub(super) async fn namespace(&self, scope: &str) -> Result<Option<NamespaceRow>> {
        self.policy.require_local_scope(scope)?;
        self.verify_policy().await?;
        Ok(sqlx::query_as!(NamespaceRow, "SELECT id, CONVERT(name USING utf8mb4) AS `name!: String`, org_id, user_id, disabled FROM namespaces WHERE name = ?", scope)
            .fetch_optional(&self.pool).await?)
    }

    pub(super) async fn lock_namespace(
        &self,
        tx: &mut Transaction<'_, MySql>,
        id: i64,
    ) -> Result<NamespaceRow> {
        let ns = sqlx::query_as!(NamespaceRow, "SELECT id, CONVERT(name USING utf8mb4) AS `name!: String`, org_id, user_id, disabled FROM namespaces WHERE id = ? FOR UPDATE", id)
            .fetch_optional(&mut **tx).await?
            .ok_or_else(|| WebError::NotFound("namespace not found".into()))?;
        self.policy.require_local_scope(&ns.name)?;
        if ns.disabled != 0 {
            return Err(WebError::Forbidden("namespace is disabled".into()).into());
        }
        Ok(ns)
    }

    pub(super) async fn check_actor(
        &self,
        tx: &mut Transaction<'_, MySql>,
        actor: &Actor,
        scope: &str,
    ) -> Result<()> {
        let token = sqlx::query_as!(TokenRow, "SELECT id, token_key, name, user_id, is_readonly AS `is_readonly: bool`, allowed_scopes, cidr_whitelist, expired_at, created_at, updated_at, last_used_at FROM tokens WHERE id = ? AND user_id = ? FOR SHARE", actor.token_id, actor.user_id)
            .fetch_optional(&mut **tx).await?
            .ok_or_else(|| WebError::Unauthorized("Token revoked".into()))?;
        validate_token_restrictions(&token)?;
        if token.is_readonly || !token_allows_scope(&token, Some(scope))? {
            return Err(WebError::Forbidden("token does not allow this operation".into()).into());
        }
        require_local_user(tx, actor.user_id).await
    }

    pub(super) async fn check_create(
        &self,
        tx: &mut Transaction<'_, MySql>,
        actor: &Actor,
        ns: &NamespaceRow,
    ) -> Result<()> {
        self.check_actor(tx, actor, &ns.name).await?;
        if ns.user_id == Some(actor.user_id) {
            return Ok(());
        }
        if let Some(org_id) = ns.org_id {
            let member = sqlx::query_scalar!(
                "SELECT user_id FROM org_members WHERE org_id = ? AND user_id = ?",
                org_id,
                actor.user_id
            )
            .fetch_optional(&mut **tx)
            .await?;
            if member.is_some() {
                return Ok(());
            }
        }
        Err(
            WebError::Forbidden("not authorized to create packages in this namespace".into())
                .into(),
        )
    }

    pub(super) async fn create_permission(&self, actor: &Actor, fullname: &str) -> Result<()> {
        let scope = crate::namespace::package_scope(fullname)?
            .ok_or_else(|| WebError::Forbidden("unscoped packages belong to upstream".into()))?;
        let ns = self.namespace(scope).await?.ok_or_else(|| {
            WebError::Forbidden(format!("scope {scope} has not been initialized"))
        })?;
        let mut tx = self.pool.begin().await?;
        self.lock_policy(&mut tx).await?;
        let ns = self.lock_namespace(&mut tx, ns.id).await?;
        self.check_create(&mut tx, actor, &ns).await
    }

    pub(super) async fn permissions_batch(
        &self,
        user_id: i64,
        ids: &[i64],
    ) -> Result<HashMap<i64, PackagePermissions>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        self.verify_policy().await?;
        let mut result = HashMap::new();
        for chunk in ids.chunks(500) {
            let json = serde_json::to_string(chunk)?;
            let rows = sqlx::query!(
                r#"SELECT p.id, p.name, p.scope, p.source, p.access, p.namespace_id,
                          CONVERT(n.name USING utf8mb4) AS `namespace_name: String`, n.disabled, a.user_id AS acl_user_id, a.can_write,
                          om.role
                   FROM packages p
                   LEFT JOIN namespaces n ON n.id = p.namespace_id
                   LEFT JOIN package_acl a ON a.package_id = p.id AND a.user_id = ?
                   LEFT JOIN org_members om ON om.org_id = n.org_id AND om.user_id = ?
                   WHERE p.id IN (SELECT id FROM JSON_TABLE(?, '$[*]' COLUMNS(id BIGINT PATH '$')) ids)"#,
                user_id, user_id, json
            ).fetch_all(&self.pool).await?;
            for row in rows {
                let local = self.policy.classify(&row.name)? == Origin::Local;
                let valid = if local {
                    row.source.is_none()
                        && row.disabled == Some(0)
                        && row.scope == row.namespace_name
                        && row.namespace_id.is_some()
                } else {
                    row.source.is_some() && row.namespace_id.is_none() && row.access == "public"
                };
                let write = valid && local && row.can_write == Some(1);
                result.insert(
                    row.id,
                    PackagePermissions {
                        read: valid && (row.access == "public" || row.acl_user_id.is_some()),
                        write,
                        manage_access: valid
                            && local
                            && (write || matches!(row.role.as_deref(), Some("owner" | "admin"))),
                    },
                );
            }
        }
        Ok(result)
    }

    pub(super) async fn begin_package_write(
        &self,
        actor: &Actor,
        id: i64,
        manage: bool,
    ) -> Result<(Transaction<'_, MySql>, NamespaceRow, PackageRow)> {
        let ns_id = sqlx::query_scalar!("SELECT namespace_id FROM packages WHERE id = ?", id)
            .fetch_optional(&self.pool)
            .await?
            .flatten()
            .ok_or_else(|| {
                WebError::Forbidden("package is not bound to a local namespace".into())
            })?;
        let mut tx = self.pool.begin().await?;
        self.lock_policy(&mut tx).await?;
        let ns = self.lock_namespace(&mut tx, ns_id).await?;
        let pkg = sqlx::query_as!(PackageRow, "SELECT id, name, scope, description, source, access, namespace_id, revision, abbreviated_dist_id, full_dist_id FROM packages WHERE id = ? FOR UPDATE", id)
            .fetch_optional(&mut *tx).await?
            .ok_or_else(|| WebError::NotFound("package not found".into()))?;
        self.check_package_write(&mut tx, actor, &ns, &pkg, manage)
            .await?;
        Ok((tx, ns, pkg))
    }

    pub(super) async fn check_package_write(
        &self,
        tx: &mut Transaction<'_, MySql>,
        actor: &Actor,
        ns: &NamespaceRow,
        pkg: &PackageRow,
        manage: bool,
    ) -> Result<()> {
        if self.policy.classify(&pkg.name)? != Origin::Local
            || pkg.source.is_some()
            || pkg.namespace_id != Some(ns.id)
            || pkg.scope.as_deref() != Some(&ns.name)
        {
            return Err(WebError::Conflict("package namespace or source conflict".into()).into());
        }
        self.check_actor(tx, actor, &ns.name).await?;
        let acl = sqlx::query_scalar!("SELECT can_write AS `can_write!` FROM package_acl WHERE package_id = ? AND user_id = ?", pkg.id, actor.user_id)
            .fetch_optional(&mut **tx).await?;
        let role = sqlx::query_scalar!(
            "SELECT role FROM org_members WHERE org_id = ? AND user_id = ?",
            ns.org_id,
            actor.user_id
        )
        .fetch_optional(&mut **tx)
        .await?;
        if acl == Some(1) || (manage && matches!(role.as_deref(), Some("owner" | "admin"))) {
            return Ok(());
        }
        if pkg.access != "public" && acl.is_none() {
            return Err(WebError::NotFound("package not found".into()).into());
        }
        Err(WebError::Forbidden("package write permission required".into()).into())
    }

    pub(super) async fn begin_org_write(
        &self,
        actor: &Administrator,
        org_id: i64,
        owner_only: bool,
    ) -> Result<(Transaction<'_, MySql>, NamespaceRow)> {
        let mut tx = self.pool.begin().await?;
        self.lock_policy(&mut tx).await?;
        let ns = sqlx::query_as!(NamespaceRow, "SELECT id, CONVERT(name USING utf8mb4) AS `name!: String`, org_id, user_id, disabled FROM namespaces WHERE org_id = ? FOR UPDATE", org_id)
            .fetch_optional(&mut *tx).await?
            .ok_or_else(|| WebError::NotFound("organization namespace not found".into()))?;
        self.policy.require_local_scope(&ns.name)?;
        if ns.disabled != 0 {
            return Err(WebError::Forbidden("namespace is disabled".into()).into());
        }
        if let Administrator::User(actor) = actor {
            self.check_actor(&mut tx, actor, &ns.name).await?;
            let role = sqlx::query_scalar!(
                "SELECT role FROM org_members WHERE org_id = ? AND user_id = ?",
                org_id,
                actor.user_id
            )
            .fetch_optional(&mut *tx)
            .await?;
            if role.as_deref() != Some("owner") && (owner_only || role.as_deref() != Some("admin"))
            {
                return Err(WebError::Forbidden(
                    "organization management permission required".into(),
                )
                .into());
            }
        }
        Ok((tx, ns))
    }

    pub(super) async fn bind_personal_namespace(&self, scope: &str, user_id: i64) -> Result<i64> {
        self.policy.require_local_scope(scope)?;
        let mut tx = self.pool.begin().await?;
        self.lock_policy(&mut tx).await?;
        require_local_user(&mut tx, user_id).await?;
        let user = sqlx::query_scalar!("SELECT name FROM users WHERE id = ?", user_id)
            .fetch_one(&mut *tx)
            .await?;
        if user != scope {
            return Err(WebError::BadRequest(
                "personal scope must match the local username".into(),
            )
            .into());
        }
        let org = sqlx::query_scalar!("SELECT id FROM organizations WHERE name = ?", scope)
            .fetch_optional(&mut *tx)
            .await?;
        if org.is_some() {
            return Err(WebError::Conflict("scope is occupied by an organization".into()).into());
        }
        let id = sqlx::query!(
            "INSERT INTO namespaces (name, user_id) VALUES (?, ?)",
            scope,
            user_id
        )
        .execute(&mut *tx)
        .await?
        .last_insert_id() as i64;
        audit(
            &mut tx,
            &Administrator::Operator,
            "bind_user_namespace",
            scope,
            serde_json::json!({"user_id": user_id}),
        )
        .await?;
        tx.commit().await?;
        Ok(id)
    }

    pub(super) async fn collaborator_permissions(
        &self,
        package_id: i64,
    ) -> Result<Vec<(String, String)>> {
        let rows = sqlx::query!("SELECT u.name, a.can_write AS `can_write!` FROM package_acl a JOIN users u ON u.id = a.user_id WHERE a.package_id = ? ORDER BY u.name", package_id)
            .fetch_all(&self.pool).await?;
        Ok(rows
            .into_iter()
            .map(|row| {
                (
                    row.name,
                    if row.can_write == 1 { "write" } else { "read" }.into(),
                )
            })
            .collect())
    }

    pub(super) async fn mutate_permissions(
        &self,
        administrator: &Administrator,
        mutation: PermissionMutation,
    ) -> Result<Option<i64>> {
        let summary = serde_json::to_value(&mutation)?;
        let action = summary["action"].as_str().unwrap().to_string();
        match mutation {
            PermissionMutation::SetAccess { package_id, access } => {
                if !matches!(access.as_str(), "public" | "restricted") {
                    return Err(WebError::BadRequest("invalid access".into()).into());
                }
                let actor = user_actor(administrator)?;
                let (mut tx, _, pkg) = self.begin_package_write(actor, package_id, true).await?;
                sqlx::query!(
                    "UPDATE packages SET access = ?, revision = revision + 1 WHERE id = ?",
                    access,
                    package_id
                )
                .execute(&mut *tx)
                .await?;
                audit(&mut tx, administrator, &action, &pkg.name, summary).await?;
                crate::search::store::enqueue(&mut tx, package_id).await?;
                tx.commit().await?;
                Ok(None)
            }
            PermissionMutation::GrantTeam {
                package_id,
                team_id,
                permission,
            } => {
                validate_permission(permission.as_deref())?;
                let actor = user_actor(administrator)?;
                let (mut tx, ns, pkg) = self.begin_package_write(actor, package_id, true).await?;
                let team_org =
                    sqlx::query_scalar!("SELECT org_id FROM teams WHERE id = ?", team_id)
                        .fetch_optional(&mut *tx)
                        .await?;
                if ns.org_id.is_none() || team_org != ns.org_id {
                    return Err(WebError::Forbidden(
                        "team and package must belong to the same organization".into(),
                    )
                    .into());
                }
                if let Some(permission) = permission {
                    sqlx::query!("INSERT INTO package_team_permissions (package_id, team_id, permission) VALUES (?, ?, ?) ON DUPLICATE KEY UPDATE permission = VALUES(permission)", package_id, team_id, permission).execute(&mut *tx).await?;
                } else {
                    sqlx::query!(
                        "DELETE FROM package_team_permissions WHERE package_id = ? AND team_id = ?",
                        package_id,
                        team_id
                    )
                    .execute(&mut *tx)
                    .await?;
                }
                bump_revision(&mut tx, package_id).await?;
                audit(&mut tx, administrator, &action, &pkg.name, summary).await?;
                tx.commit().await?;
                Ok(None)
            }
            PermissionMutation::GrantUser {
                package_id,
                user_id,
                permission,
            } => {
                validate_permission(permission.as_deref())?;
                let actor = user_actor(administrator)?;
                let (mut tx, ns, pkg) = self.begin_package_write(actor, package_id, false).await?;
                if ns.user_id.is_none() {
                    return Err(WebError::Forbidden(
                        "organization packages use npm team/npm access".into(),
                    )
                    .into());
                }
                require_local_user(&mut tx, user_id).await?;
                if let Some(permission) = permission {
                    sqlx::query!("INSERT INTO package_user_permissions (package_id, user_id, permission) VALUES (?, ?, ?) ON DUPLICATE KEY UPDATE permission = VALUES(permission)", package_id, user_id, permission).execute(&mut *tx).await?;
                } else {
                    sqlx::query!(
                        "DELETE FROM package_user_permissions WHERE package_id = ? AND user_id = ?",
                        package_id,
                        user_id
                    )
                    .execute(&mut *tx)
                    .await?;
                }
                ensure_personal_writer(&mut tx, package_id).await?;
                bump_revision(&mut tx, package_id).await?;
                audit(&mut tx, administrator, &action, &pkg.name, summary).await?;
                tx.commit().await?;
                Ok(None)
            }
            PermissionMutation::SetMember {
                org_id,
                user_id,
                role,
            } => {
                if role
                    .as_deref()
                    .is_some_and(|role| !matches!(role, "owner" | "admin" | "developer"))
                {
                    return Err(WebError::BadRequest("invalid organization role".into()).into());
                }
                let (mut tx, ns) = self.begin_org_write(administrator, org_id, true).await?;
                require_local_user(&mut tx, user_id).await?;
                let existing = sqlx::query_scalar!(
                    "SELECT role FROM org_members WHERE org_id = ? AND user_id = ?",
                    org_id,
                    user_id
                )
                .fetch_optional(&mut *tx)
                .await?;
                if existing.as_deref() == Some("owner") && role.as_deref() != Some("owner") {
                    let count = sqlx::query_scalar!(
                        "SELECT COUNT(*) FROM org_members WHERE org_id = ? AND role = 'owner'",
                        org_id
                    )
                    .fetch_one(&mut *tx)
                    .await?;
                    if count <= 1 {
                        return Err(WebError::Conflict(
                            "cannot remove or demote the last owner".into(),
                        )
                        .into());
                    }
                }
                if let Some(role) = role {
                    sqlx::query!("INSERT INTO org_members (org_id, user_id, role) VALUES (?, ?, ?) ON DUPLICATE KEY UPDATE role = VALUES(role)", org_id, user_id, role).execute(&mut *tx).await?;
                    if existing.is_none() {
                        sqlx::query!("INSERT INTO team_members (team_id, user_id) SELECT id, ? FROM teams WHERE org_id = ? AND name = 'developers'", user_id, org_id).execute(&mut *tx).await?;
                    }
                } else {
                    sqlx::query!("DELETE tm FROM team_members tm JOIN teams t ON t.id = tm.team_id WHERE t.org_id = ? AND tm.user_id = ?", org_id, user_id).execute(&mut *tx).await?;
                    sqlx::query!(
                        "DELETE FROM org_members WHERE org_id = ? AND user_id = ?",
                        org_id,
                        user_id
                    )
                    .execute(&mut *tx)
                    .await?;
                }
                audit(&mut tx, administrator, &action, &ns.name, summary).await?;
                tx.commit().await?;
                Ok(None)
            }
            PermissionMutation::CreateTeam {
                org_id,
                name,
                description,
            } => {
                if name == "developers" || crate::namespace::package_scope(&name)?.is_some() {
                    return Err(WebError::BadRequest("invalid or reserved team name".into()).into());
                }
                let (mut tx, ns) = self.begin_org_write(administrator, org_id, false).await?;
                let id = sqlx::query!(
                    "INSERT INTO teams (org_id, name, description) VALUES (?, ?, ?)",
                    org_id,
                    name,
                    description
                )
                .execute(&mut *tx)
                .await?
                .last_insert_id() as i64;
                audit(&mut tx, administrator, &action, &ns.name, summary).await?;
                tx.commit().await?;
                Ok(Some(id))
            }
            PermissionMutation::DeleteTeam { team_id } => {
                let team = sqlx::query!("SELECT org_id, name FROM teams WHERE id = ?", team_id)
                    .fetch_optional(&self.pool)
                    .await?
                    .ok_or_else(|| WebError::NotFound("team not found".into()))?;
                if team.name == "developers" {
                    return Err(WebError::Forbidden(
                        "the developers team cannot be deleted".into(),
                    )
                    .into());
                }
                let (mut tx, ns) = self
                    .begin_org_write(administrator, team.org_id, false)
                    .await?;
                sqlx::query!(
                    "DELETE FROM teams WHERE id = ? AND org_id = ?",
                    team_id,
                    team.org_id
                )
                .execute(&mut *tx)
                .await?;
                audit(&mut tx, administrator, &action, &ns.name, summary).await?;
                tx.commit().await?;
                Ok(None)
            }
            PermissionMutation::TeamMember {
                team_id,
                user_id,
                add,
            } => {
                let org_id = sqlx::query_scalar!("SELECT org_id FROM teams WHERE id = ?", team_id)
                    .fetch_optional(&self.pool)
                    .await?
                    .ok_or_else(|| WebError::NotFound("team not found".into()))?;
                let (mut tx, ns) = self.begin_org_write(administrator, org_id, false).await?;
                let team = sqlx::query_scalar!(
                    "SELECT id FROM teams WHERE id = ? AND org_id = ?",
                    team_id,
                    org_id
                )
                .fetch_optional(&mut *tx)
                .await?;
                if team.is_none() {
                    return Err(WebError::NotFound("team not found".into()).into());
                }
                if add {
                    let member = sqlx::query_scalar!(
                        "SELECT user_id FROM org_members WHERE org_id = ? AND user_id = ?",
                        org_id,
                        user_id
                    )
                    .fetch_optional(&mut *tx)
                    .await?;
                    if member.is_none() {
                        return Err(WebError::Forbidden(
                            "team membership requires current organization membership".into(),
                        )
                        .into());
                    }
                    sqlx::query!(
                        "INSERT IGNORE INTO team_members (team_id, user_id) VALUES (?, ?)",
                        team_id,
                        user_id
                    )
                    .execute(&mut *tx)
                    .await?;
                } else {
                    sqlx::query!(
                        "DELETE FROM team_members WHERE team_id = ? AND user_id = ?",
                        team_id,
                        user_id
                    )
                    .execute(&mut *tx)
                    .await?;
                }
                audit(&mut tx, administrator, &action, &ns.name, summary).await?;
                tx.commit().await?;
                Ok(None)
            }
        }
    }
}

pub(super) async fn require_local_user(tx: &mut Transaction<'_, MySql>, id: i64) -> Result<()> {
    let user = sqlx::query_scalar!(
        "SELECT id FROM users WHERE id = ? AND upstream_name = ''",
        id
    )
    .fetch_optional(&mut **tx)
    .await?;
    if user.is_none() {
        return Err(WebError::BadRequest("a local authenticated user is required".into()).into());
    }
    Ok(())
}

pub(super) async fn ensure_personal_writer(
    tx: &mut Transaction<'_, MySql>,
    package_id: i64,
) -> Result<()> {
    let count = sqlx::query_scalar!("SELECT COUNT(*) FROM package_user_permissions p JOIN users u ON u.id = p.user_id AND u.upstream_name = '' WHERE p.package_id = ? AND p.permission = 'write'", package_id).fetch_one(&mut **tx).await?;
    if count == 0 {
        return Err(
            WebError::Conflict("at least one local write collaborator must remain".into()).into(),
        );
    }
    Ok(())
}

pub(super) async fn bump_revision(tx: &mut Transaction<'_, MySql>, package_id: i64) -> Result<()> {
    sqlx::query!(
        "UPDATE packages SET revision = revision + 1 WHERE id = ?",
        package_id
    )
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub(super) async fn audit(
    tx: &mut Transaction<'_, MySql>,
    actor: &Administrator,
    action: &str,
    target: &str,
    summary: serde_json::Value,
) -> Result<()> {
    let (user_id, kind, request_id) = match actor {
        Administrator::User(actor) => (Some(actor.user_id), "user", actor.request_id.clone()),
        Administrator::Operator => (None, "operator", uuid::Uuid::new_v4().to_string()),
    };
    let summary = serde_json::to_string(&summary)?;
    sqlx::query!("INSERT INTO audit_events (actor_user_id, actor_kind, action, target, summary, request_id) VALUES (?, ?, ?, ?, ?, ?)", user_id, kind, action, target, summary, request_id).execute(&mut **tx).await?;
    Ok(())
}

fn user_actor(actor: &Administrator) -> Result<&Actor> {
    match actor {
        Administrator::User(actor) => Ok(actor),
        Administrator::Operator => {
            Err(WebError::Forbidden("a package actor is required".into()).into())
        }
    }
}

fn validate_permission(permission: Option<&str>) -> Result<()> {
    if permission.is_some_and(|value| !matches!(value, "read" | "write")) {
        return Err(WebError::BadRequest("invalid package permission".into()).into());
    }
    Ok(())
}
