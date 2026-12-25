# Registering a Nordic company

Companies are registered at runtime; nothing in code, migrations or docs is
specific to one company. A company row (`ticker`, `exchange_mic`, `currency`)
is created from the registration: `nexus register <yahoo-symbol>` publishes to
`company.tickers`, and `pdmr`, `nordic-reports` and `nordic-calendar` copy new
registrations into `companies` when they start (`chronicle_lib::registry`).

The Nordic report sources identify companies by their MFN slug, not by ticker,
so a company row also carries source mappings. `nexus register` looks them up
and sends them with the registration (see *Source mappings* below); the sync
sets them on the chronicle `companies` table:

| Column | Meaning |
|---|---|
| `name` | Display name used by the dashboard, free text |
| `mfn_slug` | Slug of the company page on MFN (`https://mfn.se/a/<slug>`). Must match `^[a-z0-9][a-z0-9-]*$` and be unique |
| `fi_issuer` | Issuer name exactly as Finansinspektionen's insider register spells it. Used by `pdmr` for PDMR (insider) transactions (every Swedish listing, `FNSE` and `XSTO`). Unique |
| `isin` | Sent by `nexus register` (`--isin <ISIN>` gives it), else filled in by `nordic-reports` (see below); give it with `--isin` when MFN lists several |

All are nullable. A registration that leaves a mapping empty never clears it,
and a later registration with a value replaces it, so running `nexus register`
again for a registered company fills in or corrects its mappings. The row (and
its mappings) appear within seconds: `saxo-stream` listens on `company.tickers`
and syncs the table on every registration (and every `COMPANY_RELOAD_INTERVAL`,
5 minutes, as the fallback); the `pdmr`, `nordic-reports` (daily at 22:00) and
`nordic-calendar` runs sync it too.

signal keeps its own `companies` table (database `backtest`) and stores `name`,
`mfn_slug` and `isin` from every registration it consumes, with the same rules:
an empty mapping never clears a stored one, and a mapping the table rejects (a
slug or ISIN another row has, or a malformed one) is logged as a warning while
the company row is still stored (`signal_company_mappings_total{outcome}`).
At startup signal re-reads `company.tickers` from the beginning and fills the
mappings of rows registered before it stored them. The analyst reads a
company's name, MFN slug and ISIN from signal's table: without a slug there it
neither prepares a kernel nor starts a test run (`has no mfn_slug`), so a
company registered without one needs `nexus register <TICKER> --mfn-slug <slug>`.

## Source mappings

For a listing on `FNSE`, `XSTO`, `XCSE`, `FNDK`, `XHEL` or `FNFI`
(`model::asset::mic::NORDIC`), `nexus register`:

1. Searches MFN's company search (`https://mfn.se/search/companies?query=<TICKER>`)
   and keeps the companies whose `tickers` contain `<MIC>:<TICKER>`, compared
   uppercase with spaces and hyphens removed (MFN's `XCSE:<TICKER> B` matches
   the registry's `<TICKER>-B`). Exactly one: its `slug` and `name` are taken.
   Several, or none matching while the search found companies: it lists them
   and asks which one (`0` for none). The chosen company's ISIN is sent too
   when it lists exactly one valid ISIN.
2. For Swedish listings, looks the MFN name up in FI's issuer autocomplete
   (below). One result is taken; several are listed and asked about.

Each line of the result says what was set, e.g.
`registered (XCSE / DKK), MFN <slug> (<name>)`. Without a terminal (a script)
an ambiguous lookup is left empty and its options are printed. A failed lookup
never fails the registration. `--mfn-slug <slug>` and `--fi-issuer <name>` (one
ticker per command) skip the lookup; `--isin <ISIN>` (one ticker per command,
checked with the ISO 6166 check digit, an invalid one is refused) replaces the
ISIN MFN lists. When `nexus register` sends no ISIN for a share-class ticker
(`<TICKER>-<class>`) because MFN lists several, it prints a warning naming
them and the `--isin` command to run. A mapping the table rejects (a slug or
issuer another company already has) is logged by the sync and skipped.
`--inderes-widget <id>` (one ticker per command) sets the company's Inderes
newsroom widget, see "Inderes newsrooms" below; it is never looked up.

## Choosing the symbol and MIC

`nexus register` looks the symbol up on Yahoo Finance and takes the exchange and
currency from it. The registry keeps the Yahoo symbol without its suffix
(`<TICKER>.ST` → `<TICKER>`).

- Use the Yahoo symbol of the Nordic listing, with its suffix: `.ST` for
  Stockholm, `.CO` for Copenhagen. A bare symbol resolves to whatever Yahoo
  lists under it, often a US listing of the same company. Share classes are part
  of the symbol (`<TICKER>-A.CO`, `<TICKER>-B.CO`).
- Yahoo reports Copenhagen as `CPH` for both markets, so a First North Denmark
  company needs `--mic FNDK`. Likewise `--mic XSTO` for a Stockholm main-market
  share (`STO` alone gives `FNSE`). The MIC must be in the same country as
  Yahoo's exchange; `--mic FNDK` on a `.ST` symbol is an error.
- Check the result line, e.g. `registered (XCSE / DKK), MFN …`. A wrong
  listing is withdrawn with `nexus unregister` (below).

## Finnish companies

Register with the Yahoo symbol and its `.HE` suffix:

```bash
nexus register <TICKER>.HE            # Nasdaq Helsinki  -> XHEL / EUR
nexus register <TICKER>.HE --mic FNFI # First North Finland -> FNFI / EUR
```

Yahoo reports `HEL` for both markets, so a First North Finland company needs
`--mic FNFI` (the same way `--mic FNDK` is needed in Copenhagen). The MIC must be
in Finland: `--mic XCSE` on a `.HE` symbol is an error. Prices stay in EUR.
Share classes have no separator in Finland (`<TICKER>`, not `<TICKER>-B`), so
MFN's `XHEL:<TICKER>` matches the registry ticker as is.

**Same-name trap.** MFN can hold two different companies with the same name.
Metso is the example: `metso` is the old Metso Oyj (renamed Neles in 2020, since
merged into Valmet; ISIN FI4000440664, `XHEL:NELES`), while `metso-2` is today's
Metso (ISIN FI0009014575, `XHEL:METSO`). Both ISINs are valid, so an ISIN check
does not catch the mix-up; the `XHEL:METSO` ticker does, which is why the lookup
matches on `<MIC>:<TICKER>` and only takes a company that lists it. If the search
finds only companies that do not list the ticker, `nexus register` does not pick
one: it lists them and asks (`0` for none, then pass `--mfn-slug`). Check the
result line: `MFN <slug> (<name>), ISIN <isin>`.

Check the mapping in both databases (chronicle's and signal's `companies`, after
the registry sync):

```sql
SELECT ticker, exchange_mic, mfn_slug, isin FROM companies WHERE exchange_mic IN ('XHEL','FNFI');
```

Finland has no insider register like Sweden's, so there is no FI issuer. Finnish
insider trades come from the issuers' own MFN releases (a later task), not from a
regulator register.

`nordic-reports`, `nordic-calendar` and `nordic-live` take Finnish companies like
the others (`NORDIC_MICS` is `model::asset::mic::NORDIC`). What is specific to them:

- **Every release comes twice**, in Finnish and English (`properties.lang`), with the
  same instant and different MFN ids. Signal merges the pair into one
  `special_events` row and keeps the English one; a Finnish release whose English
  copy never arrives stays as a report.
- **Titles.** `osavuosikatsaus` (interim), `puolivuosikatsaus` (half year),
  `tilinpäätöstiedote` (the year-end results; English "Financial Statements
  Review"), `liiketoimintakatsaus` (business review). `vuosikertomus` is the annual
  report *document*, not a results release. The period in the title wins over the
  word: an "osavuosikatsaus 1. tammikuuta - 31. joulukuuta" is a full-year report.
  Managers' transactions (`johtohenkilöiden liiketoimet`), buy-backs, flagging
  notices and meeting notices are never reports. They arrive in bursts (one person
  per release, many at the same instant), which is why twins are only merged for
  reports.
- **A renamed company keeps its ISIN, not its MFN slug.** Metso's feed carries its
  earlier releases under the `outotec` and `metso-outotec` entities. With the
  company's ISIN in `companies.isin`, `nordic-reports` publishes those too. A
  namesake (the old Metso, ISIN FI0009007835; Neles, FI4000440664) is never ours.
- **Wrong company.** If the first item of the feed does not list the registry's
  `MIC:TICKER` or ISIN, `nordic-reports` stops for that company (`mapping points at
  the wrong company, nothing published`, the company counts as failed) instead of
  publishing another company's releases. `nordic-live` ignores such items.
- **Calendar times are Stockholm time**, also for Finnish companies: MFN's
  `2027-10-25 08:00` is 06:00Z, which is 09:00 in Helsinki.

### Finnish insider transactions

Finland has no insider register, so each issuer's MAR Art. 19 release on MFN is the
source. **`nordic-live` is the live path** (below, within seconds of MFN publishing);
**`nordic-reports` is the fallback and the backfill** (22:00, and `--insiders-only`).
Both use the same selection, parser and messages. `nordic-reports` routes a Finnish company's managers' transaction releases
(headline "Managers' transactions" / "Johtohenkilöiden liiketoimet", or the form text
"Person subject to the notification requirement" / "Ilmoitusvelvollinen") to
`chronicle_lib::nordic::insiders` instead of the report classifier, parses them
(`mar_release`) and publishes one `UnifiedInsiderTransaction` per transaction to
`insider.transactions` (`source_registry = FIN_MAR`). Signal stores them in
`insider_filings`. Swedish companies are not touched (FI's register covers them,
`pdmr`); Danish companies have their own parser, see "Danish insider transactions" below.

- Each release comes in Finnish and English with the same MAR reference number; the
  English copy is read, the Finnish one only when no English copy with that reference
  was. The Kafka key and transaction id is `FIN_MAR:{TICKER}:{PERSON}:{DATE}`
  (`insiders::insider_key`) and re-sending is harmless.
- `published_date` is the release date in Helsinki; `ticker` and `exchange_mic` come
  from the registry. Releases before MAR (2016-07-03) are ignored.
- The feed cursor moves only after the company's report events **and** insider
  messages were acknowledged. A release that does not parse is logged (`news_id`,
  `url`, error) and counted (`nordic_mar_parse_errors_total`,
  `nordic_mar_suspicious_zero_price_total`, both per `exchange_mic`; the totals are
  also in the end-of-run log line) but does not hold the cursor back.
- An incremental run reads the company's newest feed page again, older items included,
  so a release that never parses is read (and logged) every night. It is **counted
  once**, in the run that first reads it after the cursor; without a cursor or with
  `--backfill` every failure counts (NEX-303).
- A zero price on a BUY or SELL is never published; incentives and grants at 0.00 EUR
  are normal and stored as `GRANT` (code `A`).

#### Live path (`nordic-live`)

`nordic-live` sends a Finnish managers' transaction to `insider.transactions` within
seconds (NEX-279, `chronicle_lib::nordic::live_insiders`). It applies to every new item it
reads, from the socket or the catch-up after a (re)connect, of a company whose country has
`InsiderSourceKind::MarReleases` that `insiders::is_managers_transaction` selects. The item
is still published as a `company_announcement` (and posted to Slack) as before; the insider
path is extra.

```
socket reader ──► select (headline / form text) ──► InsiderQueue::offer (bounded, 1 000) ──► producer task
                                                       full: drop + count                    parse (insiders::build on the item)
                                                                                              ──► insider.transactions
```

- The reader only selects and queues. Parsing runs in the producer task, never on the
  reader, and the "already ingested" database lookup is not on this path.
- The producer runs `insiders::build` on the single item, so each message, key and
  `transaction_id` is exactly what `nordic-reports` sends for that release. A failed send is
  retried like announcements (100 ms doubling to 30 s, give up after 5 minutes). The
  producer uses `linger.ms=5`, `acks=all` and an idempotent producer
  (`KafkaInsiderSink::low_latency`). The topic is `INSIDER_TRANSACTIONS_TOPIC`, set in the
  Deployment (`nordicLive.insiderTransactionsTopic`).
- **Language twins:** the first copy to arrive is published. The producer remembers what it
  sent per MAR reference number (the last 10 000, in memory). The other copy is published
  only when its trades are identical: key (person and transaction date), volume, price, type
  and currency. Signal's `UNIQUE (person_id, ticker, transaction_date, shares,
  transaction_code)` then stores one row. Only `person_role`, the nature text, `lang`,
  `mfn_news_id` and `url` differ. **The English copy wins role, price and filing date:**
  signal's upsert overwrites `filer_role`, `price_per_share` and `filing_date` only from an
  English MAR message, so the row ends up with the English values whichever copy came first.
  The poll later sends the English copy again, which changes nothing.
- **Copies that disagree:** when the other copy's trades differ, it is not published
  (`outcome="conflict"`, logged at `warn` with both reference and trades), so live never
  stores the same trade twice. Measured on Metso's full history (319 releases, 60 pairs,
  2016 to 2026-11), 10 pairs disagreed, all from 2020-07 to 2021-06: in 9, the English
  copy writes the volume with a dot as the thousands separator (`8.600`) and the parser reads
  8.6 (the Finnish copy has 8600); in 1 correction the transaction type differs. No pair from
  2022 on disagrees. If the English copy of such a pair comes after a published Finnish one,
  the poll's English message is a second row in signal; the cause is the parser, not this path.
- **Corrections** (`Correction:` / `Korjaus:`) reuse the original's reference number (Metso,
  2021-06-08 and 2021-06-09, `549300R0VN9C371W0E07_20210607225403_5`). A correction whose
  trades differ is therefore a `conflict` live, and the poll drops it too (it keeps the first
  `(reference_number, index)`), so both paths keep the original. A correction whose original
  did not parse is published by both.
- Unparsable, pre-MAR and zero-price releases are counted and skipped as in the poll, and
  never stop the queue. Without `KAFKA_BROKERS` the path is off (`insider = "disabled"`).
- The item's log line has `insider` = `queued`, `dropped` or `disabled`. The parse
  (`nordic_live.insider_parse`), the wait in the queue (`nordic_live.insider_queue`) and each
  `send insider.transactions` are child spans of the item's root span, and each message
  carries `traceparent` (`docs/guides/tracing.md`).
- Metrics: `nordic_live_insider_transactions_total{outcome}`,
  `nordic_live_insider_latency_seconds`, `nordic_live_insider_queue_depth`
  (`docs/guides/metrics.md`), panels on the `Nordic Live` dashboard.
- Expected latency: under 5 s from MFN publishing, as for `company_announcement` events.
  Nothing is batched or debounced.

Re-read a company's history for insiders only (no report events, the cursor is
neither read nor moved, safe to repeat):

```bash
kubectl --context orbstack -n chronicle create job nordic-insiders-now --from=cronjob/nordic-reports \
  --dry-run=client -o json | jq '.spec.template.spec.containers[0].env += [
    {"name":"NORDIC_INSIDERS_ONLY","value":"true"},
    {"name":"NORDIC_TICKER","value":"<TICKER>"},
    {"name":"NORDIC_MIC","value":"XHEL"},
    {"name":"NORDIC_INSIDERS_FROM","value":"2016-07-03"}]' \
  | kubectl --context orbstack apply -f -
```

(`nordic-reports --insiders-only --ticker <TICKER> --mic XHEL --from 2016-07-03` is the
same thing.) Check in signal's database:

```sql
SELECT date_part('year', f.transaction_date) AS year, f.transaction_code, count(*)
FROM insider_filings f WHERE f.ticker = '<TICKER>' GROUP BY 1, 2 ORDER BY 1, 2;
```

Known limits: `insider_filings` is `UNIQUE (person_id, ticker, transaction_date, shares,
transaction_code)`, so two trades of one person on one day with the same volume and
code keep only the first (the price differs); a corrected (amended) Finnish
notification adds a row instead of replacing the first (a Danish one replaces it, see
below); money is `DOUBLE PRECISION`.

A Finnish trade whose volume was misread (NEX-326: `1,034` read as `1.034`, before the
parser grouped thousands and checked the aggregate) is **not** replaced when the release
is parsed correctly and re-published: the volume is part of that key, so the corrected
row is added next to the wrong one. Repair a company by deleting its Finnish rows before
re-publishing its history:

```sql
DELETE FROM insider_filings
WHERE ticker IN ('<TICKER>', ...) AND transaction_date >= DATE '2016-07-03';
```

(only for tickers whose insiders all come from Finnish MAR releases, that is companies
on `XHEL`/`FNFI`; a volume such as `5,000` read as `5` is an integer, so the
`shares <> trunc(shares)` check alone does not find every misread row).

### Danish insider transactions

Denmark (`XCSE`, `FNDK`) has no register we read either: under MAR Art. 19(3) each issuer
publishes its managers' transactions as company announcements, which MFN carries. The
country's insider source is `InsiderSourceKind::EsmaReleases` (`model/src/nordic/dk.rs`),
a kind of its own because the releases use **ESMA's notification template** (Commission
Implementing Regulation (EU) 2016/523), not the Finnish FSA's layout: no reference number,
numbered sections 1-4, a price/volume sub-table. They are parsed by
`chronicle_lib::nordic::esma_release` and published to `insider.transactions` with
`source_registry = DK_MAR`, Kafka key and `transaction_id`
`DK_MAR:{TICKER}:{PERSON}:{DATE}`. Exactly like Finland, **`nordic-live` is the live path**
(the same insider queue and producer) and **`nordic-reports` the fallback and backfill**;
the item stays a `company_announcement` too.

- **Selection** (`esma_release::is_managers_transaction`, in the vocabularies of the
  country's languages): headlines such as "Trading in <issuer> shares by board members,
  executives and associated persons", "Transactions by persons discharging managerial
  responsibilities", "Notification of Executive's transaction", "Ledende medarbejderes
  transaktioner", "nærtstående personers handel", "Indberetning af insideres handel", or the
  form text itself ("Details of the person discharging managerial responsibilities",
  "Oplysninger om personen med ledelsesansvar"). A headline naming a share buyback or
  repurchase, a major shareholder (§ 38), treasury or own shares is never selected.
- **Parsing**: box tables (with or without a column of section numbers), markdown pipe
  tables and plain `a) Navn: ...` lines, in Danish and English; several persons (one form
  each) and several transaction blocks in one release; labels wrapped mid-word in narrow
  columns; prices wrapped over two lines. Person, role, initial/amendment, issuer and LEI,
  instrument and ISIN, nature (kept as written; a nature starting with a sale word is
  `SELL`, gifts, exercises and grants are recognised anywhere, only a nature starting with
  an acquisition word is `BUY`), each price/volume pair, date and venue. A volume of 0 or a
  missing price is not a trade.
- **Numbers** stay decimals and are read in the form's language (the language whose labels
  matched): `1.234,56` in Danish, `1,234.56` in English; a single separator followed by three
  digits follows the language (`5.000` is 5000 in Danish, `5,000` in English).
- **Refused, never guessed**: a block whose pairs do not add up to its stated aggregated
  volume, or a release whose prices of one currency differ by more than a factor of 100
  (a misread separator), is a parse error; the language twin, if any, is used instead.
  A difference of exactly **one share** is an issuer's typo, not a misread number (that
  moves a value by a factor of 1000): the pairs are published as written, with a warning
  (NEX-303).
- **Labelled rows**: when the rows are marked `(a)`, `(b)`… and the date field gives one
  date per label, each row takes the date of its label (NEX-299).
- `published_date` is the release date in Copenhagen.
- **PDF-only** releases (the form is an attachment) count as `form_not_in_text`; releases in
  the older Danish short form (number and market value, no unit price) count as
  `unsupported_form`. Neither is published; neither is a parse error.
- **Language twins** (Danish and English copies of one release, often the same second) are
  paired by a fingerprint of the release (local publish date and each trade's date, volume,
  price and currency; names and nature texts are left out, they are translated or misspelt).
  The poll keeps the English copy; live publishes the first copy and a copy **in the other
  language** with the same fingerprint only when its trades are identical, else counts it as
  `conflict`. A release in the same language with an equal fingerprint is a release of its own
  (two board members granted the same shares on one day) and is published. Signal keeps the
  English role, price and filing date, as for Finland.
- **A twin that spells a name differently** (one issuer does) is recognised in chronicle,
  the only place that sees both copies, never by equal trades alone: two persons with
  identical trades on one day are two releases. A copy is a misspelt twin of a copy in the
  other language only when no copy seen with its fingerprint has its names, each of its names
  is a variant of the other copy's (equal after folding case and diacritics, or three or more
  words with the same first word and one other word different; `insiders::similar_names`),
  and exactly one unpaired copy fits. Live then publishes the English copy with
  `MarReleaseDetail.replaced_person_name` (the other spelling) on each changed trade, and
  skips a local copy that follows an English one; the poll pairs its copies the same way and
  marks the English messages too. signal deletes only that named person's row for the same
  trade (ticker, transaction date, shares, code) and stores the English name. When it cannot
  tell (two candidates, or names that are not variants) nothing is replaced: at worst a
  trade is stored under both spellings, never one person's trade deleted for another's.
- **Amendments** (`Amendment` / `Ændring` / `Korrektion` in 2b) are published with
  `is_amendment = true` and `amended_transaction_id` = their own `transaction_id`. Signal then
  deletes that person's rows for the ticker and transaction date that came from the original
  or from an amendment filed earlier, and stores the amended trades (`insider_filings.is_amendment`
  marks them; the amendment arriving again, in either language, has the same filing date and
  keeps them). The original sent again later by the poll comes back until the amendment, sent
  after it in the same run, removes it again. An amendment that corrects the transaction date
  or the person's name has another `transaction_id`, so it cannot find the original and is
  stored beside it.
- Metrics: the MAR counters carry `country` (`FI`, `DK`); see `docs/guides/metrics.md`.

Measured on the registered Danish companies' full MFN history from 2016-07-03 (2026-11): of
361 managers' transaction releases, 176 (48.8 %) are PDF-only, 92 (25.5 %) use the short
form, 88 (24.4 %) are published and 5 (1.4 %) are refused (dates listed as `(a) 17 December,
(b) 18 December`, an off-by-one aggregate, a price outlier; the first two are read since
NEX-299 and NEX-303). Issuers differ completely: one
writes every form in the text, one only in PDFs, one only in the short form.

Backfill every Danish company (one Job per Danish MIC; without `NORDIC_TICKER` every company
on that MIC is read, safe to repeat):

```bash
for mic in XCSE FNDK; do
  kubectl --context orbstack -n chronicle create job "nordic-insiders-$(echo $mic | tr A-Z a-z)" \
    --from=cronjob/nordic-reports --dry-run=client -o json \
    | jq --arg mic "$mic" '.spec.template.spec.containers[0].env += [
        {"name":"NORDIC_INSIDERS_ONLY","value":"true"},
        {"name":"NORDIC_MIC","value":$mic},
        {"name":"NORDIC_INSIDERS_FROM","value":"2016-07-03"}]' \
    | kubectl --context orbstack apply -f -
done
```

(`nordic-reports --insiders-only --mic XCSE --from 2016-07-03`, and the same for `FNDK`; add
`--ticker <TICKER>` for one company.)

## Listing the registrations

`nexus companies list` shows what `company.tickers` holds, replayed by the
same code chronicle uses (`model::registry::topic`): the last message per
`<TICKER>:<MIC>` wins, a later registration adds the mappings it gives and
keeps the rest, and an unregistration removes the listing until it is
registered again. It needs only `KAFKA_BROKERS` (no database) and reads the
topic from the start to its current end without a consumer group.

```bash
nexus companies list                    # one row per active listing, sorted by MIC, ticker
nexus companies list --mic <MIC>        # one MIC only; an unknown MIC lists the known ones
nexus companies list --withdrawn        # also the unregistered listings and when
nexus companies list --json             # one JSON document on stdout
nexus companies list --brokers <HOST:PORT> --topic <TOPIC>
```

Columns: ticker, MIC, currency, name, MFN slug, ISIN, FI issuer; `-` is a
field no registration gave. Warnings go to stderr after the table (exit code
stays 0): a Nordic listing without an MFN slug, the same MFN slug or ISIN on
more than one active listing, and a message that cannot be decoded (with its
offset). An unreachable broker is one error line naming the brokers, exit 1.

## Unregistering

`nexus unregister <yahoo-symbol>` (or `nexus unregister <TICKER> --mic <MIC>`,
which skips the Yahoo lookup and also works for a delisted ticker) publishes the
same message with `unregister` set. The topic is replayed in order, so the last
message for a listing decides. The next `pdmr`, `nordic-reports` or
`nordic-calendar` run deletes the `companies` row together with its
`mfn_ingest_state` and `saxo_daily_bars_state` rows, and `saxo-stream` stops
fetching it from its next sweep. The US jobs (`chronicle`, `market`,
`earnings`, `filings`) drop it on their next run. The mappings go with the row;
registering the company again looks them up again. signal deletes its own
`companies` row straight away and skips the ticker's new events. Data already
stored (`special_events`, `daily_bars`, ...) is kept.

## Checking the MFN slug

The slug is the last path segment of the company's page on
[mfn.se](https://mfn.se): `https://mfn.se/a/<slug>`. To check the mapping, open `https://mfn.se/all/a/<slug>.json`: the items'
`author.tickers` should contain `<exchange_mic>:<ticker>`, compared uppercase
with spaces and hyphens removed (MFN's `XCSE:<TICKER> B` matches the registry's
`<TICKER>-B`), and, when `companies.isin` is set, `author.isins` should contain
it. Otherwise `nordic-reports` logs `mapping may point at the wrong company`
with both values.

## ISIN

The ISIN is the one identifier MFN, Saxo and Yahoo share whatever they call the
ticker; `saxo-stream` resolves instruments by it, and falls back to ticker text,
which Saxo does not always know. `nexus register` sends it when the MFN company
lists exactly one valid ISIN. Otherwise `nordic-reports` reads it from MFN's
`author.isins` the first time it fetches a company's feed (so after `mfn_slug`
is set) and stores it in `companies.isin` when that is empty; it never
overwrites one. When MFN lists several valid ISINs (several share classes) none
is stored; give it with `--isin` then (below).

### Share-class tickers

MFN's company search returns an issuer's `tickers` and `isins` as two separate
lists, and an ISIN carries no share class, so for an issuer with several classes
(`<TICKER>-A`, `<TICKER>-B`) nobody but the person registering can tell which ISIN
is this listing's. `nexus register` then sends none and warns.

`saxo-stream` resolves an instrument by its ISIN when set, else by the ticker
text as registered and with `-` as a space (`<TICKER>-B`, `<TICKER> B`), always
on the MIC's expected Saxo ExchangeId and refusing several matching stocks.
Saxo writes share classes in its own convention, so the ticker text does not
always find a class: such a company gets **no** Uic, so no daily bars, no live
quotes and no minute bars. It is counted in `saxo_unresolved_instruments`, named
in `saxo_instrument_unresolved{ticker,exchange_mic}` and the log line `Saxo
instrument unresolved`, and `SaxoInstrumentUnresolved` fires after 15 minutes.
(A share-class spelling fallback in the resolver is not built: Saxo's spelling
is unverified, NEX-337.)

The fix is the class's own ISIN (from the issuer's investor pages, or
`https://mfn.se/all/a/<slug>.json` → `author.isins`, matched to the class):

```bash
nexus register <TICKER> --mic <MIC> --isin <ISIN>
```

This works for an already registered company: the registration sets or replaces
`companies.isin` (a later registration without an ISIN keeps it). Signal stores
no ISIN, so nothing changes there. Within seconds `saxo-stream` syncs the row,
resolves the company again with the new ISIN (failures are never cached, and the
resolver's cache is keyed by ticker, MIC and ISIN), puts its Uic in the quote map
(`GET /quote` and `/quotes/stream` answer for it) and starts its daily-bar
backfill to 2015-01-01 at once, not at the next 18:30 sweep. No restart and no
`saxo_daily_bars_state` row is needed: a company that never resolved has none.
`saxo_unresolved_instruments` drops at the same reload. If it still does not
resolve, the log line says why (`not found`, `ambiguous`, `CFD only`).

## FI issuer name

Swedish listings only. `nexus register` queries FI's issuer autocomplete with
the MFN name; to look one up yourself, use part of the company name (not the
ticker) and copy the current name verbatim:
`https://marknadssok.fi.se/Publiceringsklient/sv-SE/AutoComplete/H%C3%A4mtaAutoCompleteListaFull?sokfunktion=Insyn&falt=Utgivare&sokterm=<part-of-name>`.
pdmr reads every registered company on a venue of a country with the FI
register (`FNSE` and `XSTO`, from `model::nordic`) and publishes each message
with the company's own MIC. Without `fi_issuer`, pdmr searches with the ticker,
which only works when the ticker is part of the issuer name; a company whose
ticker FI does not know is skipped with a warning naming ticker and MIC and
counted in the gauge `pdmr_companies_without_issuer`. Running `nexus register`
again fills `fi_issuer` in. Danish insider trades come from the issuers' MAR
releases instead, see "Danish insider transactions".

## SQL

Only needed when a lookup found nothing. Prefer `nexus register <yahoo-symbol>
--mfn-slug <slug>`; by hand, on the chronicle database:

```sql
UPDATE companies
   SET name      = '<display name>',
       mfn_slug  = '<slug>',
       fi_issuer = '<FI issuer name>'   -- Swedish listings only
 WHERE ticker = '<TICKER>' AND exchange_mic = '<MIC>';
```

Check that one row was updated (`UPDATE 1`). `UPDATE 0` means the company is
not registered yet (or has not been synced into `companies`).

## Report classification

`nordic-reports`, `nordic-calendar` and `nordic-live` need only the `mfn_slug`.
Report times are stored in Stockholm local time, which equals Copenhagen's; a
release after the close is handled by the reaction rules in signal.

One classifier decides whether an MFN item is a report, for the poll (and
`--backfill`), `nordic-live`, its Slack posts and signal's one-off correction:
`model::nordic::classify::classify_item`, with the word lists per language in
`model/src/nordic/lang/` (NEX-357). **When an item has a `sub:` tag, the tag
decides whether it is a report. Always.** The title decides only when there is
no `sub:` tag.

| MFN tags | Result |
|---|---|
| `sub:ci*` | Never a report or `report_correction`: a `company_announcement`, or a calendar notice (by its title, or tagged `sub:ci:calendar`). `sub:ci:insider` still goes to the insider parsers. |
| `sub:report*` | **Always a report**, the annual report document too, `:regulatory` or not. Two exceptions: a `Correction:` title is a `report_correction`, and a title that only announces a (changed) publication date is a calendar notice. |
| both `sub:ci*` and `sub:report*` | Not a report; logged and counted. |
| any other `sub:` tag | Not a report. |
| no `sub:` tag | The title rules below. |

Within `sub:report*` the tags and the title choose only the kind: (1) `sub:report:interim:q4`, both `annual` and `interim` tags, a year-end title (fourth quarter, year-end, full year) without a Q1-Q3 tag, or a January-December range: **annual**; (2) any other `interim` tag: **interim**; (3) `sub:report:annual` alone: **annual**, whatever the title says; (4) only `sub:report`: annual if the title mentions the year-end or the annual report, else interim.

**Annual report documents are reports**: stored as `annual_report` with `report_kind = annual`, like year-end results, with the same treatment everywhere (dashboards, price reaction, the reports channel in Slack, the analyst). Because a document often comes out in March or April close to the Q1 report, signal has two guards: an annual report never takes over a scheduled report whose fiscal period is known to be Q1-Q3 (nor does such a calendar entry fill an annual report), and an annual and a quarterly report on the same day are two reports, never a re-send correction of each other.

When the tags and the title disagree, the tags decide and the item is logged with its news id (`MFN sub: tag and title disagree`; `info` when only the tag says report, `warn` when only the title does or both families are present) and counted in `nordic_classifier_tag_conflicts_total{direction}` (`tag_says_report`, `title_says_report`, `both_tag_families`; in `nordic-live` and the `nordic-reports` push). A rising `title_says_report` is how a real report MFN tagged `sub:ci:other` would be noticed.

Title rules, only for items without a `sub:` tag: notices that only look like reports are never published: PDMR notices ("persons discharging managerial responsibilities", "transactions of executives", "related parties"), share buy-backs, voting-rights and major-shareholder notices (`hard_non_report_words` per language). A `:regulatory` item with report wording or a quarter mention is a report, annual when it covers the fourth quarter or the full year; the annual report document is not one.

### Correcting stored rows (NEX-357)

signal never changes the type of a release it already has (a re-delivery refreshes only its display fields), so republishing cannot repair rows stored under the old rules. `signal reclassify-nordic` does, once: it classifies every stored MFN row with a `sub:` tag again with the same classifier, turns reports tagged `sub:ci*` into announcements (merged with their other language version, English preferred, the earliest instant kept; calendar notices removed), announcements tagged `sub:report*` into reports (without `body_text`), restores the scheduled reports a wrong row took over (a future one under the same row id, so the analyst's target follows it again; a past one moves its expected fields to the real report), makes a report that had become a re-send correction because of a wrong row a report again, links corrections again and, applied, recomputes the affected companies' reactions. Without `--apply` it is a dry run: everything runs and is rolled back, and every change is logged (`reclassify-nordic change`), followed by a summary with the analyst queries to review. Running it again changes nothing.

```bash
kubectl --context orbstack -n signal exec deploy/signal -- signal reclassify-nordic \
  | jq -r 'select(.fields.change) | .fields.change'          # dry run: every change
kubectl --context orbstack -n signal exec deploy/signal -- signal reclassify-nordic \
  | jq 'select(.fields.analyst_decisions_query)'             # summary, companies, analyst queries
kubectl --context orbstack -n signal exec deploy/signal -- signal reclassify-nordic --apply
```

Afterwards refresh every calendar once with `--force` (an unchanged calendar is not sent again without it; signal applies an unchanged snapshot as a no-op) and, for each company whose rows became announcements (the summary's `companies`), backfill its feed to fill in their `body_text`. `--ticker`/`--mic` limit the backfill to one company: a backfill sends the company's old announcements again on `special.events`, which the analyst's profile consumer can take for board changes, so keep it to the affected companies:

```bash
kubectl --context orbstack -n chronicle create job nordic-calendar-force --from=cronjob/nordic-calendar \
  --dry-run=client -o json | jq '.spec.template.spec.containers[0].env += [
    {"name":"NORDIC_CALENDAR_FORCE","value":"true"}]' \
  | kubectl --context orbstack apply -f -
kubectl --context orbstack -n chronicle create job nordic-backfill-<ticker> --from=cronjob/nordic-reports \
  --dry-run=client -o json | jq '.spec.template.spec.containers[0].env += [
    {"name":"NORDIC_BACKFILL","value":"true"},
    {"name":"NORDIC_TICKER","value":"<TICKER>"},{"name":"NORDIC_MIC","value":"<MIC>"}]' \
  | kubectl --context orbstack apply -f -
```

A filtered backfill pushes its metrics as `nordic-reports-backfill`, never over the daily job's. Check: both counts are 0.

```sql
SELECT
  count(*) FILTER (WHERE event_type IN ('quarterly_report','annual_report','report_correction')
    AND EXISTS (SELECT 1 FROM unnest(tags) t WHERE t = 'sub:ci' OR t LIKE 'sub:ci:%')) AS reports_tagged_ci,
  count(*) FILTER (WHERE event_type = 'company_announcement'
    AND EXISTS (SELECT 1 FROM unnest(tags) t WHERE t = 'sub:report' OR t LIKE 'sub:report:%')
    AND NOT EXISTS (SELECT 1 FROM unnest(tags) t WHERE t = 'sub:ci' OR t LIKE 'sub:ci:%')) AS announcements_tagged_report
FROM special_events WHERE source = 'mfn' AND status = 'occurred';
```

## Trading holidays (Sweden, Denmark, Finland)

`trading_holidays` (signal DB) is seeded per **country**, not per MIC:
`FNSE`/`XSTO` use `SE`, `XCSE`/`FNDK` use `DK`, `XHEL`/`FNFI` use `FI` (`model::nordic`, via `alpha::calendar::country_for_exchange`).
Session hours per MIC are in the `exchanges` table (Copenhagen: 09:00-17:00
`Europe/Copenhagen`, no half days; Stockholm: 09:00-17:30, 13:00 half-day close;
Helsinki: 10:00-18:30 `Europe/Helsinki`, no half days; prices in EUR).

Denmark's calendar adds closures Nager.Date may not list: the Friday after
Ascension, 5 June, 24 and 31 December (fully closed), and Great Prayer Day
(Store Bededag) for years up to and including 2023.

Finland's calendar is computed, not read from Nager.Date (whose FI list has
Saturday-only holidays and lacks 24 and 31 December): 1 Jan, 6 Jan, Good Friday,
Easter Monday, 1 May, Ascension Day, Midsummer Eve (the Friday 19-25 June),
6 Dec, 24, 25, 26 and 31 Dec. Only weekdays are stored, so 6 and 26 December
count only when they fall on one. Source: Nasdaq's holiday schedule at
https://www.nasdaq.com/european-market-activity/trading-hours.

Seed from the Mac mini (`DATABASE_URL` set to the signal DB):

```bash
nexus calendar sync --country DK --from-year 2015 --to-year 2027
# or one year at a time:
nexus calendar sync --country DK --year 2026
```

Confirm (expect 11; 26 Dec 2026 is a Saturday):

```sql
SELECT count(*) FROM trading_holidays
WHERE country = 'DK' AND date BETWEEN '2026-01-01' AND '2026-12-31';
```

## Where reports are stored (`special_events`)

Nordic reports are stored **only by signal**, in `backtest.special_events`, with
the other special events; every dashboard reads them from there. chronicle
fetches, classifies and publishes `SpecialEvent`s on `special.events`, keyed
`"{ticker}:{exchange_mic}"` so one company's messages stay in order. chronicle
keeps only its read position, `mfn_ingest_state` (feed cursor, calendar hash).

| `event_type` | What | Notes |
|---|---|---|
| `quarterly_report` | Interim report (`report_kind = interim`) | |
| `annual_report` | Year-end report (`report_kind = annual`) | |
| `report_correction` | `Correction:` / `Rättelse:` items that correct a report (the title without the marker looks like a report; a correction of other news is a `company_announcement`), and same-day re-sends | signal links the report to its latest correction within 7 days (`superseded_by`) |
| `report_calendar` | Snapshot of a company's upcoming reports | not a row itself; applied to `status = 'scheduled'` rows |

`status` is `scheduled` (from the calendar; `occurred_at` is the expected
instant, `expected_date`/`expected_time` are Europe/Stockholm local and the time
is MFN's estimate) or `occurred` (released; `occurred_at` is MFN's
`publish_date`, UTC). `description` is the MFN headline, or the calendar label
for scheduled rows.

signal's rules (`signal/src/reports.rs`):

1. An MFN item (`(source, source_id)` = `("mfn", news_id)`) is stored once; re-deliveries refresh its display fields.
2. The sv/en twin of a release (same company, instant and type) is merged into one row; English wins.
3. A report (not a correction) fills the closest **scheduled** row of the company whose `expected_date` is within ±7 days of the release's Stockholm date (tie: the earlier date), keeping the expected fields. An annual report never fills a scheduled report whose `fiscal_period` is Q1-Q3 (it still fills a scheduled annual or Q4 report, or one of unknown period).
4. Otherwise a new `occurred` row.
5. A report on the same Stockholm date as an earlier report of the company **of the same type** becomes a `report_correction`; the earliest instant is the release the market reacted to. An annual and a quarterly report on one day are two reports.
6. A page calendar snapshot is diffed against the company's future page rows (see "Calendar sources" below); an entry matching an occurred report without expected fields (±7 days) fills them instead, except that an entry of a Q1-Q3 period never fills an annual report. Past scheduled rows stay ("expected, not seen"). An empty snapshot clears the future ones.

A transient database error in signal is retried with backoff before the offset is
committed, so no report event is lost. An error the schema causes is not retried: the
report is logged, counted in `signal_report_db_errors_total` and committed, and must
be replayed from MFN (alert `SignalReportRejected`, `docs/guides/metrics.md`).

## Released reports (`nordic-reports`)

The `nordic-reports` chronicle binary (CronJob in `infra/charts/chronicle/chronicle/`,
daily at 22:00 `Europe/Stockholm`) reads every
`FNSE`/`XSTO`/`XCSE`/`FNDK` company (`chronicle_lib::nordic::NORDIC_MICS`) with an `mfn_slug`, pages MFN's JSON news feed
`https://mfn.se/all/a/<slug>.json` newest first (following `next_url`), keeps
items authored by that slug, classifies them (see "Report classification") and
publishes reports (annual report documents included) and corrections. Calendar
notices are not published; every other item is a `company_announcement`.

- Incremental: paging stops once a page reaches items older than `feed_cursor − 1 day` (the overlap catches items MFN lists late; re-sends are harmless). A company with no cursor, or `--backfill`, pages to the end.
- The cursor moves to the newest published item's `publish_date` only after every message for the company was acknowledged by Kafka; a failed publish leaves it, and the next run re-sends.
- A calendar notice newer than the cursor at the start of the run triggers that company's calendar refresh at the end of the run.
- `report_kind` is `interim` or `annual` for periodic reports. Rule ("Report classification"): a `sub:` tag decides whether the item is a report and the tags then pick the kind; without one the headline needs report wording (`report`, `interim`, `half-year`, `year-end`, `annual`, `rapport`, …) or a quarter mention (`Q1`–`Q4`, `quarter`, `kvartal`) without business-news wording (`order intake`, `guidance`, `contract`, `agreement`, `secures`, `signs`, `market update`).

## Upcoming reports (`nordic-calendar`)

The `nordic-calendar` binary (daily CronJob, 06:30 `Europe/Stockholm`) reads
every company with an `mfn_slug`, fetches the public HTML page
`https://mfn.se/a/<mfn_slug>` and parses its "Kalender" table
(`table.table-calender`). Only the HTML page is used (MFN's `robots.txt`
disallows the JSON/RSS/XML feeds): one request per company per day, at least 2 s
apart, 20 s timeout, `429` honours `Retry-After`.

- Rows without `grey-background` are upcoming. Report labels (`Kvartalsrapport`, `Delårsrapport`, `Halvårsrapport`, `Bokslutskommuniké`, `Årsredovisning`, `Interim report`, `Quarterly report`, `Half-year report`, `Year-end report`, `Annual report`) become entries with `report_kind`, `fiscal_period` (`2026-Q3` / `2026`), `calendar_label` (original text), `expected_date` and the estimated `expected_time` (empty when MFN shows `-`). Non-report events (AGM, ex-dividend date, …) are ignored; unknown upcoming labels are logged at `warn`.
- The parsed calendar is published as one `report_calendar` snapshot (possibly empty), **unless** its hash equals `mfn_ingest_state.calendar_hash` (the last snapshot published); `--force` publishes regardless. The hash is stored after Kafka acknowledged the snapshot.
- **A parse failure publishes nothing** and keeps the stored hash; it is logged at `error` and the job exits non-zero.

## Calendar sources (chronicle)

`nordic-reports` and `nordic-calendar` emit two independent calendar sources on `special.events`, keyed `ticker:exchange_mic`; they never merge or rank them (signal does, see below).

- **The MFN page** (`nordic-calendar`, and `nordic-reports` after a calendar announcement): one `report_calendar` snapshot, only when its hash changed.
- **Calendar releases** (`nordic-reports`): for every feed item that is a financial-calendar release (tag `sub:ci:calendar` or a calendar-update headline; `parse_calendar_release`), one `report_calendar_release` event with `source_id` = the MFN news id, `url`, `lang`, `tags`, `description` = the title, `occurred_at` = the publish instant and `calendar` = its dated report lines (`fetched_at` = the publish instant). Both language twins are sent, each with its own news id, and a release with no readable dates is sent with no entries. Release events go out while the feed is read, before the calendar-announcement refresh of the page snapshot. Times in a release are issuer-local and are converted to Stockholm time (Helsinki 08:00 becomes 07:00); date-only entries stay date-only. chronicle keeps no state for releases: signal upserts per news id, so re-sending is harmless.
- **Company announcements** (`nordic-reports`, the fallback and backfill path; `nordic-live` is the real-time one): every feed item that is not a results report, a report correction, a calendar notice or a calendar release (`announcement::is_company_announcement`) is also published as one `company_announcement` event (`source = "mfn"`, `source_id` = the MFN news id, `description` = the title, `occurred_at` = the publish instant, `report_kind = ""`, `text` = the release's plain text, trimmed and cut to 256 KiB on a char boundary). Regulatory or not, and Finnish managers' transactions too (in addition to their `insider.transactions` messages). Each language version is its own event; signal merges them and dedupes by `(source, source_id)`. The events count towards the cursor like reports, and `--backfill` re-emits the history. The poll adds no latency to the live path: it only catches what the live path missed.
- **`nordic-calendar --scan-releases[=<months>]`** (default 18) first pages each mapped company's news feed back that far and sends a `report_calendar_release` for every calendar release found, then runs the normal page refresh. Run it once after signal can handle the event type, and whenever a company is registered late.

## Company announcements (signal)

signal stores each `company_announcement` event as one `occurred` row in `special_events` (`event_type = 'company_announcement'`, `report_kind` and `fiscal_period` NULL, `is_correction = false`) with the release text in `body_text` (`NULL` when MFN has none; `NULL` on every other row). Rules (`signal/src/announcements.rs`):

- An item is stored once per `(source, source_id)`; a re-delivery (poll re-run, `--backfill`) refreshes `description`, `url`, `lang`, `tags`, `body_text` and `company_name` and is otherwise a no-op.
- **Language twin:** an item merges into an existing announcement row of the same company with a different non-NULL `lang`, **equal tag sets** and `occurred_at` within 120 s (`TWIN_WINDOW_SECS`, shared with reports). English wins: the row takes the English `source_id`, text and fields and keeps its `id` and the earliest `occurred_at`. If several rows match, the closest in time, then the lowest `id`, is used.
- Two different announcements of the **same language** in the same second are two rows, and an sv and an en item with different tags are two rows (a missed merge is preferred over merging unrelated releases). This differs from reports, which match twins at the same instant whatever the language.
- `special_events_dedup_idx` (company, type, instant) no longer covers announcements; `special_events_source_idx` does.
- Announcements never fill or match a scheduled report row, and reports, corrections and calendar handling ignore them.
- Invalid events (no ticker, MIC or UUID `source_id`, `occurred_at <= 0`, non-empty `report_kind`) are logged at `warn` and skipped. A database error blocks the consumer and retries with backoff, like reports.
- The twin lookup is an index scan on the `occurred_at` range; it is cheap even with tens of thousands of announcements.
- **Price reaction:** each announcement row gets the same share-price reaction columns as a report (`release_session`, `reaction_date`, `base_close`, `reaction_close`, `move_pct`, `data_status`, `needs_review`, definitions in CLAUDE.md and `signal/src/reactions.rs`). A twin merge keeps the earliest `occurred_at`, so the session is that of the first publish. **Limitation:** a day's move has many causes. When a company publishes a report and an announcement, or several announcements, on one day they all get the same reaction day and the same `move_pct`; the move is not attributed to one release. Prices are unadjusted, so `needs_review` flags `|move| > 40` %. Saxo's closes are also not dividend-adjusted (checked in production, NEX-215): a reaction day that is the company's ex-dividend day includes the dividend drop (for example a company whose half-year dividend goes ex on its Q3 report day; the drop is roughly dividend / previous close, often 1-2 points). It is not flagged, because no dividend source exists; MFN's calendar lists `X-dag` rows, which the calendar parser ignores today. The dashboard panel description states the caveat. Storing an announcement recomputes only its own row; the startup sweep recomputes only rows never computed, not `ok`, or with a reaction day within 10 days of today (3 companies x 2 000 announcements: first sweep about 2.2 s for 6 000 rows, the next one 7 ms and 0 rows).

## Calendar sources (signal)

chronicle only emits source data; signal decides which source wins. No extra tables: the sources live in `special_events` as scheduled rows.

| Event | Rows | Timestamp (`calendar_fetched_at`) |
|---|---|---|
| `report_calendar` (the MFN page) | `source = 'mfn'` | the snapshot's `fetched_at`, **per report** |
| `report_calendar_release` (one financial-calendar release; `source_id` = MFN news id, `url`, `lang`, `description` = title) | `source = 'mfn_release'`, `url` = the release, `source_id` stays NULL | the release's publish instant |

- A page snapshot is a **diff per report**: a report whose date did not move keeps its row and timestamp, a moved or new report gets the snapshot's `fetched_at`, a future page row missing from the snapshot is deleted. A snapshot older than the newest page row's timestamp is ignored (release rows do not count).
- A release adds rows of its own. Language twins (same publish instant) count once, English preferred; a later release replaces an earlier release's row for the same report; an older one is dropped. Re-delivery gives the same rows.
- **Same report** = same `report_kind` and, when both periods are known, the same `fiscal_period`; otherwise the same kind within ±7 days. Same report and same date: the page row wins (it has a time) and the release fills a missing period. **Different dates: the row with the newer `calendar_fetched_at` wins** (a tie goes to the page) and is logged at `warn`.
- The loser keeps its row and points at the winner with `superseded_by` (on scheduled rows; on occurred rows the same column still means "corrected by"). The links are cleared and recomputed after every page snapshot or release. **Readers use scheduled rows with `superseded_by IS NULL`** (`source IN ('mfn','mfn_release')`). When the released report arrives it fills the winning row and the losing rows are deleted.

## After deploying NEX-171

chronicle's migration drops `report_releases`; the history is rebuilt in
signal from MFN. Once signal and chronicle run the new image:

```bash
kubectl --context orbstack -n chronicle create job nordic-backfill --from=cronjob/nordic-reports \
  --dry-run=client -o json | jq '.spec.template.spec.containers[0].env += [{"name":"NORDIC_BACKFILL","value":"true"}]' \
  | kubectl --context orbstack apply -f -
kubectl --context orbstack -n chronicle create job nordic-calendar-now --from=cronjob/nordic-calendar
```

Check in `backtest`:

```sql
SELECT ticker, event_type, status, count(*), min(occurred_at), max(occurred_at)
FROM special_events
WHERE source = 'mfn'
GROUP BY 1, 2, 3
ORDER BY 1, 2, 3;
```

## Nordic Reports dashboard

Grafana → folder **Nexus** → **Nordic Reports** (`uid nexus-nordic-reports`, template
`infra/charts/nexus/grafana/templates/dashboard-nordic-reports.yaml`). It reads only
`special_events` (datasource `nexus-postgres`): pick a company, see its upcoming dates
(`status = 'scheduled'`, the time is MFN's estimate or "not announced"), its past
reports with the share-price move on the reaction day (`move_pct`, or the `data_status`
text when there is no price), the move per report, and how its releases were timed
against the Stockholm session. The panels ignore the time picker and always show the
company's whole history. A company appears in the dropdown once it has an MFN report
event; the display name comes from `companies.name` (`name` in the registry).

## Live listener (`nordic-live`)

A Deployment (`infra/charts/chronicle/chronicle/templates/deployment-nordic-live.yaml`, 1 replica, `Recreate`) that
connects to MFN's **unofficial** WebSocket `wss://mfn.se/all/s/nordic.json` and **logs** every new item from a company
with an `mfn_slug` the moment it is published, and can post results releases to Slack (below).

When `KAFKA_BROKERS` is set (it comes from `chronicle-secret`), every new report or correction is also published to
`special.events` within seconds, as the same `SpecialEvent` the poll builds (`events::release_event`, keyed
`ticker:exchange_mic`), so it leaves "Upcoming reports" straight away. This does not depend on Slack. signal stores an MFN
item once per `(source, source_id)`, so the poll sending it again later changes nothing; the `nordic-reports` poll stays the
fallback and covers anything missed while the socket is down (the stream has no replay; see *Connection rotation* for how
a gap is avoided). Calendar notices are not published. Its only database write is
the Slack claim row in `slack_report_posts`.

### Company announcements in real time

Every new item that is a company announcement (`announcement::is_company_announcement`: not a report, correction, calendar
notice or calendar release) is also produced as a `company_announcement` event, built by the poll's own
`events::announcement_event` and keyed `ticker:exchange_mic`, so it reaches signal within seconds instead of at the 22:00
poll. The poll stays the fallback and backfill; both produce the same event and signal dedupes by `(source, source_id)`.

```
socket reader ──► parse + classify ──► Emitter::offer (bounded queue, 10 000) ──► producer task ──► special.events
                        │                      full: drop + count                  retry 100 ms → 30 s, give up at 5 min
                        └─► "already ingested" lookup, Slack (independent of emission)
```

- The reader never waits for Kafka. Events are queued right after parsing, before the signal lookup, so neither the lookup
  nor Slack can delay or suppress them (every announcement is emitted, even one the poll already stored).
- One producer task sends in order. A failing send is retried with exponential backoff (100 ms doubling to 30 s) for up to
  5 minutes, then logged at `error`, counted as failed and skipped. The producer uses `linger.ms=5`, `acks=all` and
  `enable.idempotence=true` (`KafkaSink::low_latency`).
- Without `KAFKA_BROKERS` the pod starts, logs `emission is off` once and keeps logging and posting to Slack.
- The `company_news` log line has `emit` = `queued`, `dropped` or `disabled` for announcements.
- Metrics: `nordic_live_events_total{result="sent|dropped|failed"}`, `nordic_live_emit_latency_seconds` (receive time to
  Kafka acknowledgement; target p99 under 1 s) and `nordic_live_emit_queue_depth`. Dashboard `Nordic Live`; alert
  `NordicLiveEmitLosingEvents` (any dropped or failed in 15 minutes, for 5). Dropped and failed events are recovered by the
  poll.

### Connection rotation

MFN is behind Google Cloud's HTTP(S) load balancer, whose backend timeout is the maximum lifetime of a WebSocket: every
connection is reset **300 s** after it was opened, with or without traffic, and nothing sent on it changes that. The stream
has no replay, so nordic-live opens the next connection before the current one is cut (NEX-379), and normally at least one is
always open:

- At `MFN_ROTATE_AFTER` (default `270s`, counted from the upgrade) the next connection is opened, with a 10 s timeout, while
  the current one keeps reading. Once it is up, both feed the same path; `SeenSet` drops the second copy of an item
  (`nordic_live_duplicate_items_total{path="socket"}`).
- The old connection is closed `MFN_ROTATE_OVERLAP` (default `20s`) after the new one is up, unless the load balancer cut it
  before. It is never closed before the new one is up, and never more than 2 are open.
- If the new connection cannot be opened, the old one is kept and the attempt repeated with the reconnect backoff. If the new
  one is lost during the overlap, the old one is kept past the overlap and replaced again.
- Only when the last open connection ends is there a gap: `MFN connection lost, backing off` (`warn`), reconnect, catch-up.
  Its length goes to `nordic_live_uncovered_seconds_total`; alert `NordicLiveSocketGaps`.
- When 3 connections in a row end before `MFN_ROTATE_AFTER` at about the same age (within 10 s, no 3000 close), one `warn`
  gives that age: MFN's limit became shorter, so lower `MFN_ROTATE_AFTER`. It is never adjusted automatically.

| Setting | Default | Valid (checked at startup) |
|---|---|---|
| `MFN_ROTATE_AFTER` | `270s` | `60s` to `280s`, and above `MFN_PING_INTERVAL` |
| `MFN_ROTATE_OVERLAP` | `20s` | `1s` to `60s` |

### Catch-up after a gap

The WebSocket has no replay, so items published while no connection is open are never sent.
After every connect that follows a gap (the first after startup, and a reconnect when no other connection was open; not a
rotation, which leaves none) a catch-up task reads MFN's HTTP feed of
the same stream, `MFN_FEED_URL` (default `https://mfn.se/all/s/nordic.json`, newest first, `next_url` paging), and closes
the gap within seconds. The socket never waits for it.

- **Watermark:** the newest `publish_date` processed, from the socket or a catch-up, kept in chronicle's single-row table
  `nordic_live_state` (written at most every 10 s, and on shutdown), so a restart catches up from where it stopped. With
  no row it starts 15 minutes back.
- **How far:** pages are read until one reaches items older than `watermark - 2 min`, at most 50 pages and never beyond
  24 h (both logged at `warn`; the 22:00 poll covers the rest). Each page has a 10 s timeout and is retried 3 times with
  backoff (`backon`); if it still fails the run is abandoned until the next connect after a gap.
- **One at a time:** connects that arrive together cause one run; a connect during a run causes a single follow-up run.
- **Same path:** the items, oldest first, go through exactly the code of a socket item (`Companies::find`, `SeenSet`,
  classification, emission to `special.events`, Slack), so an item the socket delivered is skipped and a company's events
  stay in order. `SeenSet` holds 10 000 ids and only registered companies' items are inserted, which covers a 24 h window.
- **Slack freshness:** only results releases and announcements published within the last `SLACK_MAX_AGE_MINUTES` (default 15)
  are posted. Older ones are emitted and logged (`slack = "stale"`), never posted, so a long outage does not cause a burst of stale posts.
- Metrics: `nordic_live_catchup_runs_total{result="ok|capped|failed"}`, `nordic_live_catchup_items_total` (relevant items
  that were new; non-zero means the socket missed something), `nordic_live_catchup_pages_total` and
  `nordic_live_watermark_lag_seconds`. Both are on the `Nordic Live` dashboard. Alert `NordicLiveWatermarkLag`: lag over
  3600 s for 15 minutes (Mon-Fri 06:00-20:00 UTC only) (Nordic markets publish around the clock; if this is noisy at night, give it a schedule instead of
  silencing it). One `info` line per run: pages, items, new relevant items, watermark before and after.

```bash
kubectl --context orbstack -n chronicle logs deploy/nordic-live -f
```

- Each new relevant item is one structured log event with `event` = `report_released` (a results release) or
  `company_news`, plus `news_id`, `ticker`, `exchange_mic`, `publish_date`, `received_at`, `latency_ms`, `lang`, `tags`,
  `source`, `report_kind`, `is_correction`, `calendar_update`, `title`, `url` and `attachment_urls` (the PDFs). Classification
  is the same code as the poll (`chronicle_lib::nordic::classify`).
- Every 10 minutes: `nordic-live: N items seen, M relevant`. Registered companies are reloaded every 10 minutes.
- `already ingested by poll`: the item is already in signal's `special_events` (`source = 'mfn'`, `source_id` = the MFN
  news id), checked through `SIGNAL_DATABASE_URL` (read-only). If that lookup fails, the item is logged anyway.
- Keepalive (NEX-376), per connection: a connection is reset after 120 s without traffic, so nordic-live sends a WebSocket ping every
  `MFN_PING_INTERVAL` (default `30s`; above 0 and below `120s`, checked at startup), the first one interval after
  connecting. A ping that cannot be sent within 5 s ends the session (`reason="error"`). A ping with no pong within 2
  intervals (60 s by default) ends it too (`reason="timeout"`, a `warn` with the time since the last pong,
  `nordic_live_pong_timeouts_total`). 15 minutes without any frame is the second guard.
- Reconnects when no other connection is open: close code 3000 at once (debug log); anything else, an unexpected reset included, is a `warn` and backs off
  10 ms doubling to 15 s, each wait jittered to 1-2x (so under 30 s; reset after 60 s up).
- Env: `MFN_WS_URL`, `MFN_PING_INTERVAL` (chart `nordicLive.pingInterval`), `MFN_ROTATE_AFTER`, `MFN_ROTATE_OVERLAP`, `DATABASE_URL`, `SIGNAL_DATABASE_URL` (optional), `SLACK_BOT_TOKEN`, `SLACK_CHANNEL` and `SLACK_ANNOUNCEMENTS_CHANNEL` (optional, see
  below), `SLACK_API_URL`, `METRICS_PORT` (9464), `RUST_LOG`, `LOG_FORMAT` (`json` default or `text`).

### Inderes newsrooms (non-regulatory press releases)

Small orders are often published as **non-regulatory press releases**. A company whose newsroom runs on Inderes publishes
those "internally", and MFN's feed and WebSocket leave them out, so without this the order path never sees them (NEX-362).
Inderes and MFN are one platform: an Inderes publication id **is** the MFN `news_id`, with the same title and publish
instant. nordic-live therefore polls the company's newsroom widget and publishes each new non-regulatory release as an
ordinary MFN **company announcement**: `event_type = company_announcement`, `source = mfn`, `source_id` = the Inderes id,
keyed `ticker:exchange_mic`, `occurred_at` = `publishedAt` in whole seconds, the title, `lang` and the text, no tags and no
URL (what MFN gives a non-regulatory Inderes release, MFN `source` `ind`). It is always an announcement, never a report,
correction or calendar release, whatever its title says. signal (storage, language twins, price reactions) and the analyst
(order trading, one decision per news id) handle it unchanged; if MFN ever carries the same release, it is the same row and
the same decision. The items arrive through the announcement path of the socket (emit queue, producer, Slack's
announcement channel, one trace per item starting at `publishedAt`, `nordic_live.path = inderes`).

**Finding the widget id** (an owner step per company, after checking its media or news page):

1. Open the company's media / news page (the one listing press releases, not only company announcements) and view the
   page source.
2. Find `<script class="InderesWidget" data-widget-id="<org>-<uuid>" ...>`. A company can have several: take the
   `PublicationArchive` widget whose list includes press releases. An investor-page widget often shows company
   announcements only and is the wrong one.
3. Register it: `nexus register <TICKER> --mic <MIC> --inderes-widget <org>-<uuid>`. The summary line shows
   `Inderes widget <id>`. It goes on `company.tickers` (`TickerRegistration.inderes_widget_id`) to signal's and chronicle's
   `companies.inderes_widget_id`; nordic-live syncs chronicle's table from the topic at startup and every 10 minutes and
   picks the company up at its next reload. A later registration with another id replaces it; one without keeps it.

Companies without a widget id are untouched.

**How it polls** (`chronicle_lib::nordic::live_inderes`, a task of its own, never on the socket reader):

- The global widget token is read from `https://widgets.inderes.fi/widget` (`window.inderesWidgetsToken`) at startup,
  every hour and at once after a 401/403, after which the request is retried once. It is never logged and is not ours,
  so it is not in Vault. An expired token never stops the MFN path.
- Each company is listed with `GET <base>/widgetProps/PublicationArchive?widgetId=<id>&lang=en&startDate=<watermark - 10 min>`,
  every 5 s from 06:00 to 23:00 in its exchange's time zone on its trading days (signal's `exchanges` and
  `trading_holidays`; without them, weekdays) and every 60 s otherwise (`INDERES_POLL_INTERVAL_SECONDS`,
  `INDERES_IDLE_POLL_INTERVAL_SECONDS`). The endpoint answers for one widget per request, so each company has a task of its
  own: companies run concurrently, with at most one request in flight per company, and their first polls are spread evenly
  across the interval so they do not all fire at once.
- Skipped: entries tagged `STOCK_EXCHANGE_RELEASE` (MFN carries them), entries whose id is not a UUID (`cision-<org>-<n>`:
  distributed by Cision, which MFN carries under its own news id), entries dated in the future (never published early,
  they may be under embargo) and ids already handled.
- The text comes from `GET <base>/widgetData?type=Publication&publicationId=<id>`: the HTML `content` turned into plain
  text the way MFN makes the text of the same release (paragraphs, line breaks, 80 columns). Each other language version
  in `translations` is published as its own event, like MFN's language versions; signal merges them into one row.
- **Watermark:** the newest `publishedAt` handled, per company, in chronicle's `inderes_live_state`. A restart lists from
  it minus 10 minutes (ids within the overlap may be sent again, which signal and the analyst dedupe). **A company's first
  poll sets it to now and publishes nothing**: history is only published by the backfill.
- **Backoff:** a failed poll (`error`, `unauthorized`, `invalid`, `rate_limited`) is counted
  (`nordic_live_inderes_polls_total`) and the company's next poll waits its interval doubled per failure in a row, at most
  5 minutes (the stale alert fires at 10). A 429 pauses **every** company for its `Retry-After` (60 s without one, at most
  5 minutes), since the limit is per client. A token read again after a refusal that is refused too is not read again for a
  minute, and a failing loader is asked again after 5 s, doubling. A release or translation that answers a permanent 4xx
  (deleted, a draft) is counted `invalid` and skipped, so it never holds the watermark back; transport errors, 5xx and 429
  are retried. An unexpected response shape is counted as `invalid` and logged once per company. One honest `User-Agent`.

**Latency:** at most the 5 s interval, plus about 0.7 s for the two requests, plus however long Inderes takes to list an item
after `publishedAt` (unknown; measured by `nordic_live_inderes_publish_to_emit_seconds`). Outside the polling hours, at most
60 s plus the same.

**Backfill** of a company's whole history (one list request without `startDate`, then the text of each non-regulatory
release at most 2 requests per second, sent straight to `special.events`; old releases start no analyst work, NEX-358):

```bash
kubectl --context orbstack -n chronicle exec deploy/nordic-live -- nordic-live --inderes-backfill <TICKER>:<MIC>
```

Metrics in `docs/guides/metrics.md` ("nordic-live: Inderes newsrooms"); alert `NordicLiveInderesStale`.

### Slack notifications

Each results release (`report_released`: a quarterly, half-year or annual results release) is posted to one Slack
channel as plain facts: company and ticker, report and period, the release time in the exchange's own time zone with the
session (`pre-open`, `intraday`, `after close`, `non-trading day`), the headline, and links to MFN and the first PDF.
Not posted to the reports channel: company announcements, corrections, calendar notices, and items the poll already stored.

Company announcements (`company_news` items for which `is_company_announcement` holds, the same predicate as the poll's
`company_announcement` events, so guidance changes, M&A, management changes, AGM notices, insider releases and PR) go to a
**separate** channel with the same bot token, worker and claim table (`kind = 'announcement'`). No item goes to both
channels. Posting is live-only: an announcement the WebSocket missed is stored by the poll but not posted. Format:

```
📣 *<Company> (<TICKER>)* · Regulatory          "Regulatory" only when the tags contain ":regulatory"
4 Nov 2026 08:00 CET · pre-open                  local time in the exchange's zone, plus the session
<headline without issuer prefix>
<MFN> · <PDF>                                     links only when known
```

**Enable it**

1. Create the channel and `/invite` the Argo CD notifications Slack app (the bot token is that app's: Vault
   `nexus/argocd-notifications`, property `SLACK_TOKEN`, scope `chat:write`; posts show under the app's name).
2. Copy the channel **ID** (channel details, bottom), not the name, into `nordicLive.slackChannel` in
   `infra/charts/chronicle/chronicle/values.yaml`. Empty keeps report posting off (logged once at startup).
3. Announcements go to `nordicLive.announcementsChannel` (env `SLACK_ANNOUNCEMENTS_CHANNEL`), set to
   `C0CJCPE3UAW` (#announcements); the app must be invited there too. Setting it empty turns announcement posting off (`Slack announcement posting disabled` at `info`,
   and `slack = "disabled"` on the items' `company_news` lines). The two channels are independent; no new secret.

**How it behaves**

- Posting runs in its own task behind a queue of 256; the WebSocket loop never waits for Slack. A full queue drops the
  post (`slack queue full or closed, post dropped`, error) and nothing else is affected.
- Exactly once: a row in chronicle's `slack_report_posts` is claimed before posting. Language twins within 120 s share a
  row: reports with the same report kind, announcements with equal tag sets and a different language (two same-language
  announcements in one second are two releases). Reports and announcements never share a row (`kind`). A non-English post is replaced
  (`chat.update`) when the English twin arrives later; the other way round changes nothing. A claim older than 10 minutes
  is taken over; after 5 attempts a row is never retried.
- The session is computed from the `exchanges` and `trading_holidays` tables of signal's database
  (`SIGNAL_DATABASE_URL`, reloaded every 10 minutes) with `model::session`, the same code signal uses for price
  reactions. Without that database, or for a year the calendar does not cover, the message simply has no session.
- The company name is `companies.name` without a trailing ` (TICKER)`, else MFN's `author.name`, else the ticker.
- Logs: the `report_released` and announcement `company_news` lines get `slack = "queued"` (or `"disabled"`); the outcome
  follows in a `slack_post` event with `kind` (`report` or `announcement`) and `slack` = `posted`, `updated`, `skipped_already_posted`, `in_flight` or `failed`.
- Metrics (`:9464/metrics`, scraped by the `nordic-live` job; the full list is in `docs/guides/metrics.md`): `nordic_slack_posts_total{kind="report|announcement",result="posted|updated|failed|dropped"}`
  and `nordic_live_events_published_total{result="published|failed"}` (a failed publish is left to the poll).
  The alert `NordicSlackPostsFailing` fires on any failed post in 30 minutes; look for `slack post failed` in the logs for
  Slack's error code (`invalid_auth`, `missing_scope`, `channel_not_found` or `not_in_channel` mean the token, the scope or
  the channel invite).
