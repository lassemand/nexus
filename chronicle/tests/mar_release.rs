//! Fixture tests for the Finnish MAR release parser (NEX-206). Fixtures are
//! real releases fetched from MFN; see `fixtures/mfn/finnish/mar/README.md`.
use chronicle_lib::nordic::mar_release::{parse, MarParseError};
use model::generated::UnifiedTransactionType as T;

fn fixture(name: &str) -> String {
    let path = format!(
        "{}/tests/fixtures/mfn/finnish/mar/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

#[test]
fn metso_ceo_box_layout_english() {
    let tx = parse(&fixture("metso_ceo_en.txt"), "en").unwrap();
    assert_eq!(tx.len(), 1);
    let t = &tx[0];
    assert_eq!(t.person_name, "Sami Takaluoma");
    assert_eq!(t.person_role, "Chief Executive Officer");
    assert!(!t.is_close_associate && !t.is_amendment);
    assert_eq!(
        t.reference_number,
        "549300R0VN9C371W0E07_20260320093338_264"
    );
    assert_eq!(t.id(), "FIN_MAR:549300R0VN9C371W0E07_20260320093338_264:0");
    assert_eq!(t.issuer_name, "Metso Corporation");
    assert_eq!(t.lei, "549300R0VN9C371W0E07");
    assert_eq!(t.transaction_date.to_string(), "2026-03-19");
    assert_eq!(t.venue.as_deref(), Some("NASDAQ HELSINKI"));
    assert_eq!(t.instrument_type, "Share");
    assert_eq!(t.nature, "Receipt of a Share-Based Incentive");
    assert_eq!(t.transaction_type, T::Grant);
    assert_eq!(t.volume.to_string(), "23201");
    assert!(t.unit_price.unwrap().is_zero());
    assert_eq!(t.currency, "EUR");
}

#[test]
fn metso_ceo_box_layout_finnish() {
    let tx = parse(&fixture("metso_ceo_fi.txt"), "fi").unwrap();
    assert_eq!(tx.len(), 1);
    let t = &tx[0];
    assert_eq!(t.person_name, "Sami Takaluoma");
    assert_eq!(t.person_role, "Toimitusjohtaja");
    assert_eq!(t.issuer_name, "Metso Oyj");
    assert_eq!(t.nature, "Osakepalkkion vastaanottaminen");
    assert_eq!(t.transaction_type, T::Grant);
    assert_eq!(t.instrument_type, "Osake");
    assert_eq!(t.volume.to_string(), "23201");
    assert!(t.unit_price.unwrap().is_zero());
    assert_eq!(t.currency, "EUR");
    assert_eq!(t.lang, "fi");
}

#[test]
fn metso_correction_finnish_close_associate_and_thousands_separator() {
    let tx = parse(&fixture("metso_korjaus_fi.txt"), "fi").unwrap();
    assert_eq!(tx.len(), 1);
    let t = &tx[0];
    // The trade was made by a foundation; it is attributed to the board member.
    assert_eq!(t.person_name, "Klaus Cawén");
    assert_eq!(t.person_role, "Hallituksen jäsen/varajäsen");
    assert!(t.is_close_associate);
    assert_eq!(t.transaction_type, T::Sell);
    assert_eq!(t.volume.to_string(), "13000");
    assert_eq!(t.unit_price.unwrap().to_string(), "10.11110");
    assert_eq!(t.currency, "EUR");
}

#[test]
fn close_associate_plain_english_with_two_blocks() {
    let tx = parse(&fixture("wartsila_close_associate_en.txt"), "en").unwrap();
    assert_eq!(tx.len(), 2);
    for (i, t) in tx.iter().enumerate() {
        assert_eq!(t.index, i);
        assert_eq!(t.person_name, "Anu Sirkiä");
        assert_eq!(t.person_role, "Other senior manager");
        assert!(t.is_close_associate);
        assert_eq!(t.transaction_type, T::Buy);
        assert_eq!(t.reference_number, "167108/9/12");
    }
    assert_eq!(tx[0].venue.as_deref(), Some("HREU"));
    assert_eq!(tx[1].venue.as_deref(), Some("CEUX"));
    assert_eq!(tx[0].unit_price.unwrap().to_string(), "30.44");
    assert_eq!(tx[1].id(), "FIN_MAR:167108/9/12:1");
}

#[test]
fn close_associate_finnish() {
    let tx = parse(&fixture("wartsila_close_associate_fi.txt"), "fi").unwrap();
    assert_eq!(tx.len(), 2);
    assert_eq!(tx[0].person_name, "Anu Sirkiä");
    assert_eq!(tx[0].person_role, "Muu ylin johto");
    assert!(tx[0].is_close_associate);
    assert_eq!(tx[0].transaction_type, T::Buy);
}

#[test]
fn multi_block_finnish_option_exercise_then_sale() {
    let tx = parse(&fixture("wartsila_multi_fi.txt"), "fi").unwrap();
    assert!(tx.len() >= 2, "{} transactions", tx.len());
    let types: Vec<_> = tx.iter().map(|t| t.transaction_type).collect();
    assert!(types.contains(&T::Sell) || types.contains(&T::Buy));
    let ids: std::collections::HashSet<_> = tx.iter().map(|t| t.id()).collect();
    assert_eq!(ids.len(), tx.len(), "ids must be unique within a release");
    assert!(tx.iter().all(|t| !t.volume.is_zero()));
}

#[test]
fn amendment_with_many_price_lines_and_no_original_reference() {
    let tx = parse(&fixture("kesko_amendment_en.txt"), "en").unwrap();
    // 8 blocks, 21 price lines; the 8 aggregate summaries add none.
    assert_eq!(tx.len(), 21);
    let t = &tx[0];
    assert!(t.is_amendment);
    assert!(t.is_close_associate);
    assert_eq!(t.person_name, "Esa Kiiskinen");
    assert_eq!(t.person_role, "Member of the Board");
    assert!(t
        .amendment_reason
        .starts_with("This is to amend the Managers' Transactions"));
    assert!(t.amendment_reason.contains("jointly controlled"));
    // The text names a date, not a reference number: the amended id stays empty.
    assert_eq!(t.original_reference_number, None);
    assert_eq!(t.amended_transaction_id(), "");
    assert_eq!(tx[0].volume.to_string(), "2");
    assert_eq!(tx[4].unit_price.unwrap().to_string(), "15.52");
    assert_eq!(tx[5].venue.as_deref(), Some("BEUP"));
    assert_eq!(tx[20].volume.to_string(), "68");
    assert_eq!(tx[20].unit_price.unwrap().to_string(), "15.1");
    assert_eq!(tx[20].id(), "FIN_MAR:41890/11/16:20");
}

#[test]
fn plain_layout_hiab() {
    let tx = parse(&fixture("hiab_plain_en.txt"), "en").unwrap();
    assert_eq!(tx.len(), 1);
    let t = &tx[0];
    assert_eq!(t.person_name, "Raija-Leena Hankonen-Nybom");
    assert_eq!(t.person_role, "Member of the Board/Deputy member");
    assert_eq!(t.venue.as_deref(), Some("XHEL"));
    assert_eq!(t.isin, "FI4000571013");
    assert_eq!(t.transaction_type, T::Grant);
    assert_eq!(t.volume.to_string(), "810");
    assert!(t.unit_price.unwrap().is_zero());
}

#[test]
fn plain_layout_orion_with_signature_box_in_footer() {
    let tx = parse(&fixture("orion_plain_en.txt"), "en").unwrap();
    assert_eq!(tx.len(), 1);
    assert_eq!(tx[0].person_name, "Sophie Papa");
    assert_eq!(tx[0].volume.to_string(), "358");
    assert_eq!(
        tx[0].venue.as_deref(),
        Some("OFF-EXCHANGE LIIKETOIMET (XOFF)")
    );
    assert_eq!(tx[0].currency, "EUR");
}

#[test]
fn garbage_is_an_error_not_a_partial_transaction() {
    assert_eq!(
        parse("Q3 interim report", "en").unwrap_err(),
        MarParseError::MissingName
    );
    let truncated: String = fixture("metso_ceo_en.txt")
        .lines()
        .take(12)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(parse(&truncated, "en").is_err());
}

#[test]
fn pipe_table_layout_of_older_cision_releases() {
    // Outotec, 2020-03-03: `| Nimi: | Härkki, Kalle |`, a date with a zone offset
    // (`2020-02-28+02:00`) and `Euro`.
    let tx = parse(&fixture("outotec_pipe_fi.txt"), "fi").unwrap();
    assert_eq!(tx.len(), 1);
    let t = &tx[0];
    assert_eq!(t.person_name, "Kalle Härkki");
    assert_eq!(t.person_role, "Muu ylin johto");
    assert_eq!(
        t.reference_number,
        "549300R0VN9C371W0E07_20200302162714_172"
    );
    assert_eq!(t.transaction_date.to_string(), "2020-02-28");
    assert_eq!(t.isin, "FI0009014575");
    assert_eq!(t.transaction_type, T::Grant);
    assert_eq!(t.volume.to_string(), "2332");
    assert!(t.unit_price.unwrap().is_zero());
    assert_eq!(t.currency, "EUR");
}

fn trades(name: &str, lang: &str) -> Vec<(String, String, T, String, Option<String>, String)> {
    parse(&fixture(name), lang)
        .unwrap_or_else(|e| panic!("{name}: {e}"))
        .into_iter()
        .map(|t| {
            (
                t.person_name,
                t.transaction_date.to_string(),
                t.transaction_type,
                t.volume.to_string(),
                t.unit_price.map(|p| p.to_string()),
                t.currency,
            )
        })
        .collect()
}

fn row(
    name: &str,
    date: &str,
    kind: T,
    volume: &str,
    price: Option<&str>,
    currency: &str,
) -> (String, String, T, String, Option<String>, String) {
    (
        name.to_string(),
        date.to_string(),
        kind,
        volume.to_string(),
        price.map(str::to_string),
        currency.to_string(),
    )
}

#[test]
fn release_flattened_onto_one_line() {
    assert_eq!(
        trades("konecranes_flat_fi.txt", "fi"),
        [row(
            "Mikko Uhari",
            "2017-11-08",
            T::Buy,
            "30",
            Some("40.0548"),
            "EUR"
        )]
    );
}

#[test]
fn ascii_tables_with_starred_labels() {
    let want = [row(
        "Per Vegard Nerseth",
        "2018-05-03",
        T::Grant,
        "258",
        Some("0.00"),
        "EUR",
    )];
    assert_eq!(trades("konecranes_ascii_en.txt", "en"), want);
    let fi = trades("konecranes_ascii_fi.txt", "fi");
    assert_eq!(
        fi,
        [row(
            "Anders Nielsen",
            "2018-05-03",
            T::Grant,
            "258",
            Some("0.00"),
            "EUR"
        )]
    );
}

#[test]
fn a_price_that_is_not_stated_is_none_and_never_a_buy() {
    for (name, volume, currency) in [
        ("valmet_currency_only_fi.txt", "1348", "EUR"),
        ("valmet_nan_price_fi.txt", "1058", "EUR"),
        ("valmet_empty_price_fi.txt", "2246", ""),
    ] {
        let tx = parse(&fixture(name), "fi").unwrap();
        assert_eq!(tx.len(), 1, "{name}");
        assert_eq!(tx[0].transaction_type, T::Grant);
        assert_eq!(tx[0].volume.to_string(), volume, "{name}");
        assert_eq!(tx[0].unit_price, None, "{name}");
        assert_eq!(tx[0].currency, currency, "{name}");
    }
}

#[test]
fn zero_price_without_a_currency_is_accepted_for_a_grant() {
    let tx = parse(&fixture("orion_zero_price_en.txt"), "en").unwrap();
    assert_eq!(tx.len(), 1);
    assert_eq!(tx[0].volume.to_string(), "697");
    assert!(tx[0].unit_price.unwrap().is_zero());
    assert_eq!(tx[0].currency, "");
}

#[test]
fn nokian_wrapped_labels_and_the_date_inside_the_label() {
    assert_eq!(
        trades("nokian_wrapped_fi.txt", "fi"),
        [
            row(
                "Pontus Stenberg",
                "2016-11-21",
                T::Sell,
                "876",
                Some("6.50000"),
                "EUR"
            ),
            row(
                "Pontus Stenberg",
                "2016-11-22",
                T::Sell,
                "1624",
                Some("6.50000"),
                "EUR"
            ),
            row(
                "Pontus Stenberg",
                "2016-11-22",
                T::Sell,
                "2334",
                Some("6.50000"),
                "EUR"
            ),
            row(
                "Pontus Stenberg",
                "2016-11-22",
                T::Sell,
                "166",
                Some("6.55000"),
                "EUR"
            ),
        ]
    );
    let en = trades("nokian_wrapped_en.txt", "en");
    assert_eq!(en.len(), 3);
    assert_eq!(
        en[0],
        row(
            "Esa Eronen",
            "2016-11-09",
            T::Sell,
            "5000",
            Some("5.40000"),
            "EUR"
        )
    );
    let refs = parse(&fixture("nokian_wrapped_en.txt"), "en").unwrap();
    assert_eq!(
        refs[0].reference_number,
        "743700YQIO8Y4L4WKR40_20161111091119_2"
    );
}

#[test]
fn alternative_person_block_headings() {
    let tx = parse(&fixture("nokian_person_block_fi.txt"), "fi").unwrap();
    assert_eq!(tx.len(), 1);
    assert_eq!(tx[0].person_name, "Tommi Heinonen");
    assert!(tx[0].is_close_associate);
    assert_eq!(tx[0].volume.to_string(), "40");
    assert_eq!(tx[0].unit_price.unwrap().to_string(), "11.40000");
    let orion = parse(&fixture("orion_pipe_person_fi.txt"), "fi").unwrap();
    assert_eq!(orion.len(), 1);
    assert!(orion[0].is_close_associate);
    assert_eq!(orion[0].volume.to_string(), "568");
    assert_eq!(orion[0].transaction_type, T::Buy);
}

#[test]
fn metsa_tables_with_wrapped_labels() {
    let assoc = parse(&fixture("metsa_associate_table_en.txt"), "en").unwrap();
    assert_eq!(assoc.len(), 1);
    assert_eq!(assoc[0].person_name, "Kari Jordan");
    assert_eq!(assoc[0].person_role, "Chairman of the Board");
    assert!(assoc[0].is_close_associate);
    assert_eq!(assoc[0].volume.to_string(), "8989");
    assert_eq!(assoc[0].transaction_type, T::Other);
    assert_eq!(assoc[0].isin, "FI0009000665");
    let manager = parse(&fixture("metsa_manager_table_en.txt"), "en").unwrap();
    assert_eq!(manager.len(), 1);
    assert_eq!(manager[0].person_name, "Juha Niemelä");
    assert!(!manager[0].is_close_associate);
    assert_eq!(manager[0].nature, "RECEIPT OF A SHARE-BASED INCENTIVE");
    assert_eq!(manager[0].volume.to_string(), "3737");
    assert_eq!(manager[0].unit_price.unwrap().to_string(), "0.00");
}

#[test]
fn a_label_glued_to_the_value_is_split() {
    let tx = parse(&fixture("qt_glued_label_en.txt"), "en").unwrap();
    assert_eq!(tx.len(), 1);
    assert_eq!(tx[0].volume.to_string(), "4000");
    assert_eq!(tx[0].unit_price.unwrap().to_string(), "4.84");
    assert_eq!(tx[0].currency, "EUR");
}

#[test]
fn comma_thousands_in_english_volumes_are_not_decimals() {
    let tx = parse(&fixture("metsa_comma_volumes_en.txt"), "en").unwrap();
    assert_eq!(tx.len(), 35);
    assert!(
        tx.iter().all(|t| t.volume == t.volume.trunc()),
        "no fractional volume"
    );
    let volumes: Vec<String> = tx.iter().map(|t| t.volume.to_string()).collect();
    for want in ["1008", "1013", "3843", "10000", "236"] {
        assert!(volumes.iter().any(|v| v == want), "{want} in {volumes:?}");
    }
}

#[test]
fn pairs_that_miss_the_stated_aggregate_are_refused() {
    let err = parse(&fixture("qt_aggregate_mismatch_fi.txt"), "fi").unwrap_err();
    assert!(
        matches!(err, MarParseError::AggregateMismatch { .. }),
        "{err:?}"
    );
}

#[test]
fn prices_without_a_stated_currency_column_are_refused() {
    let err = parse(&fixture("metsa_unpriced_table_en.txt"), "en").unwrap_err();
    assert!(
        matches!(err, MarParseError::InvalidNumber { .. }),
        "{err:?}"
    );
}
