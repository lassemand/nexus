-- Order sizes and limits in a unit (NEX-364): an ISO currency code as before,
-- or MW for an order that states a capacity rather than a value. A version's
-- currency becomes its unit and its limits (min_firm_value,
-- min_framework_value) are in that unit; a decision's value and limit carry
-- their unit. Existing rows keep their currency as their unit.
ALTER TABLE order_limit_versions RENAME COLUMN currency TO unit;
ALTER TABLE order_limit_versions DROP CONSTRAINT order_limit_versions_currency_check;
ALTER TABLE order_limit_versions ADD CONSTRAINT order_limit_versions_unit_check
    CHECK (unit ~ '^[A-Z]{3}$' OR unit = 'MW');
-- Fixed rates convert between currencies only.
ALTER TABLE order_limit_versions ADD CONSTRAINT order_limit_versions_rates_for_currencies
    CHECK (unit ~ '^[A-Z]{3}$' OR fx_rates = '[]'::jsonb);

ALTER TABLE order_decisions RENAME COLUMN value_currency TO value_unit;
ALTER TABLE order_decisions RENAME COLUMN limit_currency TO limit_unit;
