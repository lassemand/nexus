-- NEX-386: the queue of architect jobs, which file one Linear ticket each.
-- At most one job per (dedupe_key, subject, kind). `dedupe_key` names the
-- ticket (`dependabot-pr-<n>`); `subject` is the head SHA the job is about
-- (a run id for kinds without a head).
CREATE TABLE IF NOT EXISTS architect_jobs (
    id               BIGSERIAL   PRIMARY KEY,
    dedupe_key       TEXT        NOT NULL,
    kind             TEXT        NOT NULL,
    subject          TEXT        NOT NULL,
    repo             TEXT        NOT NULL,
    pr_number        BIGINT      NOT NULL,
    state            TEXT        NOT NULL DEFAULT 'queued'
                                 CHECK (state IN ('queued', 'running', 'done', 'failed')),
    attempts         INTEGER     NOT NULL DEFAULT 0,
    not_before       TIMESTAMPTZ NOT NULL,
    issue_identifier TEXT,
    note             TEXT,
    created_at       TIMESTAMPTZ NOT NULL,
    updated_at       TIMESTAMPTZ NOT NULL
);

CREATE UNIQUE INDEX IF NOT EXISTS architect_jobs_once
    ON architect_jobs (dedupe_key, subject, kind);

CREATE INDEX IF NOT EXISTS architect_jobs_open
    ON architect_jobs (state, not_before)
    WHERE state IN ('queued', 'running');
