-- NEX-338: open pull requests with finished CI that no set owns.
-- One row per pull request: `last_head_sha` is the head last logged and
-- counted as `no_owner`, so each head is logged once; `first_seen_at` starts
-- the 30 minutes after which one Linear comment is posted (`commented_at`),
-- once per pull request, not per head. `issue_checked_at` is the last owner
-- lookup through Linear; the same head is looked up again only every 10
-- minutes, so a pull request that never gets an owner costs few Linear reads.
CREATE TABLE IF NOT EXISTS pr_unowned (
    repo          TEXT        NOT NULL,
    pr_number     BIGINT      NOT NULL,
    first_seen_at TIMESTAMPTZ NOT NULL,
    last_head_sha TEXT        NOT NULL,
    issue_checked_at TIMESTAMPTZ NOT NULL,
    commented_at  TIMESTAMPTZ,
    PRIMARY KEY (repo, pr_number)
);
