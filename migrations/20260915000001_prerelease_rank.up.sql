ALTER TABLE package_versions
  ADD COLUMN prerelease_rank BIGINT UNSIGNED NOT NULL DEFAULT 0,
  DROP INDEX idx_pkg_version_order,
  ADD INDEX idx_pkg_version_order (package_id, padding_version ASC, is_pre_release DESC, prerelease_rank ASC, id ASC);

WITH RECURSIVE
prereleases AS (
  SELECT id, package_id, padding_version,
    SUBSTRING_INDEX(version, '+', 1) AS version_without_build
  FROM package_versions
  WHERE is_pre_release = TRUE
),
identifiers AS (
  SELECT id, package_id, padding_version,
    SUBSTRING(version_without_build, LOCATE('-', version_without_build) + 1) AS remaining,
    CAST('' AS CHAR(2048) CHARACTER SET utf8mb4) COLLATE utf8mb4_bin AS sort_key
  FROM prereleases
  WHERE LOCATE('-', version_without_build) > 0
  UNION ALL
  SELECT id, package_id, padding_version,
    IF(LOCATE('.', remaining) = 0, '', SUBSTRING(remaining, LOCATE('.', remaining) + 1)),
    CONCAT(sort_key,
      IF(REGEXP_LIKE(SUBSTRING_INDEX(remaining, '.', 1), '^[0-9]+$'),
        CONCAT('0',
          LPAD(CHAR_LENGTH(REPLACE(FORMAT(CAST(SUBSTRING_INDEX(remaining, '.', 1) AS DOUBLE), 0, 'en_US'), ',', '')), 3, '0'),
          REPLACE(FORMAT(CAST(SUBSTRING_INDEX(remaining, '.', 1) AS DOUBLE), 0, 'en_US'), ',', '')),
        CONCAT('1', SUBSTRING_INDEX(remaining, '.', 1))),
      CHAR(0))
  FROM identifiers
  WHERE remaining <> ''
),
ranked AS (
  SELECT id,
    DENSE_RANK() OVER (PARTITION BY package_id, padding_version ORDER BY CAST(sort_key AS BINARY)) - 1 AS prerelease_rank
  FROM identifiers
  WHERE remaining = ''
)
UPDATE package_versions AS pv
JOIN ranked ON ranked.id = pv.id
SET pv.prerelease_rank = ranked.prerelease_rank;
