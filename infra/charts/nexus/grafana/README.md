# grafana

Grafana (umbrella over the upstream chart) with provisioned datasources and the nexus dashboards under `templates/dashboard-*.yaml` (folder Nexus).

## Datasource `Analyst Postgres` (uid `analyst-postgres`)

Reads the analyst database for the "Analyst prep" dashboard. Like `Nexus Postgres`, but database `analyst` and the read-only role `grafana_analyst`. The password comes from Vault key `nexus/grafana` property `GF_ANALYST_DATABASE_PASSWORD` through ExternalSecret `grafana-secret`.

The owner creates the role and the key once, before this chart is deployed:

```sql
-- as a superuser, connected to database analyst
CREATE ROLE grafana_analyst LOGIN PASSWORD '<password>';
GRANT CONNECT ON DATABASE analyst TO grafana_analyst;
GRANT USAGE ON SCHEMA public TO grafana_analyst;
GRANT SELECT ON prep_runs, report_targets, decisions, sim_trades TO grafana_analyst;
GRANT SELECT (id, target_id, test_run_id, version, sha256, metadata, status, rejection_reason, created_at, accepted_at)
    ON kernels TO grafana_analyst;
-- the "Analyst tests" dashboard (NEX-316), and test_run_id on kernels for every dashboard
GRANT SELECT ON test_runs, test_decisions, test_trades, test_observations TO grafana_analyst;
```

Grant `SELECT` on any new table the dashboard reads in the same way. On `kernels` the grant is per column on purpose: the role cannot read `source`, `wasm` or `prep_transcripts`. It can read `metadata`, which holds `kernel.json` and, until the retention sweep clears it after 30 days, the kernel's tests; the dashboard selects only `metadata->'metrics'`, and shows no code. If that is too wide, grant a view that exposes only `metadata->'metrics'` instead. A column added later (for example `code_cleared_at`) needs its own grant. The "Analyst prep" dashboard filters `test_run_id IS NULL` on every read of `prep_runs` and `kernels`, so it needs `kernels.test_run_id`; an existing role gets it with `GRANT SELECT (test_run_id) ON kernels TO grafana_analyst;` **before** this dashboard change is deployed, or its panels fail with a permission error. The "Analyst tests" dashboard (`nexus-analyst-tests`) reads the four test tables and the same `kernels` columns.

```bash
vault kv patch secret/nexus/grafana GF_ANALYST_DATABASE_PASSWORD='<password>'
```

`vault kv patch` keeps the other keys. ExternalSecrets refreshes hourly; restart Grafana to pick the password up sooner.
