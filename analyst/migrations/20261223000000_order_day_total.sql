-- Day-total limits (NEX-373): the firm orders of one company on one trading
-- day, summed. NULL (every existing version) means orders are never summed.
-- In the version's unit. It must be at least min_firm_value, which the
-- service checks (min_day_value_at_least_firm); a version that fails is still
-- stored, as rejected, so there is no constraint here.
ALTER TABLE order_limit_versions ADD COLUMN min_day_value NUMERIC(30, 4);

-- reaction_date: the trading day the order counts toward, as signal defines
-- it; NULL for rows stored before, and when the calendar is unknown.
-- day_total: the company's sum for that day under the row's limit version
-- with this order; NULL without min_day_value and for a decision that adds
-- nothing to it (not a firm order with a value in the unit, or stale).
-- A decision's own share of the sum is its converted_value when it is a firm
-- order; the sums are rebuilt from these rows at startup.
ALTER TABLE order_decisions ADD COLUMN reaction_date DATE;
ALTER TABLE order_decisions ADD COLUMN day_total NUMERIC(30, 4);

CREATE INDEX order_decisions_reaction_date_idx ON order_decisions (reaction_date)
    WHERE reaction_date IS NOT NULL;
