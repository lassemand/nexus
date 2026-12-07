# insight chart

Deployment of the `insight` MCP server.

## Analyst database role

`ANALYST_DATABASE_URL` is a read-only connection to the `analyst` database. Create the role once (as a
superuser, connected to database `analyst`) with `SELECT` on every table `insight` reads:

```sql
CREATE ROLE insight_ro LOGIN PASSWORD '<password>';
GRANT CONNECT ON DATABASE analyst TO insight_ro;
GRANT USAGE ON SCHEMA public TO insight_ro;
GRANT SELECT ON kernels, prep_runs, prep_transcripts, report_targets, decisions, sim_trades,
    test_runs, test_decisions, test_trades, test_observations,
    profile_runs, profile_facts TO insight_ro;
```

The profile tools (`get_company_profile`, `list_company_profiles`, `profile_changes`, `find_companies`,
NEX-321) read `profile_runs` and `profile_facts`; the kernel tools join `test_runs` (NEX-316). A role created
earlier needs the missing grants before the `insight` image that reads them is released:

```sql
GRANT SELECT ON test_runs, test_decisions, test_trades, test_observations TO insight_ro;
GRANT SELECT ON profile_runs, profile_facts TO insight_ro;
```

The derived profile sections and the company lookup use `insight`'s signal connection (`DATABASE_URL`).
See `docs/guides/analyst.md`, "Kernel tools in `insight`".
