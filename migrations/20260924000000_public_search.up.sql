CREATE TABLE search_state (
  id BIGINT PRIMARY KEY,
  ready BOOLEAN NOT NULL DEFAULT FALSE,
  paused BOOLEAN NOT NULL DEFAULT TRUE,
  rebuilding BOOLEAN NOT NULL DEFAULT FALSE,
  rebuild_bound BIGINT NOT NULL DEFAULT 0,
  refresh_cursor BIGINT NOT NULL DEFAULT 0,
  refresh_after DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
  CONSTRAINT ck_search_state_singleton CHECK (id = 1)
);
INSERT INTO search_state (id) VALUES (1);

CREATE TABLE search_batches (
  id BIGINT AUTO_INCREMENT PRIMARY KEY,
  package_id BIGINT NOT NULL UNIQUE,
  task_uid BIGINT UNSIGNED DEFAULT NULL,
  created_at DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
  polled_at DATETIME(6) DEFAULT NULL
);

CREATE TABLE search_jobs (
  id BIGINT AUTO_INCREMENT PRIMARY KEY,
  package_id BIGINT NOT NULL,
  batch_id BIGINT DEFAULT NULL,
  attempts INT UNSIGNED NOT NULL DEFAULT 0,
  available_at DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
  created_at DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
  last_error TEXT DEFAULT NULL,
  INDEX idx_search_jobs_pending (batch_id, available_at, id),
  INDEX idx_search_jobs_package (package_id, id),
  CONSTRAINT fk_search_job_batch FOREIGN KEY (batch_id) REFERENCES search_batches(id) ON DELETE SET NULL
);

CREATE TABLE search_requests (
  id BIGINT AUTO_INCREMENT PRIMARY KEY,
  created_at DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6)
);

CREATE TRIGGER namespace_search_update AFTER UPDATE ON namespaces FOR EACH ROW
INSERT INTO search_jobs (package_id)
SELECT id FROM packages WHERE namespace_id = NEW.id
  AND (OLD.disabled <> NEW.disabled OR OLD.name <> NEW.name
    OR NOT (OLD.org_id <=> NEW.org_id) OR NOT (OLD.user_id <=> NEW.user_id));
