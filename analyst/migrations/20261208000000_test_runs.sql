-- Test runs (NEX-314): a company's latest released report replayed as if it were
-- about to be released, using only information from before a cutoff. The
-- results emulate the past, so they live in tables of their own and never in
-- decisions, sim_trades, report_targets or any Kafka topic.

CREATE TABLE test_runs (
    id              BIGSERIAL   PRIMARY KEY,
    ticker          TEXT        NOT NULL,
    exchange_mic    TEXT        NOT NULL,
    status          TEXT        NOT NULL DEFAULT 'queued'
        CHECK (status IN ('queued', 'preparing', 'rejected', 'failed', 'deciding', 'simulating', 'done')),
    news_id         TEXT        NOT NULL,
    lang            TEXT        NOT NULL,
    report_kind     TEXT        NOT NULL CHECK (report_kind IN ('interim', 'annual')),
    fiscal_period   TEXT,
    published_at    TIMESTAMPTZ NOT NULL,
    cutoff          TIMESTAMPTZ NOT NULL,
    web_allowed     BOOLEAN     NOT NULL DEFAULT true,
    web_urls        JSONB       NOT NULL DEFAULT '[]',
    lookahead_flags JSONB       NOT NULL DEFAULT '[]',
    error           TEXT,
    kernel_id       BIGINT      REFERENCES kernels (id) ON DELETE RESTRICT,
    created_at      TIMESTAMPTZ NOT NULL,
    preparing_at    TIMESTAMPTZ,
    deciding_at     TIMESTAMPTZ,
    simulating_at   TIMESTAMPTZ,
    finished_at     TIMESTAMPTZ
);

COMMENT ON TABLE test_runs IS
    'One row per test run: the company''s latest released report replayed with only information from before the cutoff. Not live data.';
COMMENT ON COLUMN test_runs.news_id IS 'MFN news id of the replayed report; its text is fetched only after the test kernel is accepted.';
COMMENT ON COLUMN test_runs.cutoff IS 'published_at minus PREP_LEAD: nothing published after it may be used.';
COMMENT ON COLUMN test_runs.web_allowed IS
    'The prep agent keeps web access in a test run, so its expectations may contain look-ahead that dates cannot reveal.';
COMMENT ON COLUMN test_runs.web_urls IS
    'Every WebSearch and WebFetch call of the run, from its transcript: [{tool, url, query, flagged, reason}].';
COMMENT ON COLUMN test_runs.lookahead_flags IS
    'The web_urls entries whose page or result is visibly dated after the cutoff.';
COMMENT ON COLUMN test_runs.created_at IS 'When the run was queued; preparing_at, deciding_at, simulating_at and finished_at time each step.';

CREATE INDEX test_runs_status_idx ON test_runs (status) WHERE status IN ('queued', 'preparing', 'deciding', 'simulating');
CREATE INDEX test_runs_company_idx ON test_runs (ticker, exchange_mic, created_at DESC);

ALTER TABLE prep_runs
    ALTER COLUMN target_id DROP NOT NULL,
    ADD COLUMN test_run_id BIGINT REFERENCES test_runs (id) ON DELETE RESTRICT,
    ADD CONSTRAINT prep_runs_target_xor_test CHECK ((target_id IS NULL) <> (test_run_id IS NULL));

ALTER TABLE kernels
    ALTER COLUMN target_id DROP NOT NULL,
    ADD COLUMN test_run_id BIGINT REFERENCES test_runs (id) ON DELETE RESTRICT,
    ADD CONSTRAINT kernels_target_xor_test CHECK ((target_id IS NULL) <> (test_run_id IS NULL));

COMMENT ON COLUMN prep_runs.test_run_id IS 'Set for the preparation of a test run, which has no report target.';
COMMENT ON COLUMN kernels.test_run_id IS
    'Set for the kernel of a test run, which has no report target. Stored as spent (accepted) or rejected, never as a target''s accepted kernel.';

CREATE UNIQUE INDEX prep_runs_test_run_idx ON prep_runs (test_run_id) WHERE test_run_id IS NOT NULL;
CREATE UNIQUE INDEX kernels_test_run_idx ON kernels (test_run_id) WHERE test_run_id IS NOT NULL;

CREATE TABLE test_decisions (
    test_run_id   BIGINT      PRIMARY KEY REFERENCES test_runs (id) ON DELETE RESTRICT,
    kernel_id     BIGINT      REFERENCES kernels (id) ON DELETE RESTRICT,
    decision      TEXT        NOT NULL CHECK (decision IN ('buy', 'no_buy', 'abstain', 'kernel_error')),
    reason        TEXT,
    metrics       JSONB       NOT NULL DEFAULT '[]',
    drivers       JSONB       NOT NULL DEFAULT '[]',
    kernel_micros BIGINT      CHECK (kernel_micros IS NULL OR kernel_micros >= 0),
    error         TEXT,
    decided_at    TIMESTAMPTZ NOT NULL
);

COMMENT ON TABLE test_decisions IS 'What the test kernel decided on the replayed report: the test counterpart of decisions.';

CREATE TABLE test_trades (
    id               BIGSERIAL   PRIMARY KEY,
    test_run_id      BIGINT      NOT NULL UNIQUE REFERENCES test_runs (id) ON DELETE RESTRICT,
    decision         TEXT        NOT NULL CHECK (decision IN ('buy', 'no_buy', 'abstain')),
    status           TEXT        NOT NULL
        CHECK (status IN ('closed', 'no_bar', 'no_history', 'calendar_unknown', 'invalid_entry', 'bars_error')),
    price_kind       TEXT        CHECK (price_kind IN ('trade', 'bid_ask')),
    entry_planned_at TIMESTAMPTZ,
    entry_at         TIMESTAMPTZ,
    entry_price      NUMERIC,
    exit_planned_at  TIMESTAMPTZ,
    exit_at          TIMESTAMPTZ,
    exit_price       NUMERIC,
    pnl_per_share    NUMERIC,
    pnl_pct          NUMERIC(14, 4),
    detail           TEXT,
    created_at       TIMESTAMPTZ NOT NULL
);

COMMENT ON TABLE test_trades IS
    'The simulated trade of a test decision from historical 1-minute bars: entry at the high (ask high) of the entry minute, exit at the low (bid low). Per share, no fees; shadow decisions (no_buy, abstain) are simulated too, as live.';
COMMENT ON COLUMN test_trades.entry_at IS 'Start of the bar the entry price comes from.';
COMMENT ON COLUMN test_trades.exit_at IS 'Start of the bar the exit price comes from.';

CREATE TABLE test_observations (
    id          BIGSERIAL   PRIMARY KEY,
    trade_id    BIGINT      NOT NULL REFERENCES test_trades (id) ON DELETE CASCADE,
    horizon     TEXT        NOT NULL,
    planned_at  TIMESTAMPTZ,
    observed_at TIMESTAMPTZ,
    price       NUMERIC,
    pnl_pct     NUMERIC(14, 4),
    status      TEXT        NOT NULL CHECK (status IN ('observed', 'no_bar', 'beyond_close')),
    UNIQUE (trade_id, horizon)
);

COMMENT ON COLUMN test_observations.price IS 'The low (bid low) of the horizon''s minute.';
