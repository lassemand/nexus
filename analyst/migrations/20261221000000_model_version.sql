-- NEX-365: the model version a kernel, a decision and a test run came from.
-- agent_version is the prep image's agent definition ('unknown' for an upload
-- from an older image), input_version the analyst's KERNEL_INPUT_VERSION.
-- NULL on rows from before this change: shown as 'unknown', never backfilled.
-- A decision without a kernel stores '' and 0.

ALTER TABLE kernels ADD COLUMN agent_version TEXT;

ALTER TABLE decisions
    ADD COLUMN agent_version TEXT,
    ADD COLUMN input_version INTEGER;

ALTER TABLE test_runs
    ADD COLUMN agent_version TEXT,
    ADD COLUMN input_version INTEGER;

ALTER TABLE test_decisions ADD COLUMN input_version INTEGER;
