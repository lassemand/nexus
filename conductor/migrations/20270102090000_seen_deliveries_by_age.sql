-- Handled deliveries are forgotten by age, no longer at 1000 rows (NEX-405):
-- the webhook topic can be read again from up to 7 days back.
CREATE INDEX IF NOT EXISTS seen_deliveries_seen_at ON seen_deliveries (seen_at);
DROP INDEX IF EXISTS seen_deliveries_seq;
