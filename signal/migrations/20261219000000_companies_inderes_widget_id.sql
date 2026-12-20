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
