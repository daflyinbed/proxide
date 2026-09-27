CREATE TABLE namespaces (
  id BIGINT AUTO_INCREMENT PRIMARY KEY,
  name VARCHAR(256) CHARACTER SET ascii COLLATE ascii_bin NOT NULL UNIQUE,
  org_id BIGINT DEFAULT NULL UNIQUE,
  user_id BIGINT DEFAULT NULL UNIQUE,
  disabled BOOLEAN NOT NULL DEFAULT FALSE,
  CONSTRAINT ck_namespace_owner CHECK ((org_id IS NULL) <> (user_id IS NULL)),
  CONSTRAINT fk_namespace_org FOREIGN KEY (org_id) REFERENCES organizations(id) ON DELETE RESTRICT,
  CONSTRAINT fk_namespace_user FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE RESTRICT
);

CREATE TABLE namespace_policy (
  id BIGINT PRIMARY KEY,
  digest VARCHAR(64) CHARACTER SET ascii COLLATE ascii_bin NOT NULL,
  scopes JSON NOT NULL,
  revision BIGINT NOT NULL DEFAULT 1,
  CONSTRAINT ck_namespace_policy_singleton CHECK (id = 1)
);

ALTER TABLE packages
  ADD COLUMN namespace_id BIGINT DEFAULT NULL,
  ADD COLUMN revision BIGINT NOT NULL DEFAULT 1,
  ADD COLUMN origin VARCHAR(16) GENERATED ALWAYS AS (IF(source IS NULL, 'local', 'upstream')) STORED,
  ADD CONSTRAINT fk_package_namespace FOREIGN KEY (namespace_id) REFERENCES namespaces(id) ON DELETE RESTRICT,
  ADD CONSTRAINT ck_package_namespace CHECK ((source IS NULL AND namespace_id IS NOT NULL AND scope IS NOT NULL) OR (source IS NOT NULL AND namespace_id IS NULL AND access = 'public')),
  ADD CONSTRAINT ck_package_access CHECK (access IN ('public', 'restricted'));

CREATE TABLE package_user_permissions (
  package_id BIGINT NOT NULL,
  user_id BIGINT NOT NULL,
  permission VARCHAR(16) NOT NULL,
  PRIMARY KEY (package_id, user_id),
  CONSTRAINT ck_user_permission CHECK (permission IN ('read', 'write')),
  CONSTRAINT fk_user_permission_package FOREIGN KEY (package_id) REFERENCES packages(id) ON DELETE CASCADE,
  CONSTRAINT fk_user_permission_user FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE RESTRICT
);

CREATE TABLE audit_events (
  id BIGINT AUTO_INCREMENT PRIMARY KEY,
  actor_user_id BIGINT DEFAULT NULL,
  actor_kind VARCHAR(16) NOT NULL,
  action VARCHAR(64) NOT NULL,
  target VARCHAR(512) NOT NULL,
  summary JSON NOT NULL,
  request_id VARCHAR(64) NOT NULL,
  created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
);

CREATE VIEW package_acl AS
SELECT package_id, user_id, MAX(can_write) AS can_write
FROM (
  SELECT p.id AS package_id, om.user_id, IF(ptp.permission = 'write', 1, 0) AS can_write
  FROM packages p
  JOIN namespaces n ON n.id = p.namespace_id AND n.disabled = FALSE
  JOIN teams t ON t.org_id = n.org_id
  JOIN package_team_permissions ptp ON ptp.package_id = p.id AND ptp.team_id = t.id
  JOIN team_members tm ON tm.team_id = t.id
  JOIN org_members om ON om.org_id = n.org_id AND om.user_id = tm.user_id
  JOIN users u ON u.id = om.user_id AND u.upstream_name = ''
  WHERE p.source IS NULL AND BINARY p.scope = BINARY n.name AND ptp.permission IN ('read', 'write')
  UNION ALL
  SELECT p.id, up.user_id, IF(up.permission = 'write', 1, 0)
  FROM packages p
  JOIN namespaces n ON n.id = p.namespace_id AND n.user_id IS NOT NULL AND n.disabled = FALSE
  JOIN package_user_permissions up ON up.package_id = p.id
  JOIN users u ON u.id = up.user_id AND u.upstream_name = ''
  WHERE p.source IS NULL AND BINARY p.scope = BINARY n.name
) permissions
GROUP BY package_id, user_id;
