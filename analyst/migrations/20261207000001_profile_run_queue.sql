-- The profile run queue (NEX-318): a run is queued by a trigger, claimed by the
-- profile scheduler (queued -> running) when a slot is free, and ends as
-- succeeded, failed, timed_out, or cancelled (never launched).

ALTER TABLE profile_runs
    DROP CONSTRAINT profile_runs_status_check,
    DROP CONSTRAINT profile_runs_finished_when_closed;

ALTER TABLE profile_runs
    ADD COLUMN queued_at   TIMESTAMPTZ,
    ADD COLUMN trigger_key TEXT;

UPDATE profile_runs SET queued_at = started_at;

ALTER TABLE profile_runs
    ALTER COLUMN queued_at SET NOT NULL,
    ALTER COLUMN queued_at SET DEFAULT now(),
    ADD CONSTRAINT profile_runs_status_check
        CHECK (status IN ('queued', 'running', 'succeeded', 'failed', 'timed_out', 'cancelled')),
    ADD CONSTRAINT profile_runs_finished_when_closed
        CHECK ((status IN ('queued', 'running')) = (finished_at IS NULL));

COMMENT ON COLUMN profile_runs.queued_at IS 'When a trigger queued the run.';
COMMENT ON COLUMN profile_runs.started_at IS
    'When the run started: the queue time while queued, the launch time once running. started_at to finished_at is the run''s own duration.';
COMMENT ON COLUMN profile_runs.trigger_key IS
    'Makes a trigger fire once: the fiscal year of an annual_report run.';

CREATE UNIQUE INDEX profile_runs_one_active_static_idx
    ON profile_runs (ticker, exchange_mic)
    WHERE kind = 'static' AND status IN ('queued', 'running');
CREATE UNIQUE INDEX profile_runs_annual_report_once_idx
    ON profile_runs (ticker, exchange_mic, trigger_key)
    WHERE trigger = 'annual_report' AND trigger_key IS NOT NULL;
CREATE INDEX profile_runs_queue_idx ON profile_runs (queued_at, id) WHERE status = 'queued';
CREATE INDEX profile_runs_running_idx ON profile_runs (id) WHERE status = 'running';
CREATE INDEX profile_runs_static_success_idx
    ON profile_runs (ticker, exchange_mic, finished_at)
    WHERE kind = 'static' AND status = 'succeeded';
