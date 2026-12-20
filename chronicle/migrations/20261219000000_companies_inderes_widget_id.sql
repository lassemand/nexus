-- The company's Inderes newsroom widget (`data-widget-id` of its
-- `PublicationArchive` widget that includes press releases), set by
-- `nexus register --inderes-widget` and carried on `company.tickers`.
-- nordic-live polls it for non-regulatory releases MFN leaves out (NEX-362).
-- The id is interpolated into a query string, so only URL-safe ids pass.
ALTER TABLE companies ADD COLUMN IF NOT EXISTS inderes_widget_id TEXT;
ALTER TABLE companies DROP CONSTRAINT IF EXISTS companies_inderes_widget_id_format;
ALTER TABLE companies
    ADD CONSTRAINT companies_inderes_widget_id_format
    CHECK (inderes_widget_id IS NULL OR inderes_widget_id ~ '^[A-Za-z0-9][A-Za-z0-9_-]{0,127}$');

CREATE TABLE IF NOT EXISTS inderes_live_state (
    ticker       TEXT        NOT NULL,
    exchange_mic TEXT        NOT NULL,
    watermark    TIMESTAMPTZ NOT NULL,
    updated_at   TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (ticker, exchange_mic)
);

COMMENT ON TABLE inderes_live_state IS
    'Per company: the newest Inderes publishedAt nordic-live has handled. A restart polls from it minus 10 minutes; a company without a row starts at its first poll, never with history.';
