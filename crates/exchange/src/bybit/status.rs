//! Bybit pair status as `MarketEvent::TradingStatus`, through the shared
//! [`crate::binance::status::StatusWatch`].
//!
//! Bybit's spot instruments carry a `status`, and the docs name one value
//! for spot: `Trading` (docs, Get Instruments Info, read 2026-12-24). A pair
//! Bybit stops trading leaves the list: asked by symbol, Bybit answers an
//! empty list (as for a symbol it never listed, checked 2026-12-24). So
//! `Trading` counts as trading and anything else, a missing pair included,
//! halts it for the engine.
//!
//! Each poll reads every whitelisted pair afresh, one request per pair
//! (`/v5/market/instruments-info?category=spot&symbol=`), never the whole
//! list.

use super::BybitPublicClient;
use crate::ExchangeError;
use crate::binance::status::StatusSource;
use async_trait::async_trait;
use bot_core::Symbol;
use std::collections::HashMap;
use std::sync::Arc;

/// How often a run asks for its pairs' status: each minute (a halt comes
/// without notice).
pub const STATUS_POLL: std::time::Duration = std::time::Duration::from_secs(60);

/// True when Bybit's `status` lets this bot trade the pair.
pub fn is_trading(status: &str) -> bool {
    status == "Trading"
}

/// [`StatusSource`] over Bybit's public instruments endpoint.
pub struct BybitStatus(pub Arc<BybitPublicClient>);

#[async_trait]
impl StatusSource for BybitStatus {
    async fn statuses(
        &mut self,
        symbols: &[Symbol],
    ) -> Result<HashMap<Symbol, bool>, ExchangeError> {
        let mut out = HashMap::with_capacity(symbols.len());
        for s in symbols {
            let trading = self.0.status(s).await?.is_some_and(|st| is_trading(&st));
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
    fn only_trading_trades() {
        assert!(is_trading("Trading"));
        for s in ["PreLaunch", "Closed", "Delivering", "trading", ""] {
            assert!(!is_trading(s), "{s}");
        }
    }

    /// A local server playing Bybit: BTCUSDT is listed and `Trading`,
    /// ETHUSDT gets an empty list (no longer listed), each asked by
    /// symbol.
    #[tokio::test]
    async fn status_is_read_per_pair_and_a_missing_pair_halts() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut lines = Vec::new();
            for _ in 0..2 {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = s.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let line = req.lines().next().unwrap().to_owned();
                assert!(line.contains("category=spot"), "{line}");
                let list = if line.contains("symbol=BTCUSDT") {
                    r#"[{"symbol":"BTCUSDT","status":"Trading"}]"#
                } else {
                    "[]"
                };
                lines.push(line);
                let body = format!(
                    r#"{{"retCode":0,"retMsg":"OK","result":{{"category":"spot","list":{list}}},"retExtInfo":{{}},"time":1798102585803}}"#
                );
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                s.write_all(reply.as_bytes()).await.unwrap();
            }
            lines
        });
        let client = Arc::new(BybitPublicClient::new(format!("http://{addr}")));
        let btc = Symbol::new("BTCUSDT").unwrap();
        let eth = Symbol::new("ETHUSDT").unwrap();
        let got = BybitStatus(client)
            .statuses(&[btc.clone(), eth.clone()])
            .await
            .unwrap();
        assert!(got[&btc]);
        assert!(!got[&eth]);
        let lines = server.await.unwrap();
        assert!(lines[1].contains("symbol=ETHUSDT"), "{lines:?}");
    }
}
