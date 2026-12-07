-- Versioned company profiles (NEX-317): one row per profile Job, and the
-- append-only facts the Jobs upload. A fact is never overwritten or deleted:
-- a newer version of the same section/key supersedes it, so a read at an
-- earlier instant sees only what was known then (analyst/README.md,
-- "Company profiles").

CREATE TABLE profile_runs (
    id                  BIGSERIAL   PRIMARY KEY,
    ticker              TEXT        NOT NULL,
    exchange_mic        TEXT        NOT NULL,
    kind                TEXT        NOT NULL CHECK (kind IN ('static', 'dynamic', 'section')),
    section             TEXT,
    trigger             TEXT        NOT NULL
        CHECK (trigger IN ('registered', 'backfill', 'schedule', 'event', 'manual', 'annual_report')),
    status              TEXT        NOT NULL DEFAULT 'running'
        CHECK (status IN ('running', 'succeeded', 'failed', 'timed_out')),
    detail              TEXT,
    job_name            TEXT,
    upload_token_hash   TEXT,
    image               TEXT,
    claude_code_version TEXT,
    model               TEXT,
    cpu_seconds         DOUBLE PRECISION,
    memory_peak_bytes   BIGINT,
    wall_seconds        DOUBLE PRECISION,
    claude_seconds      DOUBLE PRECISION,
    turns               INTEGER,
    input_tokens        BIGINT,
    output_tokens       BIGINT,
    facts_stored        INTEGER,
    facts_unchanged     INTEGER,
    started_at          TIMESTAMPTZ NOT NULL,
    finished_at         TIMESTAMPTZ,
    CONSTRAINT profile_runs_section_only_for_section_runs
        CHECK ((kind = 'section') = (section IS NOT NULL)),
    CONSTRAINT profile_runs_finished_when_closed
        CHECK ((status = 'running') = (finished_at IS NULL))
);

COMMENT ON TABLE profile_runs IS 'One row per profile Job: what it refreshed, why, and what it cost.';
COMMENT ON COLUMN profile_runs.section IS 'The one section an event-driven (kind = section) run refreshes.';
COMMENT ON COLUMN profile_runs.detail IS
    'Why the run failed, or the problems of the last rejected upload while it is still running.';
COMMENT ON COLUMN profile_runs.facts_unchanged IS
    'Uploaded facts not stored because the current version already had the same value.';

CREATE INDEX profile_runs_company_idx ON profile_runs (ticker, exchange_mic, started_at);
CREATE UNIQUE INDEX profile_runs_upload_token_idx ON profile_runs (upload_token_hash)
    WHERE upload_token_hash IS NOT NULL;
CREATE INDEX profile_runs_retention_idx ON profile_runs (finished_at) WHERE finished_at IS NOT NULL;

CREATE TABLE profile_transcripts (
    run_id     BIGINT      PRIMARY KEY REFERENCES profile_runs (id) ON DELETE CASCADE,
    transcript BYTEA       NOT NULL,
    truncated  BOOLEAN     NOT NULL DEFAULT false,
    created_at TIMESTAMPTZ NOT NULL
);

COMMENT ON TABLE profile_transcripts IS
    'Claude Code''s stream-json output of a profile run, gzip-compressed. Deleted 30 days after the run finished.';

CREATE TABLE profile_facts (
    id              BIGSERIAL   PRIMARY KEY,
    ticker          TEXT        NOT NULL,
    exchange_mic    TEXT        NOT NULL,
    section         TEXT        NOT NULL,
    key             TEXT        NOT NULL,
    value           JSONB       NOT NULL,
    source_name     TEXT        NOT NULL CHECK (length(btrim(source_name)) > 0),
    source_url      TEXT,
    as_of           TIMESTAMPTZ,
    as_of_precision TEXT        CHECK (as_of_precision IN ('instant', 'day')),
    known_from      TIMESTAMPTZ,
    timeless        BOOLEAN     NOT NULL,
    observed_at     TIMESTAMPTZ NOT NULL,
    run_id          BIGINT      NOT NULL REFERENCES profile_runs (id) ON DELETE RESTRICT,
    superseded_at   TIMESTAMPTZ,
    CONSTRAINT profile_facts_dated_unless_timeless CHECK (as_of IS NOT NULL OR timeless),
    CONSTRAINT profile_facts_as_of_complete
        CHECK ((as_of IS NULL) = (as_of_precision IS NULL) AND (as_of IS NULL) = (known_from IS NULL))
);

COMMENT ON TABLE profile_facts IS
    'Append-only. A newer version of the same (ticker, exchange_mic, section, key) sets superseded_at on the one it replaces; nothing is updated otherwise, nothing is deleted.';
COMMENT ON COLUMN profile_facts.as_of IS
    'When the fact was published or true. For a day (as_of_precision = day) the UTC midnight that starts it. NULL only for timeless facts.';
COMMENT ON COLUMN profile_facts.known_from IS
    'The instant from which a point-in-time read may see the fact: as_of for an instant, the end of the day (next UTC midnight) for a day.';
COMMENT ON COLUMN profile_facts.timeless IS
    'The schema marked the key timeless when the fact was stored; a timeless fact without as_of is known at any instant.';
COMMENT ON COLUMN profile_facts.observed_at IS 'When analyst stored the fact.';
COMMENT ON COLUMN profile_facts.superseded_at IS
    'When this version stopped being the current one. Exactly one version per section/key has NULL.';

CREATE UNIQUE INDEX profile_facts_current_idx
    ON profile_facts (ticker, exchange_mic, section, key) WHERE superseded_at IS NULL;
CREATE INDEX profile_facts_point_in_time_idx
    ON profile_facts (ticker, exchange_mic, section, key, known_from);
CREATE INDEX profile_facts_observed_idx ON profile_facts (ticker, exchange_mic, observed_at);
CREATE INDEX profile_facts_superseded_idx
    ON profile_facts (ticker, exchange_mic, superseded_at) WHERE superseded_at IS NOT NULL;
CREATE INDEX profile_facts_run_idx ON profile_facts (run_id);

CREATE FUNCTION profile_facts_append_only() RETURNS trigger AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        RAISE EXCEPTION 'profile_facts is append-only: rows are never deleted';
    END IF;
    IF OLD.superseded_at IS NOT NULL
       OR NEW.superseded_at IS NULL
       OR (to_jsonb(NEW) - 'superseded_at') IS DISTINCT FROM (to_jsonb(OLD) - 'superseded_at') THEN
        RAISE EXCEPTION 'profile_facts is append-only: only superseded_at may be set, once';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER profile_facts_append_only BEFORE UPDATE OR DELETE ON profile_facts
    FOR EACH ROW EXECUTE FUNCTION profile_facts_append_only();
