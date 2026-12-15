-- Per-company order limits (NEX-349): which companies take part, the
-- versioned limits, the checks each version went through, and the cached
-- minute-bar moves after past order announcements.

-- A company takes part only while `enabled`. Disabling keeps the row and its
-- versions; unregistering the company disables it.
CREATE TABLE order_companies (
    ticker          TEXT        NOT NULL,
    exchange_mic    TEXT        NOT NULL,
    enabled         BOOLEAN     NOT NULL,
    enabled_at      TIMESTAMPTZ,
    disabled_at     TIMESTAMPTZ,
    disabled_reason TEXT CHECK (disabled_reason IN ('owner', 'unregistered')),
    updated_at      TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (ticker, exchange_mic),
    CHECK (enabled OR disabled_reason IS NOT NULL)
);

-- One version of a company's limits. A version is never deleted or edited:
-- only its status (and when it changed) moves on.
--
-- status: active     the limits the live path applies
--         superseded replaced by a newer active version
--         rejected   failed its checks (insufficient history included)
--         held       an agent proposal that passed while an override is active
--         removed    an override the owner removed
CREATE TABLE order_limit_versions (
    id                  BIGSERIAL   PRIMARY KEY,
    ticker              TEXT        NOT NULL,
    exchange_mic        TEXT        NOT NULL,
    version             INTEGER     NOT NULL,
    origin              TEXT        NOT NULL CHECK (origin IN ('agent', 'override')),
    currency            TEXT        NOT NULL CHECK (currency ~ '^[A-Z]{3}$'),
    min_firm_value      NUMERIC(30, 4) NOT NULL,
    min_framework_value NUMERIC(30, 4),
    hold_minutes        INTEGER     NOT NULL,
    -- [{"from": "EUR", "rate": "11.42", "as_of": "2026-12-01", "source": "..."}]
    fx_rates            JSONB       NOT NULL DEFAULT '[]',
    rationale           TEXT        NOT NULL,
    sources             JSONB       NOT NULL DEFAULT '[]',
    proposed_by         TEXT,
    created_at          TIMESTAMPTZ NOT NULL,
    status              TEXT        NOT NULL
        CHECK (status IN ('active', 'superseded', 'rejected', 'held', 'removed')),
    status_changed_at   TIMESTAMPTZ NOT NULL,
    UNIQUE (ticker, exchange_mic, version),
    FOREIGN KEY (ticker, exchange_mic) REFERENCES order_companies (ticker, exchange_mic)
);

-- At most one active version per company.
CREATE UNIQUE INDEX order_limit_versions_one_active
    ON order_limit_versions (ticker, exchange_mic) WHERE status = 'active';

CREATE FUNCTION order_limit_versions_immutable() RETURNS trigger AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        RAISE EXCEPTION 'order limit versions are never deleted (version %)', OLD.id;
    END IF;
    IF (to_jsonb(NEW) - 'status' - 'status_changed_at')
       IS DISTINCT FROM (to_jsonb(OLD) - 'status' - 'status_changed_at') THEN
        RAISE EXCEPTION 'order limit versions are never edited (version %): only the status changes', OLD.id;
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER order_limit_versions_immutable BEFORE UPDATE OR DELETE ON order_limit_versions
    FOR EACH ROW EXECUTE FUNCTION order_limit_versions_immutable();

-- Every check run of a version. The numbers are in-sample: the limits were
-- chosen on the same history, so they describe it and are no forecast.
CREATE TABLE order_limit_checks (
    id                BIGSERIAL   PRIMARY KEY,
    version_id        BIGINT      NOT NULL REFERENCES order_limit_versions (id),
    checked_at        TIMESTAMPTZ NOT NULL,
    as_of             TIMESTAMPTZ,
    outcome           TEXT        NOT NULL
        CHECK (outcome IN ('passed', 'failed', 'insufficient_history', 'override')),
    in_sample         BOOLEAN     NOT NULL DEFAULT TRUE CHECK (in_sample),
    orders_total      INTEGER     NOT NULL,
    orders_with_value INTEGER     NOT NULL,
    orders_bought     INTEGER     NOT NULL,
    bar_orders        INTEGER     NOT NULL,
    move_basis        TEXT        CHECK (move_basis IN ('post_entry', 'daily')),
    move_horizon      TEXT,
    moves             INTEGER     NOT NULL,
    mean_move_pct     NUMERIC(20, 4),
    median_move_pct   NUMERIC(20, 4),
    worst_move_pct    NUMERIC(20, 4),
    largest_order     NUMERIC(30, 4),
    unconverted       INTEGER     NOT NULL,
    exclusions        JSONB       NOT NULL DEFAULT '{}',
    -- [{"name", "passed", "found", "required"}], in order
    checks            JSONB       NOT NULL,
    failed            TEXT[]      NOT NULL DEFAULT '{}'
);

CREATE INDEX order_limit_checks_version_idx ON order_limit_checks (version_id, checked_at DESC);

CREATE FUNCTION order_limit_checks_append_only() RETURNS trigger AS $$
BEGIN
    RAISE EXCEPTION 'order limit checks are append-only';
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER order_limit_checks_append_only BEFORE UPDATE OR DELETE ON order_limit_checks
    FOR EACH ROW EXECUTE FUNCTION order_limit_checks_append_only();

-- The minute-bar moves after a past announcement, computed once from
-- saxo-stream's GET /bars. A missing horizon is absent from `moves`, never 0.
-- A transient bars error is not stored, so it is tried again.
CREATE TABLE order_announcement_moves (
    news_id      TEXT        PRIMARY KEY,
    ticker       TEXT        NOT NULL,
    exchange_mic TEXT        NOT NULL,
    published_at TIMESTAMPTZ NOT NULL,
    outcome      TEXT        NOT NULL,
    entry_at     TIMESTAMPTZ,
    -- [{"horizon": "5m", "at": "...", "pct": "1.2345"}]
    moves        JSONB       NOT NULL DEFAULT '[]',
    computed_at  TIMESTAMPTZ NOT NULL
);

CREATE INDEX order_announcement_moves_company_idx
    ON order_announcement_moves (ticker, exchange_mic);
