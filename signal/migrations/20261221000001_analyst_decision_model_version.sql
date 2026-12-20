-- NEX-365: the model version of each analyst decision, from `AnalystDecision`
-- fields 17 and 18. NULL for rows from before this change and for an older
-- analyst's decisions that ran a kernel (shown as 'unknown'); '' and 0 for a
-- decision without a kernel.

ALTER TABLE analyst_decisions
    ADD COLUMN agent_version TEXT,
    ADD COLUMN input_version INTEGER;

CREATE INDEX analyst_decisions_model_version_idx
    ON analyst_decisions (agent_version, input_version);
