-- Why a preparation or profile run failed, when the Job said so in a machine-readable
-- way (NEX-330). `rate_limited`: Claude Code ended on a usage or rate limit of the
-- Claude subscription. NULL for every other run, failed or not.

ALTER TABLE prep_runs
    ADD COLUMN failure_reason TEXT CHECK (failure_reason IN ('rate_limited'));

ALTER TABLE profile_runs
    ADD COLUMN failure_reason TEXT CHECK (failure_reason IN ('rate_limited'));

COMMENT ON COLUMN prep_runs.failure_reason IS
    'Why the run failed, as the Job reported it: rate_limited (a Claude usage or rate limit). NULL otherwise.';
COMMENT ON COLUMN profile_runs.failure_reason IS
    'Why the run failed, as the Job reported it: rate_limited (a Claude usage or rate limit). NULL otherwise.';
