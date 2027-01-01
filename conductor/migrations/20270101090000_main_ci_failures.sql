-- NEX-398: red `CI` runs on main.
-- `main_ci_runs`: the one action taken for a finished run attempt.
-- `action` is `rerun` (the failed jobs were re-run) or `forwarded` (a set was
-- woken, or the Linear issue created or commented on). `settled` is set on a
-- `rerun` row once the re-run's own result has been seen.
CREATE TABLE IF NOT EXISTS main_ci_runs (
    repo          TEXT        NOT NULL,
    run_id        BIGINT      NOT NULL,
    run_attempt   INTEGER     NOT NULL,
    sha           TEXT        NOT NULL,
    action        TEXT        NOT NULL CHECK (action IN ('rerun', 'forwarded')),
    failed_checks TEXT[]      NOT NULL,
    settled       BOOLEAN     NOT NULL DEFAULT FALSE,
    at            TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (repo, run_id, run_attempt)
);

-- `main_ci_failures`: who a confirmed failure was handed to, either a set
-- (`set_slug`) or a Linear issue (`issue_id`, chosen before the issue is
-- created, so a retry never creates a second one; `issue_identifier` is set
-- once Linear has it). `sha`, `run_id`, `run_number` and `failed_checks` are
-- the last red run reported to it. `green_at` is set when main turned green
-- after it, and cleared by the next red run. At most one is open per
-- repository.
CREATE TABLE IF NOT EXISTS main_ci_failures (
    id               BIGSERIAL   PRIMARY KEY,
    repo             TEXT        NOT NULL,
    sha              TEXT        NOT NULL,
    run_id           BIGINT      NOT NULL,
    run_number       BIGINT      NOT NULL,
    failed_checks    TEXT[]      NOT NULL,
    set_slug         TEXT,
    issue_id         UUID,
    issue_identifier TEXT,
    created_at       TIMESTAMPTZ NOT NULL,
    green_at         TIMESTAMPTZ,
    closed_at        TIMESTAMPTZ,
    CHECK ((set_slug IS NULL) <> (issue_id IS NULL))
);

CREATE UNIQUE INDEX IF NOT EXISTS main_ci_failures_open
    ON main_ci_failures (repo)
    WHERE closed_at IS NULL;
