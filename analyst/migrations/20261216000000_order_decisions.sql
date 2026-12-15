-- Decisions on live order announcements (NEX-351), and their simulated
-- trades in sim_trades, kept apart from the report trades.
--
-- One row per announcement (news_id): the row alone explains the decision.
-- decision: buy              the value is at or above the company's limit
--           no_buy           below the limit, or a kind never bought (shadow trade)
--           undetermined     no readable or convertible value (shadow trade)
--           no_limits        an enabled company without active limits (shadow trade)
--           stale            older than MAX_RELEASE_AGE when consumed (no trade)
--           language_version another language version of an announcement
--                            already decided (language_version_of); no trade
CREATE TABLE order_decisions (
    id                  BIGSERIAL   PRIMARY KEY,
    news_id             TEXT        NOT NULL UNIQUE,
    ticker              TEXT        NOT NULL,
    exchange_mic        TEXT        NOT NULL,
    lang                TEXT        NOT NULL DEFAULT '',
    title               TEXT        NOT NULL DEFAULT '',
    published_at        TIMESTAMPTZ NOT NULL,
    received_at         TIMESTAMPTZ NOT NULL,
    decided_at          TIMESTAMPTZ NOT NULL,
    decision            TEXT        NOT NULL
        CHECK (decision IN ('buy', 'no_buy', 'undetermined', 'no_limits', 'stale', 'language_version')),
    -- below_limit, kind_not_bought, framework_not_bought, no_value, no_fx_rate,
    -- no_limits, stale, language_version, ...
    reason              TEXT,
    -- what the parser read
    kind                TEXT CHECK (kind IN ('firm', 'framework', 'option', 'intent', 'negative')),
    value_amount        NUMERIC(30, 4),
    value_currency      TEXT,
    parse_reason        TEXT,
    evidence            TEXT,
    -- the comparison with the limits
    limit_version_id    BIGINT REFERENCES order_limit_versions (id),
    limit_version       INTEGER,
    limit_currency      TEXT,
    limit_value         NUMERIC(30, 4),
    converted_value     NUMERIC(30, 4),
    fx_rate             NUMERIC(30, 10),
    fx_rate_as_of       DATE,
    fx_rate_source      TEXT,
    hold_minutes        INTEGER,
    -- language versions and the one upgrade of an undetermined decision
    language_version_of BIGINT REFERENCES order_decisions (id),
    upgraded_from       TEXT,
    upgraded_at         TIMESTAMPTZ,
    upgraded_by         TEXT,
    trace_id            TEXT CHECK (trace_id IS NULL OR trace_id ~ '^[0-9a-f]{32}$'),
    CHECK ((decision = 'language_version') = (language_version_of IS NOT NULL))
);

CREATE INDEX order_decisions_company_idx ON order_decisions (ticker, exchange_mic, published_at);

-- An order trade has order_decision_id, a report trade decision_id; never both.
ALTER TABLE sim_trades ALTER COLUMN decision_id DROP NOT NULL;
ALTER TABLE sim_trades
    ADD COLUMN order_decision_id BIGINT UNIQUE REFERENCES order_decisions (id) ON DELETE RESTRICT;
ALTER TABLE sim_trades
    ADD CONSTRAINT sim_trades_one_decision CHECK ((decision_id IS NULL) <> (order_decision_id IS NULL));
ALTER TABLE sim_trades DROP CONSTRAINT sim_trades_decision_check;
ALTER TABLE sim_trades ADD CONSTRAINT sim_trades_decision_check
    CHECK (decision IN ('buy', 'no_buy', 'abstain', 'skipped_no_kernel', 'undetermined', 'no_limits'));
-- Order trades are never read as report trades: they have no decision_id.
ALTER TABLE sim_trades ADD CONSTRAINT sim_trades_order_decisions
    CHECK (order_decision_id IS NULL OR decision IN ('buy', 'no_buy', 'undetermined', 'no_limits'));

COMMENT ON COLUMN sim_trades.order_decision_id IS
    'Set for the trade of an order announcement (order_decisions); decision_id is then NULL. Report readers join on decision_id.';
COMMENT ON COLUMN sim_trades.hold_minutes IS
    'The hold in trading minutes counted from entry_at inside the session: HOLD for report trades, the limits'' hold_minutes for order trades.';
