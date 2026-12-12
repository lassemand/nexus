-- One shared pause of every Claude Job (NEX-335). When a Job ends on a usage or rate limit of
-- the Claude subscription, the analyst starts no new preparation, test or profile Job until
-- `paused_until`, then lets one probe through. One row, id 1.

CREATE TABLE claude_pause (
    id               SMALLINT    PRIMARY KEY CHECK (id = 1),
    step             INTEGER     NOT NULL DEFAULT 0 CHECK (step >= 0),
    paused_at        TIMESTAMPTZ,
    paused_until     TIMESTAMPTZ,
    probe_started_at TIMESTAMPTZ,
    reason           TEXT,
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT now()
);

INSERT INTO claude_pause (id) VALUES (1);

COMMENT ON TABLE claude_pause IS
    'The shared pause of the analyst''s Claude Jobs after a usage or rate limit. A single row.';
COMMENT ON COLUMN claude_pause.step IS
    'Consecutive rate-limited pauses without a Job that got past the limit; 0 when Jobs run freely. Sets the backoff.';
COMMENT ON COLUMN claude_pause.paused_at IS
    'When the current pause began. A run that started before it and ends rate-limited does not escalate the backoff.';
COMMENT ON COLUMN claude_pause.paused_until IS
    'No new Claude Job starts before this instant; NULL when never paused.';
COMMENT ON COLUMN claude_pause.probe_started_at IS
    'When the one probe Job after a pause was admitted; NULL when none is in flight.';
COMMENT ON COLUMN claude_pause.reason IS 'What started the pause: the kind of run and its id.';

ALTER TABLE profile_runs
    ADD COLUMN rate_limited_count INTEGER NOT NULL DEFAULT 0 CHECK (rate_limited_count >= 0);

COMMENT ON COLUMN profile_runs.rate_limited_count IS
    'How many times this run was put back in the queue because its Job hit a usage or rate limit.';
