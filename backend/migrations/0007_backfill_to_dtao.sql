-- Backfill v3: walk every wallet back to dTAO launch and find events (including automatic
-- claims) from account changes, with far fewer archive calls.
--
-- snapshots.nonce: the coldkey's nonce at that block. With `free` it tells whether the wallet
-- acted (or received TAO) between two snapshots, so quiet stretches cost no archive reads.
ALTER TABLE snapshots ADD COLUMN nonce bigint;
-- backfill_jobs.from_block: oldest block searched for events (the last block before dTAO, once
-- the walk back reaches it).
ALTER TABLE backfill_jobs ADD COLUMN from_block bigint;
-- Run every wallet once more: stored points are skipped, only missing ones and events are read.
UPDATE backfill_jobs SET status = 'queued', last_error = NULL, updated_at = now() WHERE plan <> 'none' AND status <> 'running';
