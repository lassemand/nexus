-- A kernel upload finds its run by the SHA-256 of its bearer token. Each run
-- gets a fresh random token, so a hash belongs to at most one run.
CREATE UNIQUE INDEX prep_runs_upload_token_hash_idx
    ON prep_runs (upload_token_hash)
    WHERE upload_token_hash IS NOT NULL;
