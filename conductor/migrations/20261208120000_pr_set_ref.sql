-- The pull request a per-pull-request set (`gh-<repo>-pr-<n>`) was made for
-- (NEX-325), recorded when its first comment is queued, so the close sweep can
-- ask GitHub whether that pull request is merged or closed. The slug alone
-- cannot be parsed back: the repository is lowercased, `/` becomes `-` and a
-- long name is truncated. NULL for every other set and for PR sets made before
-- this column existed.
ALTER TABLE session_groups ADD COLUMN IF NOT EXISTS pr_repo TEXT;
ALTER TABLE session_groups ADD COLUMN IF NOT EXISTS pr_number BIGINT;
