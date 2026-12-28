//! OKX spot orders as a [`Provider`]: demo trading or production.
//!
//! The feed is the paper run's (closed candles over the business
//! WebSocket, REST warm-up and gap backfill, pair state followed), on the
//! environment the orders go to: a demo run reads demo trading's candles
//! and filters (`x-simulated-trading`, [`super::DEMO_WS_URL`]), since
//! demo's book trades apart from production's and its fills are what the
//! strategy must see. The broker is an [`OkxBroker`] after a startup
//! [`reconcile`]; [`OkxProvider::close_out`] reconciles at exit.
//!
//! Whether this may reach production is decided before it is built (the
//! CLI's live gate, invariant 7).

use super::broker::{ACCOUNT_CHECK_EVERY, OkxBroker, OkxCountdown};
use super::reconcile::reconcile;
use super::signed::{Env, OkxCredentials, OkxSignedClient, ReqwestOkx, private_limits};
use super::status::{OkxStatus, STATUS_POLL};
use super::ws::{OkxRestKlines, OkxWsConnector};
use super::{OkxPublicClient, default_limits};
use crate::binance::feed::ReconnectingFeed;
use crate::binance::reconcile::{Orphans, Phase, Reconciled};
use crate::binance::signed::{Clock, SystemClock};
use crate::binance::status::StatusWatch;
use crate::rate_limit::RateLimiter;
use crate::{Books, Broker, ExchangeError, InstrumentQuery, MarketData, Provider};
use async_trait::async_trait;
use bot_core::{AssetClass, Instrument, InstrumentId, Interval};
use std::sync::Arc;
use std::time::Duration;

/// How an OKX order run connects.
#[derive(Clone, Debug)]
pub struct OkxConfig {
    /// Demo trading or production.
    pub env: Env,
    /// Candle interval the feed subscribes to.
    pub interval: Interval,
    /// Closed bars per coin fetched on start (the engine's `history_len`).
    pub warmup: usize,
    /// How long the feed keeps reconnecting before the run stops.
    pub max_outage: Duration,
    /// Longest one REST request may take.
    pub http_timeout: Duration,
    /// The venue's dead-man's switch ([`super::broker::OkxCountdown`]):
    /// `Some(timeout)` tags this run's regular orders, arms a tag-level
    /// timer at start and renews it while the engine runs. Stops are
    /// never covered.
    pub cancel_after: Option<Duration>,
    /// `[limits] account_max` ([`crate::account_cap`]); `None`: unchecked.
    pub account_max: Option<crate::account_cap::AccountMax>,
}

/// See the module docs.
pub struct OkxProvider {
    config: OkxConfig,
    creds: OkxCredentials,
    universe: Vec<InstrumentId>,
    books: Arc<dyn Books>,
    /// Keyless reads (per IP): feed, backfill, filters, pair state.
    public: Arc<OkxPublicClient>,
    /// Signed reads and orders (per user ID): broker, reconcile, close-out.
    private: Arc<RateLimiter>,
    run_tag: String,
    orphans: Orphans,
}

impl OkxProvider {
    /// `universe` is the whitelist (all `okx:` ids); `books` this
    /// environment's own (`SqlStore::bind_network`).
    pub fn new(
        config: OkxConfig,
        creds: OkxCredentials,
        universe: Vec<InstrumentId>,
        books: Arc<dyn Books>,
    ) -> Self {
        let public = OkxPublicClient::with_timeout(super::REST_URL, config.http_timeout)
            .with_limiter(Arc::new(RateLimiter::new(default_limits())));
        let public = match config.env {
            Env::Demo => public.demo(),
            Env::Live => public,
        };
        Self {
            config,
            creds,
            universe,
            books,
            public: Arc::new(public),
            private: Arc::new(RateLimiter::new(private_limits())),
            run_tag: crate::binance::run_tag(SystemClock.now_millis()),
            orphans: Orphans::Refuse,
        }
    }

    /// What startup does with orphans; refusing them is the default.
    pub fn with_orphans(mut self, orphans: Orphans) -> Self {
        self.orphans = orphans;
        self
    }

    /// This run's client order id prefix.
    pub fn run_tag(&self) -> &str {
        &self.run_tag
    }

    /// Demo trading or production.
    pub fn env(&self) -> Env {
        self.config.env
    }

    /// Cancels every order the books still have open on OKX and records
    /// their last fills ([`Phase::Exit`]). Call it however a run ends.
    /// With the cancel-after switch on, its timer is then turned off
    /// (frees one of OKX's 20 tag timers; failure = warning: it runs out
    /// on nothing). If close-out fails it is left running: OKX then
    /// cancels what close-out couldn't.
    pub async fn close_out(&self) -> Result<Reconciled, ExchangeError> {
        let client = self.client().await?;
        let instruments = self.books_instruments().await?;
        let r = reconcile(&client, &instruments, &*self.books, Phase::Exit).await?;
        if self.config.cancel_after.is_some() {
            let countdown = OkxCountdown::new(client, self.run_tag.clone());
            if let Err(e) = crate::cancel_after::Countdown::disarm(&countdown).await {
                tracing::warn!(error = %e, "could not turn off OKX cancel-all-after; it runs out by itself");
            }
        }
        Ok(r)
    }

    async fn client(&self) -> Result<OkxSignedClient, ExchangeError> {
        let mut c = OkxSignedClient::new(
            super::REST_URL,
            Box::new(ReqwestOkx::new(self.config.http_timeout)?),
            self.creds.clone(),
            Box::new(SystemClock),
            self.config.env,
        )
        .with_limiter(self.private.clone());
        c.sync_time().await?;
        Ok(c)
    }

    /// The whitelist plus any instrument an unfinished journal order is on,
    /// whatever its state now (a suspended pair's order is still ours).
    async fn books_instruments(&self) -> Result<Vec<Instrument>, ExchangeError> {
        let mut ids = self.universe.clone();
        for o in self.books.unfinished_orders().await? {
            if !ids.contains(&o.instrument) {
                ids.push(o.instrument);
            }
        }
        let mut out = Vec::with_capacity(ids.len());
        for id in &ids {
            out.push(self.market(id).await?.instrument.clone());
        }
        Ok(out)
    }

    async fn market(&self, id: &InstrumentId) -> Result<&super::public::OkxMarket, ExchangeError> {
        if id.venue().as_str() != super::VENUE {
            return Err(ExchangeError::UnknownInstrument(id.clone()));
        }
        self.public.market(id.symbol()).await
    }
}

#[async_trait]
impl Provider for OkxProvider {
    fn id(&self) -> &str {
        match self.config.env {
            Env::Demo => "okx-demo",
            Env::Live => "okx",
        }
    }

    fn asset_classes(&self) -> &[AssetClass] {
        &[AssetClass::Spot]
    }

    async fn market_data(&self) -> Result<Box<dyn MarketData>, ExchangeError> {
        let url = match self.config.env {
            Env::Demo => super::DEMO_WS_URL,
            Env::Live => super::WS_URL,
        };
        let feed = Box::new(ReconnectingFeed::new(
            Box::new(OkxWsConnector {
                url: url.to_owned(),
                ids: self.universe.clone(),
                interval: self.config.interval,
                client: self.public.clone(),
            }),
            Box::new(OkxRestKlines {
                client: self.public.clone(),
                interval: self.config.interval,
            }),
            self.universe.clone(),
            self.config.warmup,
            self.config.max_outage,
        ));
        Ok(Box::new(StatusWatch::new(
            feed,
            Box::new(OkxStatus(self.public.clone())),
            self.universe.clone(),
            STATUS_POLL,
        )))
    }

    /// Checks the key (and that it belongs to this environment), then
    /// reconciles the books with OKX before the broker starts from them.
    async fn broker(&self) -> Result<Box<dyn Broker>, ExchangeError> {
        let client = self.client().await?;
        client.check_credentials().await?;
        let books_instruments = self.books_instruments().await?;
        let r = reconcile(
            &client,
            &books_instruments,
            &*self.books,
            Phase::Startup(self.orphans),
        )
        .await?;
        tracing::info!(
            orders_closed = r.orders_closed,
            fills_recovered = r.fills_recovered,
            "reconciled with OKX"
        );
        let instruments: Vec<Instrument> = books_instruments
            .into_iter()
            .filter(|i| self.universe.contains(&i.id))
            .collect();
        let cap = self
            .config
            .account_max
            .as_ref()
            .map(|cfg| crate::account_cap::AccountCap::configured(cfg, &instruments))
            .transpose()?;
        let mut broker = OkxBroker::open(
            client,
            instruments,
            self.run_tag.clone(),
            self.books.clone(),
        )
        .await?
        .with_recovered(r.fills)
        .with_account_check(ACCOUNT_CHECK_EVERY);
        if let Some(cap) = cap {
            broker = broker.with_account_cap(cap);
        }
        if let Some(timeout) = self.config.cancel_after {
            let countdown = OkxCountdown::new(self.client().await?, self.run_tag.clone());
            let switch = crate::cancel_after::Switch::for_feed(
                timeout,
                self.config.interval,
                self.config.max_outage,
            );
            broker = broker.with_heartbeat(
                crate::cancel_after::Heartbeat::start(Arc::new(countdown), switch).await?,
            );
            tracing::info!(
                timeout_secs = timeout.as_secs(),
                tag = %self.run_tag,
                "OKX cancel-all-after on: this run's orders (not its stops) are cancelled \
                 if the bot stops renewing it"
            );
        }
        Ok(Box::new(broker))
    }

    /// Each id's OKX filters (demo's on a demo run). Another venue's id or
    /// a pair OKX doesn't list is [`ExchangeError::UnknownInstrument`]; a
    /// pair not `live` is refused at start, as the paper run refuses it.
    async fn resolve(&self, query: &InstrumentQuery) -> Result<Vec<Instrument>, ExchangeError> {
        let InstrumentQuery::Ids(ids) = query;
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            let m = self.market(id).await?;
            if !super::status::is_trading(&m.state) {
                return Err(ExchangeError::Decode(format!(
                    "{id}: OKX pair {} is {}, not live",
                    m.inst_id, m.state
                )));
            }
            out.push(m.instrument.clone());
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(env: Env) -> OkxConfig {
        OkxConfig {
            env,
            interval: Interval::M1,
            warmup: 5,
            max_outage: Duration::from_secs(60),
            http_timeout: Duration::from_secs(10),
            cancel_after: None,
            account_max: None,
        }
    }

    /// Ids by environment; the run tag carries the bot's prefix; another
    /// venue's id is refused before any request.
    #[tokio::test]
    async fn reports_env_and_refuses_other_venues() {
        let db = crate::test_db::TempDb::new().await;
        let p = OkxProvider::new(
            cfg(Env::Demo),
            OkxCredentials::new("k", "s", "p"),
            vec![],
            db.store.clone(),
        );
        assert_eq!((p.id(), p.env()), ("okx-demo", Env::Demo));
        assert!(p.run_tag().starts_with(crate::binance::CLIENT_ID_PREFIX));
        assert_eq!(p.asset_classes(), &[AssetClass::Spot]);
        let r = p
            .resolve(&InstrumentQuery::Ids(vec![
                "binance:BTCUSDT".parse().unwrap(),
            ]))
            .await;
        assert!(matches!(r, Err(ExchangeError::UnknownInstrument(_))));
        let live = OkxProvider::new(
            cfg(Env::Live),
            OkxCredentials::new("k", "s", "p"),
            vec![],
            db.store.clone(),
        );
        assert_eq!(live.id(), "okx");
    }
}
