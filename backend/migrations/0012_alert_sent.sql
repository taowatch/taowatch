-- What a rule has alerted on and that has not cleared since (see core/src/alerts.rs).
ALTER TABLE alert_rules ADD COLUMN sent text[] NOT NULL DEFAULT '{}';
