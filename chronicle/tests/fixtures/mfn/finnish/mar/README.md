# Finnish MAR Art. 19 release fixtures (NEX-206)

`content.text` of real MFN releases (`https://mfn.se/all/a/<slug>.json`), unedited.

| File | Issuer (slug) | news_id | Layout |
|---|---|---|---|
| `metso_ceo_en.txt` | Metso (`metso-2`) | `9954de80-88dd-5084-a03b-4b42e17c1644` | box-drawn, en |
| `metso_ceo_fi.txt` | Metso (`metso-2`) | `0d603af2-5858-58ee-a4e4-821966dc8200` | box-drawn, fi (`Nimi`, `0,00 euroa`) |
| `metso_korjaus_fi.txt` | Metso (`metso-2`) | `cab5cce9-2cd0-53f9-a921-103b35780497` | "Korjaus" re-issue, close associate, `13 000` |
| `kesko_amendment_en.txt` | Kesko (`kesko`) | `669fabd0-e75b-5513-93ca-b2453cb30fee` | **Amendment**, close associate, 21 price lines in 8 blocks |
| `wartsila_close_associate_en.txt` / `_fi.txt` | Wärtsilä (`wartsila`) | `d09646ec-fad3-5da3-a778-cbbaa8012683` / `6a75a7ee-2271-5a16-9aae-4dc5c1221330` | plain, close associate, 2 blocks |
| `wartsila_multi_fi.txt` | Wärtsilä (`wartsila`) | `eeb15b29-5a0d-5dcd-b687-5e976bfb525a` | plain, fi, option exercise + sale |
| `hiab_plain_en.txt` | Hiab (`cargotec`) | `7f70507d-346a-46a0-9962-1013a81b5617` | plain, source `mfn` |
| `orion_plain_en.txt` | Orion (`orion`) | `73e4e9e6-5b7b-4d01-9ae3-53d4b486fd18` | plain, source `one` |
| `outotec_pipe_fi.txt` | Outotec (`metso-2`, earlier name) | `1676d42b-fc7b-47f5-823b-00e3fec556cd` | markdown-style pipe table, fi, date `2020-02-28+02:00` (NEX-207) |

## Layouts added for NEX-326 (2016-2021 releases)

`content.text` of real MFN releases, unedited; the file name says the layout.

| File | news_id | Layout |
|---|---|---|
| `konecranes_flat_fi.txt` | `8f0e613e-5a6e-41e4-9736-0f5c91a94304` | whole release on one line, `Yksikköhinta: 40.0548 Euro` |
| `konecranes_ascii_en.txt` / `_fi.txt` | `09cfd611-bfc2-45f2-9d1f-0363480f00d3` / `8ace1a45-8f74-4990-b675-0d3e315cd675` | `+---` table with `*Label:*` cells |
| `valmet_currency_only_fi.txt` | `7233f001-1c24-4cd7-ac67-28a3d215b5c8` | `Yksikköhinta: EUR` (no number) |
| `valmet_nan_price_fi.txt` | `1c8b4202-abd7-47f9-b6fc-615e3f142c30` | `Yksikköhinta: NaN EUR` |
| `valmet_empty_price_fi.txt` | `658be4ab-9a91-4587-8f6f-0b673a6db47c` | `Yksikköhinta:` empty |
| `nokian_wrapped_fi.txt` / `_en.txt` | `1f78c8da-0b90-491d-9311-56f4bebc4ce4` / `08cca435-1d72-4d94-ad79-692ef9429beb` | labels wrapped over lines, the date inside `Liiketoimen <date> päivämäärä:`, no `Notification type` label, `Volume 11,690` without colon |
| `nokian_person_block_fi.txt` | `8395ad9e-b288-4c9c-b1d4-c2a37f5e1bf9` | `Liikkeeseenlaskijassa johtotehtävissä toimiva henkilö` block |
| `metsa_associate_table_en.txt` / `metsa_manager_table_en.txt` | `29298feb-3dab-4ae4-b472-ca45917390c9` / `0608bfa7-bee9-43d7-ae5a-b55a102278ea` | `+---` tables with wrapped labels (`Manager within the issuer:`), no `Name` label |
| `metsa_comma_volumes_en.txt` | `c761fd91-6970-4bd7-b16b-4f2c2c063fa9` | English volumes `1,008` (read as 1.008 before NEX-326), 35 price lines, aggregates |
| `orion_zero_price_en.txt` | `692290b3-fa67-4bfa-8dc4-6049192b2aab` | `Unit price: 0.00000` without currency |
| `orion_pipe_person_fi.txt` | `d8fc44fd-c2bd-4c29-aa36-2dc851755c62` | pipe table, close associate, manager block heading |
| `qt_glued_label_en.txt` | `92f52485-40ee-4301-898b-943779c66ba8` | `4.84 EURAggregated transactions` |
| `qt_aggregate_mismatch_fi.txt` | `caa8f349-f5fc-40a6-b6d2-687a04d0d044` | pairs add up to 1950, stated aggregate 2000: refused |
| `metsa_unpriced_table_en.txt` | `824e6065-51db-4764-a734-0c124f96ebfd` | table rows `\| \|900 \|8,225 \|` with no currency anywhere: refused |

`tests/finnish_history_replay.rs` (ignored; `FIN_HISTORY_DIR` of feed dumps) replays whole histories and tallies the errors.

