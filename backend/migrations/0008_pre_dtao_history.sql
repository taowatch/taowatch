-- History now reaches back before dTAO launch (raw-storage snapshots and activity read off state
-- changes). Run the backfill once more: points already stored are skipped.
UPDATE backfill_jobs SET status = 'queued', updated_at = now() WHERE status IN ('done', 'error') AND plan <> 'none';
