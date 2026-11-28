-- NEX-295: conductor acts on finished CI of a pull request.
-- One row per head of a pull request that conductor has acted on, so a
-- duplicate webhook, the poll or a restart never repeats a move or a wake-up.
-- `action` is `promoted`, `woken_failed`, `woken_passed` or `not_promotable`.
CREATE TABLE IF NOT EXISTS pr_checks_actions (
    repo      TEXT        NOT NULL,
    pr_number BIGINT      NOT NULL,
    head_sha  TEXT        NOT NULL,
    action    TEXT        NOT NULL,
    at        TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (repo, pr_number, head_sha)
);

-- When conductor last saw each issue enter its current Linear state, from the
-- state-change webhook.
CREATE TABLE IF NOT EXISTS issue_state_entered (
    issue_id   TEXT        PRIMARY KEY,
    state_name TEXT        NOT NULL,
    entered_at TIMESTAMPTZ NOT NULL
);

-- Head SHAs a review sent back; such a head is never promoted again.
ALTER TABLE review_state ADD COLUMN IF NOT EXISTS sent_back_heads TEXT[] NOT NULL DEFAULT '{}';
