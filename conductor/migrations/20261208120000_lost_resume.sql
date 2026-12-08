-- NEX-323: a turn lost to a pod restart or a vanished tmux session is resumed.
--
-- `priority` puts a resume ahead of everything else queued for its set:
-- delivery order is `priority DESC, id`.
ALTER TABLE pending_events ADD COLUMN IF NOT EXISTS priority SMALLINT NOT NULL DEFAULT 0;

DROP INDEX IF EXISTS pending_events_group_order;
CREATE INDEX IF NOT EXISTS pending_events_group_order
    ON pending_events (group_slug, priority DESC, id);

-- Resumes counted per set and issue (or pull request, for a comment). Reset
-- when a turn for the issue completes, or a new task for it arrives.
CREATE TABLE IF NOT EXISTS lost_resumes (
    group_slug     TEXT        NOT NULL REFERENCES session_groups(slug) ON DELETE CASCADE,
    issue          TEXT        NOT NULL,
    attempts       INTEGER     NOT NULL,
    last_cause     TEXT        NOT NULL,
    limit_notified BOOLEAN     NOT NULL DEFAULT FALSE,
    updated_at     TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (group_slug, issue)
);

-- Linear comments about lost runs, written in the transaction that records the
-- loss and posted afterwards, so a crash in between loses none and posts none
-- twice.
CREATE TABLE IF NOT EXISTS recovery_notices (
    id         BIGSERIAL   PRIMARY KEY,
    issue      TEXT        NOT NULL,
    body       TEXT        NOT NULL,
    created_at TIMESTAMPTZ NOT NULL
);
