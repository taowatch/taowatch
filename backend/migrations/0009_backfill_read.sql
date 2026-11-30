-- Blocks the backfill already read for a wallet, including those with nothing to store, so a
-- re-run does not read their events again (the archive throttles old blocks' events hard).
CREATE TABLE backfill_read (
    address text   NOT NULL,
    block   bigint NOT NULL,
    PRIMARY KEY (address, block)
);
