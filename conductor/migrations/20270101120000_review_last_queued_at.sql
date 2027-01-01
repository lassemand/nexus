-- When a review was last queued for an issue, by any trigger. The catch-up for
-- missed reviews compares it with the issue's last entry into review; rows
-- from before this column fall back to last_review_at.
ALTER TABLE review_state ADD COLUMN IF NOT EXISTS last_queued_at TIMESTAMPTZ;
