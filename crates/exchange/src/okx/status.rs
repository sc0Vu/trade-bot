//! OKX pair state as `MarketEvent::TradingStatus`, through the shared
//! [`crate::binance::status::StatusWatch`].
//!
//! OKX gives each pair a `state` (docs, Get instruments, read 2026-12-24):
//! `live` trades; `suspend` doesn't; `preopen` is listed but not yet
//! trading; `test` is a test pair that can't be traded; `rebase` can't be
//! traded while rebasing; `post_only` takes post-only limit orders only
//! (market and ordinary limit orders refused). Only `live` counts as
//! trading here: under `post_only` this bot's market orders would be
//! refused, so halting the pair is the honest reading. A pair OKX no
//! longer lists is not trading either.
//!
//! Each poll reads every whitelisted pair's state afresh, one request per
//! pair (`/api/v5/public/instruments?instId=`, weight 2 of 40 per 2 s, per
//! IP), never the whole 1.3 MB list.

use super::OkxPublicClient;
use crate::ExchangeError;
use crate::binance::status::StatusSource;
use async_trait::async_trait;
use bot_core::Symbol;
use std::collections::HashMap;
use std::sync::Arc;

/// How often a run asks for its pairs' state: each minute (a suspension
/// comes without notice).
pub const STATUS_POLL: std::time::Duration = std::time::Duration::from_secs(60);

/// True when OKX's `state` lets this bot trade the pair.
pub fn is_trading(state: &str) -> bool {
    state == "live"
}

/// [`StatusSource`] over OKX's public instruments endpoint.
pub struct OkxStatus(pub Arc<OkxPublicClient>);

#[async_trait]
impl StatusSource for OkxStatus {
    async fn statuses(
        &mut self,
        symbols: &[Symbol],
    ) -> Result<HashMap<Symbol, bool>, ExchangeError> {
        let mut out = HashMap::with_capacity(symbols.len());
        for s in symbols {
            let trading = match self.0.market(s).await {
                Ok(m) => {
                    let inst = m.inst_id.clone();
                    self.0.state(&inst).await?.is_some_and(|st| is_trading(&st))
                }
                Err(ExchangeError::UnknownInstrument(_)) => false,
                Err(e) => return Err(e),
            };
            out.insert(s.clone(), trading);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn only_live_trades() {
        assert!(is_trading("live"));
        for s in ["suspend", "preopen", "test", "rebase", "post_only", ""] {
            assert!(!is_trading(s), "{s}");
        }
    }

    /// A local server playing OKX: the list says both pairs are live (the
    /// start's view); asked afresh, ETH-USDT is `suspend`. Every request
    /// carries the demo header (a demo client), and the state is read per
    /// pair.
    #[tokio::test]
    async fn state_is_read_afresh_per_pair() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut lines = Vec::new();
            for _ in 0..3 {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = s.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_lowercase();
                assert!(req.contains("x-simulated-trading: 1"), "{req}");
                let line = req.lines().next().unwrap().to_owned();
                let row = |inst: &str, base: &str, state: &str| {
                    format!(
                        r#"{{"instId":"{inst}","baseCcy":"{base}","quoteCcy":"USDT","tickSz":"0.1","lotSz":"0.0001","minSz":"0.0001","state":"{state}"}}"#
                    )
                };
                let data = if line.contains("instid=eth-usdt") {
                    format!("[{}]", row("ETH-USDT", "ETH", "suspend"))
                } else if line.contains("instid=btc-usdt") {
                    format!("[{}]", row("BTC-USDT", "BTC", "live"))
                } else {
                    format!(
                        "[{},{}]",
                        row("BTC-USDT", "BTC", "live"),
                        row("ETH-USDT", "ETH", "live")
                    )
                };
                lines.push(line);
                let body = format!(r#"{{"code":"0","msg":"","data":{data}}}"#);
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                s.write_all(reply.as_bytes()).await.unwrap();
            }
            lines
        });
        let client = Arc::new(OkxPublicClient::new(format!("http://{addr}")).demo());
        let btc = Symbol::new("BTCUSDT").unwrap();
        let eth = Symbol::new("ETHUSDT").unwrap();
        let got = OkxStatus(client)
            .statuses(&[btc.clone(), eth.clone()])
            .await
            .unwrap();
        assert!(got[&btc]);
        assert!(!got[&eth]);
        let lines = server.await.unwrap();
        assert_eq!(lines.len(), 3, "the list once, then one state per pair");
    }
}
