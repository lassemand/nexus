-- NEX-296: a posted GitHub review reaches the author once.
-- One row per (pull request, review) that was queued as `review_feedback`, in
-- the same transaction as the queued event, so a retry or a restart never
-- sends it twice.
CREATE TABLE IF NOT EXISTS review_feedback_sent (
    repo      TEXT        NOT NULL,
    pr_number BIGINT      NOT NULL,
    review_id BIGINT      NOT NULL,
    at        TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (repo, pr_number, review_id)
);
