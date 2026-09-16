ALTER TABLE package_versions
  DROP INDEX idx_pkg_version_order,
  DROP COLUMN prerelease_rank,
  ADD INDEX idx_pkg_version_order (package_id, padding_version ASC, is_pre_release DESC, id ASC);
