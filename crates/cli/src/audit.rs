//! `trade-bot audit`: checks a config's books, read-only.
//!
//! Opens the run's database read-only (never migrated, never stamped),
//! replays every stored trade and funding payment and compares the result
//! with the stored holdings (`exchange::audit::check_books`), then, unless
//! `--books-only`, reads the account with the config's keys and compares
//! (`exchange::binance::audit`, `exchange::etoro::audit`). Nothing is sent
//! but GETs; safe while the bot runs (orders in flight then show as notes
//! or as differences that the next audit no longer finds).
//!
//! Instruments are fetched from the venue (asset-class math lives in
//! `Instrument`), so even `--books-only` needs the network; eToro also
//! needs its keys for that.

use crate::config::{self, Config};
use crate::preflight::{self, Route};
use anyhow::Context;
use bot_core::{Instrument, InstrumentId};
use clap::Args;
use exchange::ExchangeError;
use exchange::audit::{Finding, Level, check_books, instruments_in};
use exchange::binance::{
    Credentials, DEMO_REST_URL, LIVE_REST_URL, Network, PublicClient, ReqwestTransport,
    SignedClient, SystemClock, TESTNET_REST_URL, usdm,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;
use storage::{AuditLog, HoldingRepository, SqlStore};

#[derive(Args)]
pub struct AuditArgs {
    /// Config file (default `BOT_CONFIG`, else config/config.toml): its
    /// venue, network, `name` and `db.url` pick the books.
    #[arg(long)]
    config: Option<PathBuf>,
    /// Audit this database instead of the config's (`sqlite://data/x.db`).
    #[arg(long)]
    db: Option<String>,
    /// Only replay the books; don't read the account.
    #[arg(long)]
    books_only: bool,
    /// Apply the database's pending migrations first (schema only, as
    /// `run` would at its next start). Without it an old database is
    /// refused: the audit itself never writes.
    #[arg(long)]
    migrate: bool,
    /// Read the keys from this file (`KEY=value` lines, chmod 600; the one
    /// `service install --env-file` gets) instead of the shell's
    /// environment.
    #[arg(long)]
    env_file: Option<PathBuf>,
}

/// Where keys come from: the shell's environment, or an env file's
/// variables (never put into the process environment).
struct Keys(Option<HashMap<String, String>>);

impl Keys {
    fn load(env_file: Option<&std::path::Path>) -> anyhow::Result<Self> {
        let Some(path) = env_file else {
            return Ok(Self(None));
        };
        crate::service::check_env_file(path)?;
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let vars = crate::configure::read_env_file(&text)
            .with_context(|| format!("env file {}", path.display()))?;
        Ok(Self(Some(vars)))
    }

    /// `name`'s value; missing or blank is an error naming it (never a value).
    fn need(&self, name: &str) -> anyhow::Result<String> {
        let v = match &self.0 {
            Some(vars) => vars.get(name).cloned(),
            None => std::env::var(name).ok(),
        };
        v.filter(|v| !v.trim().is_empty())
            .with_context(|| format!("{name} is not set"))
    }

    fn binance(&self) -> anyhow::Result<Credentials> {
        use exchange::binance::signed::{API_KEY_VAR, API_SECRET_VAR};
        Ok(Credentials::new(
            self.need(API_KEY_VAR)?,
            self.need(API_SECRET_VAR)?,
        ))
    }

    fn etoro(&self) -> anyhow::Result<exchange::etoro::EtoroKeys> {
        use exchange::etoro::client::{API_KEY_VAR, USER_KEY_VAR};
        Ok(exchange::etoro::EtoroKeys::new(
            self.need(API_KEY_VAR)?,
            self.need(USER_KEY_VAR)?,
        ))
    }
}

/// Runs the audit and prints every finding. Errors (non-zero exit) when
/// any finding is an error.
pub async fn run(a: AuditArgs) -> anyhow::Result<()> {
    let cfg = Config::load(a.config.as_deref())?;
    let keys = Keys::load(a.env_file.as_deref())?;
    let route = preflight::books_route(&cfg)?;
    let network = match route {
        Route::Spot(n) | Route::UsdmOrders(n) | Route::Etoro(n) => n,
        Route::UsdmPaper | Route::MaxPaper => unreachable!("books_route refuses paper runs"),
    };
    let url = match a.db {
        Some(u) => u,
        None => route
            .books_url(&cfg.db, cfg.name.as_deref())
            .context("no books on disk")?,
    };
    if a.migrate {
        SqlStore::open(&url)
            .await
            .with_context(|| format!("migrating {url}"))?;
    }
    let url = read_only(&url);
    println!("auditing {url} ({})", route.describe());
    let store = SqlStore::connect(&url)
        .await
        .with_context(|| format!("opening {url}"))?;
    let pending = store.pending_migrations().await?;
    anyhow::ensure!(
        pending.is_empty(),
        "the database is from an older version ({} migration(s) pending: {}); \
         rerun with --migrate (schema only; `run` would apply them too)",
        pending.len(),
        pending.join(", ")
    );
    let stamped = store.network().await?;
    let want = config::network_name(network);
    if let Some(n) = &stamped {
        anyhow::ensure!(
            n == want,
            "the database belongs to network {n}, the config to {want}: wrong db or config"
        );
    }
    let trades = store.all_trades().await?;
    let funding = store.all_funding().await?;
    let holdings = store.list_holdings().await?;
    let orders = store.all_orders().await?;
    println!(
        "{} trade(s), {} funding payment(s), {} holding(s), {} journaled order(s)",
        trades.len(),
        funding.len(),
        holdings.len(),
        orders.len()
    );

    let mut ids = instruments_in(&trades, &funding, &holdings);
    for id in &cfg.whitelist {
        if !ids.contains(id) {
            ids.push(id.clone());
        }
    }
    let timeout = Duration::from_secs(cfg.exchange.http_timeout_secs);
    let mut findings = Vec::new();
    match route {
        Route::Spot(n) => {
            let rest = cfg
                .exchange
                .rest_url
                .clone()
                .unwrap_or_else(|| spot_rest(n).to_owned());
            let public = PublicClient::with_timeout(rest.clone(), timeout);
            let resolved = resolve(&ids, &mut findings, |id| public.instrument(id.symbol())).await;
            findings.extend(check_books(
                &trades,
                &funding,
                &holdings,
                &orders,
                &by_id(&resolved),
            ));
            if !a.books_only {
                let mut client = SignedClient::new(
                    rest,
                    Box::new(ReqwestTransport::new(timeout)?),
                    keys.binance()?,
                    Box::new(SystemClock),
                );
                client.sync_time().await?;
                findings.extend(
                    exchange::binance::audit::spot(&client, &resolved, &trades, &holdings, &orders)
                        .await?,
                );
            }
        }
        Route::UsdmOrders(n) => {
            let host = match n {
                Network::Live => usdm::LIVE_URL,
                Network::Demo => usdm::DEMO_URL,
                Network::Testnet => usdm::TESTNET_URL,
            };
            let public = PublicClient::usdm(host);
            let resolved = resolve(&ids, &mut findings, |id| public.instrument(id.symbol())).await;
            findings.extend(check_books(
                &trades,
                &funding,
                &holdings,
                &orders,
                &by_id(&resolved),
            ));
            if !a.books_only {
                let mut client = SignedClient::new(
                    host,
                    Box::new(ReqwestTransport::new(timeout)?),
                    keys.binance()?,
                    Box::new(SystemClock),
                );
                client.sync_time_at("/fapi/v1/time").await?;
                findings.extend(
                    exchange::binance::audit::usdm(
                        &client,
                        &resolved,
                        &trades,
                        &holdings,
                        &orders,
                        &funding,
                        crate::now(),
                    )
                    .await?,
                );
            }
        }
        Route::Etoro(n) => {
            use exchange::etoro::{Account, EtoroClient, REST_URL};
            let account = if n == Network::Live {
                Account::Real
            } else {
                Account::Demo
            };
            let client = EtoroClient::new(REST_URL, keys.etoro()?, account, timeout);
            let mut resolved = Vec::new();
            for id in &ids {
                match client.instrument(id.symbol()).await {
                    Ok(e) => resolved.push((e.instrument, e.etoro_id)),
                    Err(e) => findings.push(unresolved(id, &e)),
                }
            }
            let plain: Vec<Instrument> = resolved.iter().map(|(i, _)| i.clone()).collect();
            findings.extend(check_books(
                &trades,
                &funding,
                &holdings,
                &orders,
                &by_id(&plain),
            ));
            if !a.books_only {
                findings.extend(
                    exchange::etoro::audit::positions(&client, &resolved, &trades, &holdings)
                        .await?,
                );
            }
        }
        Route::UsdmPaper | Route::MaxPaper => unreachable!("books_route refuses paper runs"),
    }

    findings.sort_by(|a, b| {
        let key = |f: &Finding| f.instrument.as_ref().map(ToString::to_string);
        key(a).cmp(&key(b))
    });
    for f in &findings {
        println!("{f}");
    }
    let errors = findings.iter().filter(|f| f.level == Level::Error).count();
    let notes = findings.iter().filter(|f| f.level == Level::Note).count();
    if a.books_only {
        println!("(books only: the account was not read)");
    }
    anyhow::ensure!(
        errors == 0,
        "audit found {errors} error(s), {notes} note(s)"
    );
    println!("audit: no errors, {notes} note(s)");
    Ok(())
}

fn spot_rest(n: Network) -> &'static str {
    match n {
        Network::Live => LIVE_REST_URL,
        Network::Demo => DEMO_REST_URL,
        Network::Testnet => TESTNET_REST_URL,
    }
}

/// Resolves each id on its own: one that fails (delisted since, a typo in
/// an old whitelist) leaves a finding, not a failed audit.
async fn resolve<'a, F, Fut>(
    ids: &'a [InstrumentId],
    findings: &mut Vec<Finding>,
    fetch: F,
) -> Vec<Instrument>
where
    F: Fn(&'a InstrumentId) -> Fut,
    Fut: std::future::Future<Output = Result<Instrument, ExchangeError>>,
{
    let mut out = Vec::new();
    for id in ids {
        match fetch(id).await {
            Ok(i) => out.push(i),
            Err(e) => findings.push(unresolved(id, &e)),
        }
    }
    out
}

fn unresolved(id: &InstrumentId, e: &ExchangeError) -> Finding {
    Finding::note(Some(id), format!("instrument data not fetched: {e}"))
}

fn by_id(instruments: &[Instrument]) -> HashMap<InstrumentId, Instrument> {
    instruments
        .iter()
        .map(|i| (i.id.clone(), i.clone()))
        .collect()
}

/// `url` opened read-only: SQLite `mode=ro` in place of `rwc` (a missing
/// file is then an error, not a new empty database). Other backends as is.
fn read_only(url: &str) -> String {
    if !url.starts_with("sqlite:") {
        return url.to_owned();
    }
    if url.contains("mode=") {
        url.replace("mode=rwc", "mode=ro")
            .replace("mode=rw", "mode=ro")
    } else if url.contains('?') {
        format!("{url}&mode=ro")
    } else {
        format!("{url}?mode=ro")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Keys from an env file win over the shell's; a blank one is missing.
    #[test]
    fn keys_from_an_env_file() {
        let keys = Keys(Some(HashMap::from([
            ("BINANCE_API_KEY".to_owned(), "k".to_owned()),
            ("BINANCE_API_SECRET".to_owned(), " ".to_owned()),
        ])));
        assert_eq!(keys.need("BINANCE_API_KEY").unwrap(), "k");
        let err = keys.binance().unwrap_err().to_string();
        assert_eq!(err, "BINANCE_API_SECRET is not set");
        assert!(keys.etoro().is_err());
    }

    #[test]
    fn sqlite_urls_open_read_only() {
        assert_eq!(
            read_only("sqlite://data/demo.db?mode=rwc"),
            "sqlite://data/demo.db?mode=ro"
        );
        assert_eq!(read_only("sqlite://bot.db"), "sqlite://bot.db?mode=ro");
        assert_eq!(
            read_only("sqlite://bot.db?x=1"),
            "sqlite://bot.db?x=1&mode=ro"
        );
        assert_eq!(
            read_only("sqlite://bot.db?mode=ro"),
            "sqlite://bot.db?mode=ro"
        );
        assert_eq!(read_only("mysql://u@h/db"), "mysql://u@h/db");
    }
}
