-- NEX-395: reviews of Dependabot's major updates, which have no Linear issue.
-- One row per reviewed head, kept: the primary key is what makes "at most one
-- review per head" hold, also after the review is over.
CREATE TABLE IF NOT EXISTS dependency_reviews (
    repo          TEXT        NOT NULL,
    pr_number     BIGINT      NOT NULL,
    head_sha      TEXT        NOT NULL,
    head_ref      TEXT        NOT NULL,
    pr_url        TEXT        NOT NULL,
    -- What CI said is updated: [{name, old, new, update}].
    dependencies  JSONB       NOT NULL,
    pr_body       TEXT        NOT NULL,
    -- 'waiting' until its set is queued, 'running' until its verdict is
    -- handled, then 'done'.
    state         TEXT        NOT NULL DEFAULT 'waiting'
                              CHECK (state IN ('waiting', 'running', 'done')),
    outcome       TEXT        CHECK (outcome IN ('approve', 'changes_requested', 'failed')),
    review_id     BIGINT,
    -- Why a 'failed' review failed.
    reason        TEXT,
    created_at    TIMESTAMPTZ NOT NULL,
    started_at    TIMESTAMPTZ,
    finished_at   TIMESTAMPTZ,
    -- Set when a newer head was accepted before this review was over.
    superseded_at TIMESTAMPTZ,
    PRIMARY KEY (repo, pr_number, head_sha)
);

-- The review set is named by the pull request, so its heads take turns.
CREATE UNIQUE INDEX IF NOT EXISTS dependency_reviews_running
    ON dependency_reviews (repo, pr_number) WHERE state = 'running';
