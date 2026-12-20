-- Order limits in capacity (MW) as well as money (NEX-364). A version is in
-- one unit: money (currency, min_firm_value, min_framework_value, fx_rates)
-- or capacity_mw (min_firm_capacity_mw, min_framework_capacity_mw). Every
-- existing version is money.
ALTER TABLE order_limit_versions
    ADD COLUMN unit TEXT NOT NULL DEFAULT 'money' CHECK (unit IN ('money', 'capacity_mw')),
    ADD COLUMN min_firm_capacity_mw NUMERIC(20, 4),
    ADD COLUMN min_framework_capacity_mw NUMERIC(20, 4),
    ALTER COLUMN currency DROP NOT NULL,
    ALTER COLUMN min_firm_value DROP NOT NULL;

ALTER TABLE order_limit_versions ADD CONSTRAINT order_limit_versions_unit_shape CHECK (
    (unit = 'money'
        AND currency IS NOT NULL
        AND min_firm_value IS NOT NULL
        AND min_firm_capacity_mw IS NULL
        AND min_framework_capacity_mw IS NULL)
    OR (unit = 'capacity_mw'
        AND currency IS NULL
        AND min_firm_value IS NULL
        AND min_framework_value IS NULL
        AND fx_rates = '[]'::jsonb
        AND min_firm_capacity_mw IS NOT NULL)
);

-- What the parser read of the order's capacity, and the limit it was
-- compared with when the version is in capacity. NULL for rows stored before.
ALTER TABLE order_decisions
    ADD COLUMN capacity_mw NUMERIC(20, 4),
    ADD COLUMN limit_unit TEXT CHECK (limit_unit IN ('money', 'capacity_mw')),
    ADD COLUMN limit_capacity_mw NUMERIC(20, 4);
