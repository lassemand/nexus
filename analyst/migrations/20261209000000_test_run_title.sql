ALTER TABLE test_runs ADD COLUMN title TEXT;

COMMENT ON COLUMN test_runs.title IS 'The replayed report''s title as signal stored it, for the CLI''s report header; NULL when signal had none.';
