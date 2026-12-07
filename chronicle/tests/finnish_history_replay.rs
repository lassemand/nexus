//! Replays recorded MFN feed histories through the Finnish MAR parser and
//! tallies the outcome by error kind (NEX-326). Ignored by default: it needs
//! `FIN_HISTORY_DIR`, a directory of `*.json` feed dumps (`{"items": [...]}`).
//!
//! ```text
//! FIN_HISTORY_DIR=/path cargo test -p chronicle --test finnish_history_replay -- --ignored --nocapture
//! ```
use chronicle_lib::nordic::feed::parse_document;
use chronicle_lib::nordic::insiders::{is_managers_transaction, mar_start};
use chronicle_lib::nordic::mar_release::parse;
use std::collections::BTreeMap;

#[test]
#[ignore]
fn replay_history() {
    let dir = std::env::var("FIN_HISTORY_DIR").expect("FIN_HISTORY_DIR");
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .collect();
    files.sort();
    let mut total = (0usize, 0usize);
    let mut kinds: BTreeMap<String, usize> = BTreeMap::new();
    let mut fractional = 0usize;
    let dump = std::env::var("FIN_DUMP_ERRORS").ok();
    for f in files {
        let body = std::fs::read_to_string(&f).unwrap();
        let doc = parse_document(&body).unwrap();
        let (mut ok, mut bad) = (0usize, 0usize);
        for item in &doc.items {
            if !is_managers_transaction(item) || item.published_at.date_naive() < mar_start() {
                continue;
            }
            let Some(lang @ ("en" | "fi")) = item.lang.as_deref() else {
                continue;
            };
            let Some(text) = item.text.as_deref() else {
                continue;
            };
            match parse(text, lang) {
                Ok(tx) => {
                    ok += 1;
                    for t in tx.iter().filter(|t| t.volume != t.volume.trunc()) {
                        fractional += 1;
                        println!(
                            "fractional {} {} {} {:?}",
                            item.url.as_deref().unwrap_or(""),
                            t.transaction_date,
                            t.volume,
                            t.unit_price
                        );
                    }
                }
                Err(e) => {
                    bad += 1;
                    let kind = e.to_string().split(':').next().unwrap_or("").to_string();
                    let kind = if e.to_string().starts_with("missing label") {
                        e.to_string()
                    } else {
                        kind
                    };
                    *kinds.entry(kind.clone()).or_default() += 1;
                    if let Some(d) = &dump {
                        let _ = std::fs::create_dir_all(d);
                        let name = item.url.clone().unwrap_or_default().replace('/', "_");
                        let _ = std::fs::write(
                            format!("{d}/{name}.{lang}.txt"),
                            format!("ERROR: {e}\n{text}"),
                        );
                    }
                }
            }
        }
        println!("{}: parsed {ok}, failed {bad}", f.display());
        total.0 += ok;
        total.1 += bad;
    }
    println!("fractional volumes: {fractional}");
    println!("TOTAL parsed {} failed {}", total.0, total.1);
    for (k, n) in kinds {
        println!("{n:5} {k}");
    }
}
