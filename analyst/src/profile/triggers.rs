//! What queues a static profile run: a registration on `company.tickers`, the
//! backfill at startup, a released annual report, and a manual request.
//!
//! Each only queues; the [`ProfileScheduler`](super::scheduler::ProfileScheduler)
//! starts the Jobs, under its own concurrency limit. At most one static run per
//! company is queued or running, whoever asks.

use std::sync::Arc;
use std::time::Duration;

use chrono::Datelike;
use model::asset::mic;
use model::generated::TickerRegistration;
use prost::Message;
use rdkafka::consumer::{CommitMode, Consumer, StreamConsumer};
use rdkafka::{ClientConfig, Message as KafkaMessage};
use tokio::sync::Notify;
use tracing::{info, warn};

use super::queue::Enqueued;
use super::runs::{ProfileKind, Trigger};
use crate::clock::Clock;
use crate::release::ReleaseInput;
use crate::schedule::SignalSchedule;
use crate::store::Store;

/// The Kafka consumer group of the profile triggers.
pub const PROFILES_GROUP: &str = "analyst-profiles";

const RETRY_START: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(30);

/// What became of one registration event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistrationOutcome {
    /// A static run was queued.
    Queued(i64),
    /// The company's static profile is younger than `PROFILE_STATIC_MAX_AGE`.
    Fresh,
    /// A static run is already queued or running.
    AlreadyActive(i64),
    /// An unregistration: the queued runs were cancelled.
    Unregistered {
        /// How many queued runs it cancelled.
        cancelled: usize,
    },
    /// Outside `ANALYST_TICKERS`.
    NotAllowed,
    /// Not a usable registration; the reason says why.
    Invalid(String),
}

impl RegistrationOutcome {
    /// A label for logs.
    pub fn label(&self) -> &'static str {
        match self {
            RegistrationOutcome::Queued(_) => "queued",
            RegistrationOutcome::Fresh => "fresh",
            RegistrationOutcome::AlreadyActive(_) => "already_active",
            RegistrationOutcome::Unregistered { .. } => "unregistered",
            RegistrationOutcome::NotAllowed => "not_allowed",
            RegistrationOutcome::Invalid(_) => "invalid",
        }
    }
}

/// What the backfill did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct BackfillReport {
    /// Companies queued.
    pub queued: u32,
    /// Companies that already have a static profile.
    pub profiled: u32,
    /// Companies with a static run already queued or running.
    pub active: u32,
    /// Companies outside `ANALYST_TICKERS`.
    pub skipped: u32,
}

/// What a manual request did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManualOutcome {
    /// A run was queued.
    Queued(i64),
    /// A run is already queued or running.
    AlreadyActive(i64),
    /// The company is not registered.
    NotRegistered,
    /// Outside `ANALYST_TICKERS`.
    NotAllowed,
}

/// Queues static profile runs.
#[derive(Clone)]
pub struct ProfileTriggers {
    store: Store,
    signal: SignalSchedule,
    clock: Arc<dyn Clock>,
    wake: Arc<Notify>,
    static_max_age: Duration,
}

impl ProfileTriggers {
    /// Triggers queueing into `store`, reading companies from `signal`, waking
    /// the scheduler through `wake`. A static profile older than
    /// `static_max_age` is refreshed when its company is registered again.
    pub fn new(
        store: Store,
        signal: SignalSchedule,
        clock: Arc<dyn Clock>,
        wake: Arc<Notify>,
        static_max_age: Duration,
    ) -> ProfileTriggers {
        ProfileTriggers {
            store,
            signal,
            clock,
            wake,
            static_max_age,
        }
    }

    async fn queue(
        &self,
        ticker: &str,
        exchange_mic: &str,
        trigger: Trigger,
        key: Option<&str>,
    ) -> Result<Enqueued, sqlx::Error> {
        let queued = self
            .store
            .enqueue_profile_run(
                ticker,
                exchange_mic,
                &ProfileKind::Static,
                trigger,
                key,
                self.clock.now(),
            )
            .await?;
        if let Enqueued::Queued(id) = queued {
            info!(run_id = id, %ticker, %exchange_mic, trigger = trigger.as_str(), "static profile run queued");
            self.wake.notify_one();
        }
        Ok(queued)
    }

    /// Handles one `company.tickers` message. A registration of a company with
    /// no static profile, or one older than the maximum age, queues a run with
    /// trigger `registered`; an unregistration cancels the company's queued
    /// runs (a running Job finishes, and nothing more is scheduled: the
    /// scheduler cancels runs of companies signal no longer has). Only an
    /// unavailable database is an error.
    pub async fn on_registration(
        &self,
        payload: &[u8],
    ) -> Result<RegistrationOutcome, sqlx::Error> {
        let message = match TickerRegistration::decode(payload) {
            Ok(message) => message,
            Err(error) => {
                return Ok(RegistrationOutcome::Invalid(format!(
                    "undecodable: {error}"
                )))
            }
        };
        let ticker = message.ticker.trim().to_uppercase();
        if ticker.is_empty() {
            return Ok(RegistrationOutcome::Invalid("no ticker".to_owned()));
        }
        let exchange_mic = if message.exchange_mic.trim().is_empty() {
            mic::XNAS.to_owned()
        } else {
            message.exchange_mic.trim().to_owned()
        };
        if message.unregister {
            let cancelled = self
                .store
                .cancel_queued_profile_runs(
                    &ticker,
                    &exchange_mic,
                    "the company was unregistered",
                    self.clock.now(),
                )
                .await?;
            for run in &cancelled {
                crate::metrics::profile_run_ended(run, "cancelled", self.clock.now());
            }
            info!(%ticker, %exchange_mic, cancelled = cancelled.len(), "company unregistered: queued profile runs cancelled");
            return Ok(RegistrationOutcome::Unregistered {
                cancelled: cancelled.len(),
            });
        }
        if !self.signal.allows(&ticker, &exchange_mic) {
            return Ok(RegistrationOutcome::NotAllowed);
        }
        if let Some(finished) = self
            .store
            .last_static_success(&ticker, &exchange_mic)
            .await?
        {
            let age = (self.clock.now() - finished).to_std().unwrap_or_default();
            if age < self.static_max_age {
                return Ok(RegistrationOutcome::Fresh);
            }
        }
        Ok(
            match self
                .queue(&ticker, &exchange_mic, Trigger::Registered, None)
                .await?
            {
                Enqueued::Queued(id) => RegistrationOutcome::Queued(id),
                Enqueued::AlreadyActive(id) => RegistrationOutcome::AlreadyActive(id),
                Enqueued::AlreadyFired => RegistrationOutcome::Fresh,
            },
        )
    }

    /// Queues a run, trigger `backfill`, for every registered company that has
    /// no static profile, with the companies queued before it in the queue.
    pub async fn backfill(&self) -> Result<BackfillReport, sqlx::Error> {
        let mut report = BackfillReport::default();
        for company in self.signal.registered_companies().await? {
            if !self.signal.allows(&company.ticker, &company.exchange_mic) {
                report.skipped += 1;
                continue;
            }
            if self
                .store
                .last_static_success(&company.ticker, &company.exchange_mic)
                .await?
                .is_some()
            {
                report.profiled += 1;
                continue;
            }
            match self
                .queue(
                    &company.ticker,
                    &company.exchange_mic,
                    Trigger::Backfill,
                    None,
                )
                .await?
            {
                Enqueued::Queued(_) => report.queued += 1,
                Enqueued::AlreadyActive(_) | Enqueued::AlreadyFired => report.active += 1,
            }
        }
        info!(?report, "static profile backfill queued");
        Ok(report)
    }

    /// Queues a static refresh for a released annual report, once per fiscal
    /// year (the year of its fiscal period, else the year before its
    /// publication: an annual report comes out after the year it covers, so the
    /// language copies of one release agree whether or not each carries the
    /// period). The language copies of a release fire it once.
    pub async fn on_annual_report(
        &self,
        release: &ReleaseInput,
    ) -> Result<Option<Enqueued>, sqlx::Error> {
        if !self.signal.allows(&release.ticker, &release.exchange_mic)
            || !self
                .signal
                .is_registered(&release.ticker, &release.exchange_mic)
                .await?
        {
            return Ok(None);
        }
        let year = release
            .fiscal_period
            .as_deref()
            .and_then(|period| period.get(..4))
            .and_then(|year| year.parse::<i32>().ok())
            .unwrap_or_else(|| release.published_at.year() - 1);
        let key = year.to_string();
        Ok(Some(
            self.queue(
                &release.ticker,
                &release.exchange_mic,
                Trigger::AnnualReport,
                Some(&key),
            )
            .await?,
        ))
    }

    /// Queues a dynamic run on request.
    pub async fn request_dynamic(
        &self,
        ticker: &str,
        exchange_mic: &str,
    ) -> Result<ManualOutcome, sqlx::Error> {
        if !self.signal.allows(ticker, exchange_mic) {
            return Ok(ManualOutcome::NotAllowed);
        }
        if !self.signal.is_registered(ticker, exchange_mic).await? {
            return Ok(ManualOutcome::NotRegistered);
        }
        if let Some(id) = self
            .store
            .active_profile_run(ticker, exchange_mic, "dynamic")
            .await?
        {
            return Ok(ManualOutcome::AlreadyActive(id));
        }
        let queued = self
            .store
            .enqueue_profile_run(
                ticker,
                exchange_mic,
                &ProfileKind::Dynamic,
                Trigger::Manual,
                None,
                self.clock.now(),
            )
            .await?;
        Ok(match queued {
            Enqueued::Queued(id) => {
                info!(run_id = id, %ticker, %exchange_mic, "dynamic profile run queued");
                self.wake.notify_one();
                ManualOutcome::Queued(id)
            }
            Enqueued::AlreadyActive(id) => ManualOutcome::AlreadyActive(id),
            Enqueued::AlreadyFired => ManualOutcome::NotAllowed,
        })
    }

    /// Queues a static run on request, whatever the age of the profile.
    pub async fn request_static(
        &self,
        ticker: &str,
        exchange_mic: &str,
    ) -> Result<ManualOutcome, sqlx::Error> {
        if !self.signal.allows(ticker, exchange_mic) {
            return Ok(ManualOutcome::NotAllowed);
        }
        if !self.signal.is_registered(ticker, exchange_mic).await? {
            return Ok(ManualOutcome::NotRegistered);
        }
        Ok(
            match self
                .queue(ticker, exchange_mic, Trigger::Manual, None)
                .await?
            {
                Enqueued::Queued(id) => ManualOutcome::Queued(id),
                Enqueued::AlreadyActive(id) => ManualOutcome::AlreadyActive(id),
                Enqueued::AlreadyFired => ManualOutcome::NotAllowed,
            },
        )
    }
}

/// Consumes `topic` in the `analyst-profiles` group until `shutdown`
/// completes. A first start reads from the **latest** offset (the backfill
/// covers the companies registered before); an offset is committed only after
/// its message was handled, and an unavailable database is retried with a
/// growing pause, which holds the partition rather than lose a registration.
pub async fn run_registration_consumer(
    brokers: &str,
    topic: &str,
    triggers: &ProfileTriggers,
    shutdown: impl std::future::Future<Output = ()>,
) -> Result<(), rdkafka::error::KafkaError> {
    let consumer: StreamConsumer = ClientConfig::new()
        .set("bootstrap.servers", brokers)
        .set("group.id", PROFILES_GROUP)
        .set("auto.offset.reset", "latest")
        .set("enable.auto.commit", "false")
        .create()?;
    consumer.subscribe(&[topic])?;
    info!(%brokers, %topic, group = PROFILES_GROUP, "profile registration consumer started");
    let mut shutdown = std::pin::pin!(shutdown);
    loop {
        let message = tokio::select! {
            () = &mut shutdown => return Ok(()),
            received = consumer.recv() => received,
        };
        let message = match message {
            Ok(message) => message,
            Err(error) => {
                warn!(%error, "profile registration consumer error");
                tokio::time::sleep(RETRY_START).await;
                continue;
            }
        };
        let mut pause = RETRY_START;
        loop {
            let handled = match message.payload() {
                Some(payload) => triggers.on_registration(payload).await.map(Some),
                None => Ok(None),
            };
            match handled {
                Ok(outcome) => {
                    if let Some(RegistrationOutcome::Invalid(reason)) = outcome {
                        warn!(%reason, "registration ignored");
                    }
                    break;
                }
                Err(error) => {
                    warn!(%error, retry_in = ?pause, "registration not handled, will retry");
                    tokio::select! {
                        () = &mut shutdown => return Ok(()),
                        () = tokio::time::sleep(pause) => {}
                    }
                    pause = (pause * 2).min(RETRY_MAX);
                }
            }
        }
        if let Err(error) = consumer.commit_message(&message, CommitMode::Async) {
            warn!(%error, "could not commit the registration offset");
        }
    }
}
