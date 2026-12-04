-- Telegram alerts through t69: one API key per user.
CREATE TABLE notify_t69 (
    user_id    uuid PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    api_key    text NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT now()
);

-- A rule fires when its condition becomes true and again only after it has cleared.
ALTER TABLE alert_rules ADD COLUMN active bool NOT NULL DEFAULT false;

-- Web Push is not built; rules deliver to Telegram.
ALTER TABLE alert_rules ALTER COLUMN channels SET DEFAULT '{telegram}';
UPDATE alert_rules SET channels = '{telegram}' WHERE channels = '{web_push}';
