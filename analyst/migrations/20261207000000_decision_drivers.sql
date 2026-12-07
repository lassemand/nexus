-- The metrics that drove each kernel decision (NEX-312): one entry per metric
-- the kernel's `decide` used, with what it expected, what it found, the surprise,
-- its verdict and what it did to the decision. Empty for a decision without a
-- kernel verdict, and for a kernel built before drivers existed.

ALTER TABLE decisions ADD COLUMN drivers JSONB NOT NULL DEFAULT '[]';

COMMENT ON COLUMN decisions.drivers IS 'The kernel''s decision drivers: [{key, expected, found, surprise, verdict, effect}]; expected, found and surprise are decimal strings (surprise in percentage points for a % unit, else relative %), verdict beat|miss|inline|missing, effect supports_buy|supports_no_buy|veto|none.';
