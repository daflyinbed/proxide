DROP VIEW package_acl;
DROP TABLE audit_events;
DROP TABLE package_user_permissions;
ALTER TABLE packages
  DROP CHECK ck_package_access,
  DROP CHECK ck_package_namespace,
  DROP FOREIGN KEY fk_package_namespace,
  DROP COLUMN namespace_id,
  DROP COLUMN revision,
  DROP COLUMN origin;
DROP TABLE namespace_policy;
DROP TABLE namespaces;
