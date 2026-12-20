-- Order limits in capacity (MW) as well as money (NEX-364). A version's
-- currency becomes its unit: an ISO currency code as before, or MW for a
-- company whose orders state a capacity rather than a value. The limits
-- (min_firm_value, min_framework_value) are in that unit. Existing rows keep
-- their currency as their unit.
ALTER TABLE order_limit_versions RENAME COLUMN currency TO unit;
ALTER TABLE order_limit_versions DROP CONSTRAINT order_limit_versions_currency_check;
ALTER TABLE order_limit_versions ADD CONSTRAINT order_limit_versions_unit_check
    CHECK (unit ~ '^[A-Z]{3}$' OR unit = 'MW');
-- Limits in MW are compared with capacities and never converted.
ALTER TABLE order_limit_versions ADD CONSTRAINT order_limit_versions_mw_without_rates
    CHECK (unit <> 'MW' OR fx_rates = '[]'::jsonb);

-- The limit's unit (a currency or MW), and the capacity in MW the parser
-- read (NULL when none, and for rows stored before).
ALTER TABLE order_decisions RENAME COLUMN limit_currency TO limit_unit;
ALTER TABLE order_decisions ADD COLUMN capacity_mw NUMERIC(20, 4);
