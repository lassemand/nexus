-- Data requests (NEX-320): what a profile Job lists in its upload when a source it
-- cannot reach would fill part of the profile, and the Linear issues the analyst
-- files for them. The Job never talks to Linear; the service files each request,
-- one open issue per source domain.

CREATE TABLE profile_data_request_issues (
    id              BIGSERIAL   PRIMARY KEY,
    source_domain   TEXT        NOT NULL,
    linear_issue_id TEXT        NOT NULL UNIQUE,
    identifier      TEXT        NOT NULL,
    url             TEXT,
    title           TEXT        NOT NULL,
    state           TEXT        NOT NULL DEFAULT 'open'
        CHECK (state IN ('open', 'completed', 'canceled', 'gone')),
    created_at      TIMESTAMPTZ NOT NULL,
    closed_at       TIMESTAMPTZ,
    checked_at      TIMESTAMPTZ NOT NULL,
    CONSTRAINT profile_data_request_issues_closed_when_closed
        CHECK ((state = 'open') = (closed_at IS NULL))
);

COMMENT ON TABLE profile_data_request_issues IS
    'The Linear issues filed for data requests, one open issue per source domain at a time.';
COMMENT ON COLUMN profile_data_request_issues.closed_at IS
    'When Linear closed the issue (completed or canceled), as Linear reports it; the start of the 90 days a declined domain is not asked for again.';

CREATE UNIQUE INDEX profile_data_request_issues_one_open_idx
    ON profile_data_request_issues (source_domain) WHERE state = 'open';
CREATE INDEX profile_data_request_issues_domain_idx
    ON profile_data_request_issues (source_domain, created_at);
CREATE INDEX profile_data_request_issues_created_idx
    ON profile_data_request_issues (created_at);

CREATE TABLE profile_data_requests (
    id                      BIGSERIAL   PRIMARY KEY,
    run_id                  BIGINT      NOT NULL REFERENCES profile_runs (id) ON DELETE RESTRICT,
    ticker                  TEXT        NOT NULL,
    exchange_mic            TEXT        NOT NULL,
    source                  TEXT        NOT NULL,
    source_domain           TEXT        NOT NULL,
    url                     TEXT,
    access_needed           TEXT        NOT NULL,
    fields                  JSONB       NOT NULL,
    why                     TEXT        NOT NULL CHECK (length(btrim(why)) > 0),
    example                 TEXT        NOT NULL,
    without_it              TEXT        NOT NULL,
    status                  TEXT        NOT NULL DEFAULT 'pending'
        CHECK (status IN ('pending', 'filed', 'commented', 'skipped_recent', 'suppressed')),
    linear_issue_id         TEXT,
    linear_issue_identifier TEXT,
    attempts                INTEGER     NOT NULL DEFAULT 0,
    next_attempt_at         TIMESTAMPTZ NOT NULL,
    last_error              TEXT,
    created_at              TIMESTAMPTZ NOT NULL,
    handled_at              TIMESTAMPTZ
);

COMMENT ON TABLE profile_data_requests IS
    'Every data request a profile Job listed, with its run, company, source domain, Linear issue and status. pending: not yet filed (a retry after a Linear error, or waiting for the daily cap); filed: it created the issue; commented: it was added to the open issue; skipped_recent: the company already asked for this issue in the last 30 days; suppressed: the domain was declined (canceled) in the last 90 days.';

CREATE INDEX profile_data_requests_pending_idx
    ON profile_data_requests (next_attempt_at, id) WHERE status = 'pending';
CREATE INDEX profile_data_requests_company_idx
    ON profile_data_requests (linear_issue_id, ticker, exchange_mic, handled_at)
    WHERE linear_issue_id IS NOT NULL;
CREATE INDEX profile_data_requests_run_idx ON profile_data_requests (run_id);
