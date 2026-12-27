#[test]
#[allow(deprecated)]
fn rustls_picks_exactly_one_crypto_provider_from_its_features() {
    let built = std::panic::catch_unwind(rustls::ClientConfig::builder);
    assert!(
        built.is_ok(),
        "rustls cannot choose a default crypto provider: a dependency enabled a second one \
         (aws-lc-rs next to ring). Every TLS client that relies on the default (sqlx, Slack) \
         would panic at runtime. Keep the dependency on a version that uses ring."
    );
}
