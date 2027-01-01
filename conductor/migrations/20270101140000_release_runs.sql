-- NEX-387: release runs conductor has handled, for architect tickets about
-- failed image releases.
-- One row per attempt of a run and image; the row with an empty image says the
-- whole attempt is handled. Jobs for failed images are in `architect_jobs`
-- (kind `release-failed`, subject `<run_id>/<attempt>`, pr_number 0).
CREATE TABLE IF NOT EXISTS release_runs_seen (
    run_id      BIGINT      NOT NULL,
    run_attempt INTEGER     NOT NULL,
    image       TEXT        NOT NULL,
    seen_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    -- When the run ended and what it released, if it released the image: a
    -- failure gets no ticket when another run released that version, or
    -- released the image later.
    released_at      TIMESTAMPTZ,
    released_version TEXT,
    PRIMARY KEY (run_id, run_attempt, image)
);

-- Every run that finished before `watermark` is handled; the poll reads on
-- from there.
CREATE TABLE IF NOT EXISTS release_poll (
    repo      TEXT        PRIMARY KEY,
    watermark TIMESTAMPTZ NOT NULL
);
