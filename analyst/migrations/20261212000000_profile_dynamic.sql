-- Dynamic profile refreshes (NEX-319): the phase each company runs at inside
-- the refresh interval, runs queued for a later time, and the uniqueness the
-- scheduled and event-driven triggers rely on.

-- A queued run is claimed only once run_after has passed. A catch-up after
-- downtime queues its runs with times spread over the first hours; every other
-- trigger runs at once (run_after = queued_at).
ALTER TABLE profile_runs ADD COLUMN run_after TIMESTAMPTZ;
UPDATE profile_runs SET run_after = queued_at;
ALTER TABLE profile_runs
    ALTER COLUMN run_after SET NOT NULL,
    ALTER COLUMN run_after SET DEFAULT now();

COMMENT ON COLUMN profile_runs.run_after IS
    'A queued run is started no earlier than this instant (a catch-up after downtime spreads its runs).';

DROP INDEX profile_runs_queue_idx;
CREATE INDEX profile_runs_queue_idx ON profile_runs (run_after, id) WHERE status = 'queued';

-- One queued or running dynamic run per company, and one section run per
-- company and section.
CREATE UNIQUE INDEX profile_runs_one_active_dynamic_idx
    ON profile_runs (ticker, exchange_mic)
    WHERE kind = 'dynamic' AND status IN ('queued', 'running');
CREATE UNIQUE INDEX profile_runs_one_active_section_idx
    ON profile_runs (ticker, exchange_mic, section)
    WHERE kind = 'section' AND status IN ('queued', 'running');

-- An event-driven refresh of a section fires once per company, section and day
-- (trigger_key is the UTC day).
CREATE UNIQUE INDEX profile_runs_event_once_a_day_idx
    ON profile_runs (ticker, exchange_mic, section, trigger_key)
    WHERE trigger = 'event' AND trigger_key IS NOT NULL;

CREATE INDEX profile_runs_dynamic_idx
    ON profile_runs (ticker, exchange_mic, queued_at)
    WHERE kind = 'dynamic' AND status <> 'cancelled';
CREATE INDEX profile_runs_section_success_idx
    ON profile_runs (ticker, exchange_mic, finished_at)
    WHERE kind IN ('dynamic', 'section') AND status = 'succeeded';

-- Where in the refresh interval a company's scheduled runs fall: the day
-- (0 .. interval days - 1) and the minute of the local day inside the daily
-- window. Chosen once, when the company is first scheduled, so adding a company
-- never moves another. A phase that no longer fits the configured interval or
-- window is chosen again.
CREATE TABLE profile_phases (
    ticker       TEXT        NOT NULL,
    exchange_mic TEXT        NOT NULL,
    day          INTEGER     NOT NULL CHECK (day >= 0),
    minute       INTEGER     NOT NULL CHECK (minute >= 0 AND minute <= 1440),
    assigned_at  TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (ticker, exchange_mic)
);

COMMENT ON TABLE profile_phases IS
    'The fixed slot of each company inside the dynamic refresh interval (analyst/README.md, "Dynamic profile refreshes").';
