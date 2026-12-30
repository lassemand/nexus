# insight chart

Deployment of the `insight` MCP server.

## Transport

`insight` serves MCP over Streamable HTTP at `/mcp` on `PORT` (8080), without authentication; clients use
`"type": "http"` and `http://<address>:8080/mcp`. There is no SSE endpoint. Sessions are stateful and closed after 5
minutes without a request or an open stream.

A request whose `Host` or `Origin` names a host outside `MCP_ALLOWED_HOSTS` gets 403 (DNS rebinding protection).
The variable is a comma-separated list of `host` (any port) or `host:port`; the default is
`localhost,127.0.0.1,insight.insight.svc.cluster.local`, and an empty list stops the service at startup. The Service's
MetalLB address must be on the list for clients on the local network; it can change when the VM restarts.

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
