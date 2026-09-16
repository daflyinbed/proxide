UPDATE package_versions
SET padding_version = CASE
  WHEN CHAR_LENGTH(padding_version) = 48 THEN CONCAT(
    '0000', SUBSTRING(padding_version, 1, 16),
    '0000', SUBSTRING(padding_version, 17, 16),
    '0000', SUBSTRING(padding_version, 33, 16)
  )
  ELSE COALESCE(CONCAT(
    LPAD(CAST(SUBSTRING_INDEX(REGEXP_SUBSTR(version, '[0-9]+[.][0-9]+[.][0-9]+'), '.', 1) AS UNSIGNED), 20, '0'),
    LPAD(CAST(SUBSTRING_INDEX(SUBSTRING_INDEX(REGEXP_SUBSTR(version, '[0-9]+[.][0-9]+[.][0-9]+'), '.', 2), '.', -1) AS UNSIGNED), 20, '0'),
    LPAD(CAST(SUBSTRING_INDEX(REGEXP_SUBSTR(version, '[0-9]+[.][0-9]+[.][0-9]+'), '.', -1) AS UNSIGNED), 20, '0')
  ), REPEAT('0', 60))
END;

ALTER TABLE package_versions
  DROP INDEX idx_pkg_id_pv_pre_rel_ver,
  ADD INDEX idx_pkg_version_order (package_id, padding_version ASC, is_pre_release DESC, id ASC);
