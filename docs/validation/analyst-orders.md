# Order trading: end-to-end verification and the live pilot

NEX-354. The analyst simulates buying a share when its company announces an order at or above a
prepared, company-specific limit (NEX-348 parser, NEX-349 limits, NEX-350 setup Job, NEX-351 live
decisions and trades). Each part has its own tests; this page records how they were checked
together, and is the guide for the live pilot the owner runs after the release.

Two mistakes would make the results look better than they are, and both are tested below:
**using information from after the announcement**, and **judging the limits on the same orders
they were chosen from**. Everything here is simulated, per share, without fees; nothing is bought
for real.

## Status

| Check | Where | Result |
|---|---|---|
| End to end with real Postgres and recorded announcements | `analyst/tests/order_e2e.rs`, `recorded_announcements_are_decided_stored_and_traded_to_the_close`, `an_announcement_before_the_open_is_entered_at_the_open` | Pass in CI (the database tests run only there) |
| No look-ahead | `order_e2e.rs`, `later_announcements_prices_and_limit_versions_change_nothing_earlier` | Pass in CI |
| Hand-checked results (3 trades, 2 losing) | `order_e2e.rs`, the two end-to-end tests | Pass in CI; the arithmetic is below |
| Walk-forward check | `nexus orders walk-forward`, `analyst::orders::walkforward`; `the_walk_forward_check_judges_later_orders_only_and_stores_nothing` and a unit test | Pass (unit test locally, database test in CI) |
| Load: 50 announcements in a second, 30 companies | `analyst/tests/order_load.rs` (serial nextest group) | Pass: p99 receipt to entry price 0.95 to 2.75 ms against the 50 ms target (below) |
| Report trades unaffected | the report trade in the end-to-end test; every existing report-path test, unchanged | Pass: the report trade closes beside the order trades and is the only one on `analyst.trades`; the existing tests were not edited |
| Parser on the recorded announcements used | `tests/orders/` fixtures (NEX-348) | Every value read as the fixture expects; no new parser error, so no new fixture |

## End to end

`order_e2e.rs` runs the real code on a migrated Postgres (the analyst database and signal's
migrations in a second schema, as every analyst database test does). Only the outside world is
replaced by the existing kinds of test double: the Kafka consumer by calling the order processor
directly with each announcement (the consumer adds only the message decoding, tested in NEX-351),
the quotes by a price table per company, and the Claude setup Job by a fake launcher whose upload
the test makes itself.

1. **Enable and set up.** Companies are registered in signal with six past orders each (March
   2026, 10 to 60 MSEK, daily moves -1, 2, 3, 4, -2, 6 %) and enabled through `OrderLimits`, which
   queues their setup runs. The order-limit scheduler starts them (fake launcher), and the test
   uploads each proposal to the real `POST /order-limits` with the run's token. The checks run on
   the stored history and **activate** the limits (`status: active`): `AAA` from 20 000 000 SEK,
   `BBB` from 20 000 001 SEK, both with a fixed EUR rate of 11.50 and a 120-minute hold.
2. **Announce.** Recorded MFN releases from `tests/orders/` go through the live processor at 10:00
   on a Tuesday in Stockholm, published at least 120 s apart (except the language pair):

   | Release (fixture) | Case | Stored decision |
   |---|---|---|
   | INVISIO, order of 93 MSEK (`invisio-25413f04`) | a buy | `buy`, value 93 000 000 SEK, release URL and evidence stored |
   | Clavister, order of 20 MSEK (`clavister-89020e1e`) to `AAA` | exactly at the limit | `buy` (a value at the limit is a buy) |
   | the same release to `BBB` | just below the limit (1 SEK) | `no_buy`, `below_limit`, limit 20 000 001 |
   | Vow, EUR 7.7 million (`vow-e776877f`) | a foreign currency | `buy`, converted 88 550 000 SEK at 11.50 |
   | INVISIO framework agreement up to 450 MSEK (`invisio-49afbbd2`) | a framework agreement | `no_buy`, `framework_not_bought` |
   | INVISIO orders of 230 and 235 MSEK (`invisio-fea79fa4`) | an unreadable value | `undetermined`, parse reason `ambiguous_value` |
   | Enersense in Finnish, then in English 40 s later | two language versions | `buy`, then `language_version` of the first; one trade |
   | the INVISIO release again | a redelivery | nothing stored, no second trade |
   | INVISIO at 08:49 to `DDD` (second test) | before the open | `buy`, `pending_entry`, entered at the 09:00 open |

   Each decision row names the limit version active when it was made.
3. **Trade to the close.** Every `buy`, `no_buy` and `undetermined` is traded on the real store
   by the shared trade runner (shadow trades for the last two); the language version and the
   redelivery are not. The entries are read at once (at the open for `DDD`), the exits after the
   limits' 120-minute hold, and every trade ends `closed`.

The test runs the database work in real time and pauses tokio's clock only to jump over the wait
for an entry or an exit, while nothing waits on the database (a paused clock would also jump over
a database round trip).

## Hand-checked results

The runner computes `(exit bid - entry ask) / entry ask x 100`, rounded to four decimals. Worked
out by hand, and asserted in the tests:

| Trade | Entry (ask) | Exit (bid) | Per share | Percentage |
|---|---|---|---|---|
| `AAA`, the 93 MSEK buy | 101.25 | 104.80 | 3.55 | 3.55 / 101.25 = 0.0350617... = **+3.5062 %** |
| `BBB`, the shadow trade just below its limit | 20.00 | 19.10 | -0.90 | -0.90 / 20.00 = **-4.5000 %** (losing) |
| `DDD`, before the open, entered at 09:00 | 50.40 | 48.15 | -2.25 | -2.25 / 50.40 = -0.0446428... = **-4.4643 %** (losing) |
| the report trade of `RPT` beside them (`HOLD`) | 50.00 | 51.00 | 1.00 | **+2.0000 %** |

## No look-ahead

`later_announcements_prices_and_limit_versions_change_nothing_earlier` takes the company's order
history as of 10:00 and decides an announcement with the active version (v1). It then adds, all
later than that instant: an order announcement with its daily move (+9.5 %), a quarterly report,
cached minute-bar moves (+7.5 % at 120 minutes) and a newer limit version (the owner's 50 MSEK
override). The history as of 10:00 is **byte for byte the same** as before, the earlier decision
row still names v1 with its limit, and only an announcement after the change is decided with the
new version (20 MSEK is below 50 MSEK: `no_buy`). The history reads only rows published at or
before its instant, and only reactions whose day had closed by then (NEX-349).

## Walk-forward: limits judged on orders they were not chosen from

```
nexus orders walk-forward <TICKER> --from <YYYY-MM-DD> --min-value 50m --currency SEK [--min-framework-value <AMOUNT>] [--hold 2h] [--json]
```

It builds the company's history up to the date, applies the given limits to the orders announced
after it, and prints the number, mean, median and hit rate of the moves of the orders they would
have bought, beside those they would not have bought and those without a readable value. The
history up to the date is shown apart and labelled in-sample. Each later order says where its
move comes from: **minute bars** at the hold's horizon, simulated as the test runs do
(`testrun::sim`), where saxo-stream has them, else the **daily `move_pct`**, and the line says so.
It is **read-only**: minute bars that are not cached are read but not written, and no decision,
trade, version or check is stored (the database test counts the rows before and after). Every
result states its weaknesses:

- limits proposed today were made with knowledge of the later period, so only limits fixed before
  the date (the version active then, or limits set without looking at later orders) give a fair
  test;
- companies that were delisted are missing, which flatters the result;
- fees are not included, and where only minute bars exist the spread is not either (bars carry
  trade or mid prices, not the ask paid and the bid received);
- a daily move includes whatever happened before an intraday release.

Below 10 orders a group says it is too few to conclude from.

## Load

`order_load.rs` sends 50 order announcements in about 0.9 s, over 30 enabled companies, with the
market open and a healthy quote stream holding a quote for each, and measures for each the time
from receiving it to the entry price being read from the quote book (the hand-off returning).
Three runs on the development pod (10 CPUs shared with other builds, debug build):

| Run | Sent in | p50 | p99 | max |
|---|---|---|---|---|
| 1 | 908 ms | 0.48 ms | 0.95 ms | 0.95 ms |
| 2 | 928 ms | 0.81 ms | 1.72 ms | 1.72 ms |
| 3 | 947 ms | 0.56 ms | 2.75 ms | 2.75 ms |

The target is 50 ms at p99 (NEX-351); the CI assertion is 250 ms so a loaded runner cannot fail
it at random. Every one of the 50 entries came from the quote book (`entry_quote_source =
stream`). With 50 samples, p99 is the slowest one.

## What is not covered

- The real Kafka consumer, saxo-stream and a Claude Job: each has its own tests (NEX-351 consumer
  and tracing, NEX-270 quote stream, NEX-350 entrypoint and upload). The pilot checks them live.
- Fees, slippage and the size of a real order: the trades are per share at the quoted bid and
  ask.
- A real result. No figure here says whether order trading earns money; the pilot does.

## Pilot guide for the owner

The pilot shows whether trading on order announcements could earn money. It runs live, on
simulated trades only, after the release of NEX-348 to NEX-354.

1. **Choose 5 to 10 companies that often announce orders.** Look for companies with many
   `company_announcement` rows that are orders: the `nexus orders walk-forward` lines and the
   "Order announcements" dashboard show them per company once enabled. Prefer companies whose
   orders are a meaningful share of revenue (a 20 MSEK order matters to a company with 200 MSEK
   revenue, not to one with 20 BSEK), listed on an exchange with minute bars and a quote stream
   (XSTO, XCSE, XHEL).
2. **Enable them:** `nexus orders enable <TICKER> <TICKER> ...`. Each gets a setup run.
3. **Confirm each company's state** after the runs end (within about an hour if no other Job is
   waiting): `nexus orders list` and `nexus orders show <TICKER>`. Each should be `active` (limits
   that passed their checks) or have a reason in words (too few past orders, no limits proposed,
   checks failed). Read the agent's rationale and sources; if a limit makes no sense, set your own
   with `nexus orders set` or leave the company out. Optionally, judge the limits with
   `nexus orders walk-forward <TICKER> --from <a date a year ago>` and the same values.
4. **Check the first three decisions by hand** against the releases (the "Decisions" table links
   each title to its MFN release): that the value, currency and kind are what the release says,
   that the limit is the active one, and that the decision follows. A wrong value is a parser
   error: add the release as a fixture in `analyst/tests/orders/` and fix the parser, never the
   limit.
5. **Judge only after at least 30 live orders** across the companies (closed trades, buys and
   shadow trades together), on the "Do the limits work?" row: do `buy` trades do better than
   `no_buy` ones, by a margin larger than the spread and fees? Below 30 the panels say the number
   is too small; do not tune limits or companies on fewer.
6. **Watch** the alerts `AnalystOrderConsumerBehind`, `AnalystOrderValuesUnread` and
   `AnalystOrderEntrySlow`, and the "Operations" row (receipt to entry well under 50 ms at p99).

### Before real orders are considered

All of these must be true; none is today:

- at least 30 closed live trades, with `buy` beating `no_buy` (the shadow trades) and buying every
  order, after realistic fees and the spread, and the walk-forward result of limits fixed in
  advance pointing the same way;
- the first decisions of every company checked by hand, with no wrong value;
- the latency target met live (p99 under 50 ms from receipt to the entry price) during trading
  hours, with the quote stream healthy;
- a decision by the owner on position size, a loss limit, and who may change limits;
- a separate task that builds the order path to a broker, with its own review. The analyst has no
  order endpoint today, and saxo-stream can only read prices.
