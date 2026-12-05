-- Per-run preparation stats, the Claude transcript, and clearing kernel code
-- 30 days after a kernel is finished (NEX-308). Everything but the code
-- (source, tests, WASM, transcript) is kept forever.

ALTER TABLE prep_runs
    ADD COLUMN image               TEXT,
    ADD COLUMN claude_code_version TEXT,
    ADD COLUMN model               TEXT,
    ADD COLUMN cpu_seconds         DOUBLE PRECISION,
    ADD COLUMN memory_peak_bytes   BIGINT,
    ADD COLUMN wall_seconds        DOUBLE PRECISION,
    ADD COLUMN fetch_seconds       DOUBLE PRECISION,
    ADD COLUMN claude_seconds      DOUBLE PRECISION,
    ADD COLUMN build_seconds       DOUBLE PRECISION,
    ADD COLUMN turns               INTEGER,
    ADD COLUMN input_tokens        BIGINT,
    ADD COLUMN output_tokens       BIGINT,
    ADD COLUMN wasm_bytes          INTEGER,
    ADD COLUMN source_lines        INTEGER,
    ADD COLUMN source_bytes        INTEGER,
    ADD COLUMN declared_metrics    INTEGER,
    ADD COLUMN fixtures            INTEGER,
    ADD COLUMN decision_cases      INTEGER,
    ADD COLUMN kernel_id           BIGINT REFERENCES kernels (id) ON DELETE RESTRICT,
    ADD COLUMN checks              JSONB;

COMMENT ON COLUMN prep_runs.image IS 'The prep image reference the launcher used, set at launch.';
COMMENT ON COLUMN prep_runs.cpu_seconds IS
    'From the Job''s own cgroup (cpu.stat usage_usec) at its end; NULL for a Job that died without uploading.';
COMMENT ON COLUMN prep_runs.memory_peak_bytes IS
    'From the Job''s cgroup memory.peak; NULL when the file is absent or the Job died without uploading.';
COMMENT ON COLUMN prep_runs.kernel_id IS 'The kernel this run uploaded, accepted or rejected.';
COMMENT ON COLUMN prep_runs.checks IS
    'The validator''s result: failures (check, subject, key, expected, got, detail) and how many comparisons each check ran.';

CREATE INDEX prep_runs_kernel_idx ON prep_runs (kernel_id) WHERE kernel_id IS NOT NULL;

CREATE TABLE prep_transcripts (
    run_id     BIGINT      PRIMARY KEY REFERENCES prep_runs (id) ON DELETE CASCADE,
    transcript BYTEA       NOT NULL,
    truncated  BOOLEAN     NOT NULL DEFAULT false,
    created_at TIMESTAMPTZ NOT NULL
);

COMMENT ON TABLE prep_transcripts IS
    'Claude Code''s stream-json output of a run, gzip-compressed. Deleted with the run''s kernel code, 30 days after the kernel is finished.';

ALTER TABLE kernels
    ALTER COLUMN source DROP NOT NULL,
    ALTER COLUMN wasm   DROP NOT NULL,
    ADD COLUMN closed_at       TIMESTAMPTZ,
    ADD COLUMN code_cleared_at TIMESTAMPTZ;

COMMENT ON COLUMN kernels.closed_at IS
    'When the kernel became rejected, superseded or spent: the start of the code retention period.';
COMMENT ON COLUMN kernels.code_cleared_at IS
    'When source, wasm and the tests in metadata were cleared. Never set on an accepted kernel.';

ALTER TABLE kernels
    ADD CONSTRAINT kernels_code_cleared_only_when_finished
        CHECK (code_cleared_at IS NULL OR status IN ('rejected', 'superseded', 'spent')),
    ADD CONSTRAINT kernels_code_present_until_cleared
        CHECK (code_cleared_at IS NOT NULL OR (source IS NOT NULL AND wasm IS NOT NULL));

UPDATE kernels SET closed_at = COALESCE(accepted_at, created_at)
 WHERE status IN ('rejected', 'superseded', 'spent') AND closed_at IS NULL;

CREATE FUNCTION kernels_set_closed_at() RETURNS trigger AS $$
BEGIN
    IF NEW.status IN ('rejected', 'superseded', 'spent') AND NEW.closed_at IS NULL THEN
        IF TG_OP = 'INSERT' THEN
            NEW.closed_at := NEW.created_at;
        ELSIF OLD.status IS DISTINCT FROM NEW.status THEN
            NEW.closed_at := now();
        END IF;
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER kernels_closed_at BEFORE INSERT OR UPDATE OF status ON kernels
    FOR EACH ROW EXECUTE FUNCTION kernels_set_closed_at();

CREATE INDEX kernels_code_retention_idx ON kernels (closed_at)
    WHERE code_cleared_at IS NULL AND status IN ('rejected', 'superseded', 'spent');
