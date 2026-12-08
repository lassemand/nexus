Build the static profile of the company in `input.json`.

Your working directory has:

* `input.json`: the company (`ticker`, `exchange_mic`, `name`, `isin`, `mfn_slug`,
  `currency`), its `languages`, the `reports` (the newest annual and interim report
  releases) and, when this is a refresh, the `current_profile`;
* `reports/<kind>__<lang>__<news_id>.txt`: the text of each listed report, as MFN
  published it (the title, a blank line, the text). Read the annual report first: its
  segments, geographies, customers and risks are the best source you have;
* `schema.json`: the profile schema. `sections` lists, for each section, its `keys`,
  each key's `shape` and whether it is `timeless`. The six sections you build are
  `identity`, `classification`, `business`, `competitors`, `dependencies` and
  `watched_kpis`. The other sections are not yours and an upload that contains them is
  rejected.

Steps:

1. Read `input.json`, then the reports.
2. Search for what the reports do not say: the company's site and investor relations
   pages, the exchange, regulators, reference pages. Check the name, ISIN and share
   classes against a second source.
3. Write `facts.json` as the profile agent guide describes: one fact per
   `section/key` you can source, each with `source_name`, `source_url` and, where the
   guide says so, `as_of`.
4. Read `facts.json` back and check it against `schema.json` yourself: every key is
   in the schema, every value has the shape, every required field is there, every
   date is `YYYY-MM-DD`, nothing is dated in the future.

What a good profile has:

* `identity`: `names` (legal and short name), `isins` (every listed class), `share_classes`
  (with votes per share and whether listed), `reporting_currency`, `fiscal_year_end`;
* `classification`: `gics` with all four levels **only when a source states it** (the
  company, the exchange, an index provider); otherwise leave `gics` out. A `description` of
  what sets the company apart within its industry is welcome, and may say which sector it
  most likely belongs to if it labels that as your own analysis;
* `business`: what it sells to whom, the `segments` with revenue shares of the latest
  fiscal year, the `geographies` with theirs;
* `competitors`: the listed and unlisted companies it competes with, each with `why`;
  the ticker and MIC only when listed and you are sure;
* `dependencies`: main `customers` and `suppliers` the sources name, and `concentration`
  (how much of revenue or cost the largest ones are);
* `watched_kpis`: the KPIs analysts and the company's own releases focus on, how the
  company reports each, and **why the market reacts to it**.

Write nothing you cannot source. When this is a refresh, correct what changed and keep
what is still true. If you cannot build the profile at all, write `abort.json`.

If a source you could not reach would have filled part of the profile, list a data
request for it in `data_requests` (the profile agent guide says how, and what makes a
good `why`).
