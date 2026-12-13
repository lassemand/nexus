-- NEX-338: open pull requests with finished CI that no set owns.
-- One row per pull request: `last_head_sha` is the head last logged and
-- counted as `no_owner`, so each head is logged once; `first_seen_at` starts
-- the 30 minutes after which one Linear comment is posted (`commented_at`),
-- once per pull request, not per head.
CREATE TABLE IF NOT EXISTS pr_unowned (
    repo          TEXT        NOT NULL,
    pr_number     BIGINT      NOT NULL,
    first_seen_at TIMESTAMPTZ NOT NULL,
    last_head_sha TEXT        NOT NULL,
    commented_at  TIMESTAMPTZ,
    PRIMARY KEY (repo, pr_number)
);
