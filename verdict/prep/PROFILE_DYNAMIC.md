Refresh the dynamic profile of the company in `input.json`.

Your working directory has:

* `input.json`: the company (`ticker`, `exchange_mic`, `name`, `isin`, `mfn_slug`,
  `currency`), its `languages`, the `current_profile` (what the analyst holds now,
  every fact with its source and date), `since` (when the profile was last refreshed)
  and the `announcements` the company published since then, newest first;
* `announcements/<lang>__<news_id>.txt`: the text of each listed announcement, as MFN
  published it (the title, a blank line, the text, cut after 40000 characters). Not
  every announcement is in the directory when MFN no longer lists it;
* `schema.json`: the profile schema. The dynamic sections are `board`, `management`,
  `shareholders`, `guidance`, `announcements_summary` and `short_positions`. Static
  sections and derived ones (`upcoming_events`, `insider_transactions`) are not yours,
  and an upload that contains them is rejected.

`input.json` has a `mode`. For `dynamic` refresh every dynamic section. For `section`
refresh **only** the section in `input.json`'s `section`, and write facts for no other.

Steps:

1. Read `input.json` and the `current_profile` of your sections.
2. Read the announcements, newest first. They tell you what changed: a new CEO or board
   member, a changed guidance, a new large shareholder, the results of an offering.
3. Check the sources the announcements do not cover: the company's investor relations
   pages (management, board, shareholders, guidance), the national short position
   register of the company's country (Sweden, Denmark or Finland), the exchange.
4. Write `facts.json` as the profile agent guide describes. For each section key:
   * **unchanged**: send the fact again exactly as it is in `current_profile`, with its
     **original** `as_of`, `source_name` and `source_url`. The analyst stores nothing
     for an unchanged value;
   * **changed**: send the new value with the date and source of what changed it (the
     announcement or page that says so); it supersedes the old one;
   * **not found, or no longer true**: leave it out. Do not delete a fact by omission
     and do not guess. If something ended (a board member left), the new value
     lists who is there now.
5. `announcements_summary.items` lists the material announcements of the **last three
   months** (the ones in `input.json` and the ones still in `current_profile` that are
   less than three months old), each with the date, a title, why it is material and
   its URL. Material means it can move the share price or says something about the
   business: results, guidance, orders, management and board changes, financing,
   acquisitions, disputes. Routine notices (a notice of a meeting, a number of shares)
   are not.
6. Read `facts.json` back and check it against `schema.json` yourself: every key is in
   the schema, every value has the shape, every `as_of` is `YYYY-MM-DD` and not in the
   future.

If the company cannot be profiled at all (it is not what the input says, no public
source), write `abort.json`: `{"abort": "<reason>"}`.

If a source you could not reach would have helped (a forum, a register or a provider
behind a login), list a data request for it in `data_requests` of `facts.json` (or
`abort.json`); the profile agent guide says how, and what makes a good `why`.
