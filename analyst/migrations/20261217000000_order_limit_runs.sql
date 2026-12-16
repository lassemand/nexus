-- The order-limit Jobs (NEX-350): Claude Code studies a company's past order
-- announcements and proposes its order limits. A sibling of profile_runs, so
-- an order-limit run never counts as a profile success.
CREATE TABLE order_limit_runs (
    id                  BIGSERIAL   PRIMARY KEY,
    ticker              TEXT        NOT NULL,
    exchange_mic        TEXT        NOT NULL,
    trigger             TEXT        NOT NULL CHECK (trigger IN ('enabled', 'report', 'manual', 'retry')),
    -- a report's fiscal period, else 'day:<publish day>'; fires once per key
    trigger_key         TEXT,
    -- a report that arrived while this run was running: queued as its own
    -- report run when this one ends
    follow_up_key       TEXT,
    attempt             INTEGER     NOT NULL DEFAULT 1 CHECK (attempt BETWEEN 1 AND 3),
    retry_of            BIGINT REFERENCES order_limit_runs (id),
    status              TEXT        NOT NULL DEFAULT 'queued'
        CHECK (status IN ('queued', 'running', 'succeeded', 'no_limits', 'rejected', 'failed',
                          'timed_out', 'cancelled')),
    detail              TEXT,
    uploads             INTEGER     NOT NULL DEFAULT 0,
    limit_version_id    BIGINT REFERENCES order_limit_versions (id),
    job_name            TEXT,
    upload_token_hash   TEXT,
    image               TEXT,
    claude_code_version TEXT,
    model               TEXT,
    cpu_seconds         DOUBLE PRECISION,
    memory_peak_bytes   BIGINT,
    wall_seconds        DOUBLE PRECISION,
    claude_seconds      DOUBLE PRECISION,
    turns               INTEGER,
    input_tokens        BIGINT,
    output_tokens       BIGINT,
    failure_reason      TEXT,
    rate_limited_count  INTEGER     NOT NULL DEFAULT 0,
    queued_at           TIMESTAMPTZ NOT NULL,
    started_at          TIMESTAMPTZ NOT NULL,
    run_after           TIMESTAMPTZ NOT NULL,
    finished_at         TIMESTAMPTZ
);

-- At most one queued or running run per company.
CREATE UNIQUE INDEX order_limit_runs_one_active
    ON order_limit_runs (ticker, exchange_mic) WHERE status IN ('queued', 'running');
-- A report queues one run, whatever its language versions.
CREATE UNIQUE INDEX order_limit_runs_trigger_once
    ON order_limit_runs (ticker, exchange_mic, trigger, trigger_key) WHERE trigger_key IS NOT NULL;
CREATE UNIQUE INDEX order_limit_runs_token_idx
    ON order_limit_runs (upload_token_hash) WHERE upload_token_hash IS NOT NULL;

-- The Job's gzip transcript, cleared 30 days after the run ended.
CREATE TABLE order_limit_transcripts (
    run_id     BIGINT      PRIMARY KEY REFERENCES order_limit_runs (id),
    transcript BYTEA       NOT NULL,
    truncated  BOOLEAN     NOT NULL,
    created_at TIMESTAMPTZ NOT NULL
);

-- "No limits": the agent found no usable link between orders and the price.
ALTER TABLE order_companies
    ADD COLUMN declined_at     TIMESTAMPTZ,
    ADD COLUMN declined_reason TEXT;
ALTER TABLE order_limit_versions DROP CONSTRAINT order_limit_versions_status_check;
ALTER TABLE order_limit_versions ADD CONSTRAINT order_limit_versions_status_check
    CHECK (status IN ('active', 'superseded', 'rejected', 'held', 'removed', 'withdrawn'));
