//! Entry point of the webhook relay: Hookdeck's listeners post webhooks to it
//! on localhost and it writes them to Kafka. See [`conductor::relay`].

use std::sync::Arc;

use clap::Parser;
use conductor::{
    relay::{self, Relay},
    wait_for_termination,
};

#[derive(Parser)]
#[command(
    name = "conductor-relay",
    about = "Writes Linear and GitHub webhooks to Kafka",
    version
)]
struct Cli {
    /// Address to receive webhooks on.
    #[arg(long, env = "CONDUCTOR_RELAY_BIND", default_value = relay::DEFAULT_BIND)]
    bind: String,

    /// Port of the metrics endpoint.
    #[arg(long, env = "CONDUCTOR_RELAY_METRICS_PORT", default_value_t = 9464)]
    metrics_port: u16,

    /// Kafka bootstrap servers.
    #[arg(long, env = "KAFKA_BROKERS")]
    brokers: String,

    /// Topic the webhooks are written to.
    #[arg(long, env = "CONDUCTOR_WEBHOOK_TOPIC", default_value = relay::DEFAULT_TOPIC)]
    topic: String,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let _tracing = telemetry::trace::init("conductor-relay")?;
    let listener = tokio::net::TcpListener::bind(&cli.bind).await?;
    telemetry::serve("conductor-relay", cli.metrics_port).await?;
    let relay = Arc::new(Relay::new(
        &cli.brokers,
        cli.topic.as_str(),
        relay::PRODUCE_TIMEOUT,
    )?);
    tracing::info!(bind = %cli.bind, brokers = %cli.brokers, topic = %cli.topic, "webhook relay listening");
    relay::serve(listener, relay, wait_for_termination()).await?;
    tracing::info!("webhook relay stopped");
    Ok(())
}
