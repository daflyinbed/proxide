UPDATE package_versions
SET padding_version = CONCAT(
  LPAD(CAST(SUBSTRING(padding_version, 1, 20) AS UNSIGNED), GREATEST(16, CHAR_LENGTH(CAST(SUBSTRING(padding_version, 1, 20) AS UNSIGNED))), '0'),
  LPAD(CAST(SUBSTRING(padding_version, 21, 20) AS UNSIGNED), GREATEST(16, CHAR_LENGTH(CAST(SUBSTRING(padding_version, 21, 20) AS UNSIGNED))), '0'),
  LPAD(CAST(SUBSTRING(padding_version, 41, 20) AS UNSIGNED), GREATEST(16, CHAR_LENGTH(CAST(SUBSTRING(padding_version, 41, 20) AS UNSIGNED))), '0')
)
WHERE CHAR_LENGTH(padding_version) = 60;

ALTER TABLE package_versions
  DROP INDEX idx_pkg_version_order,
  ADD INDEX idx_pkg_id_pv_pre_rel_ver (package_id, padding_version, is_pre_release, version);
