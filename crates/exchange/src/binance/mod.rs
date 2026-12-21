//! Binance spot. [`public`] reads market data that needs no API key;
//! [`signed`] holds credentials, request signing and the HTTP transport
//! used for account endpoints; [`ws`] streams closed klines;
//! [`user_stream`] says which of the account's orders changed.

pub mod audit;
mod broker;
pub mod delist;
pub mod earn;
pub mod feed;
mod fees;
pub mod limits;
mod provider;
pub mod public;
pub mod reconcile;
pub mod signed;
pub mod status;
pub mod us_paper;
pub mod usdm;
pub mod usdm_live;
pub mod usdm_paper;
pub mod user_stream;
pub mod ws;

pub use broker::{BinanceBroker, CLIENT_ID_PREFIX, run_tag};
pub use provider::{BinanceConfig, BinanceSpotProvider, Network, SpotExchange};
pub use public::PublicClient;
pub use signed::{
    Clock, Credentials, HttpRequest, HttpResponse, Method, ReqwestTransport, SignedClient,
    SystemClock, Transport,
};
pub use user_stream::{DEMO_WS_API_URL, LIVE_WS_API_URL, TESTNET_WS_API_URL, UserStream};
pub use ws::KlineStream;

/// Binance's market-data-only host: public endpoints, no key, separate
/// rate limits from trading. Real (mainnet) history, which is what a
/// backtest wants even when trading targets testnet.
pub const PUBLIC_DATA_URL: &str = "https://data-api.binance.vision";

/// Longest any Binance HTTP request may take, unless configured otherwise.
/// Without a limit a stalled connection hangs the bot, close-out included.
pub const DEFAULT_HTTP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Spot REST host for real trading. Reached only through the live gate.
pub const LIVE_REST_URL: &str = "https://api.binance.com";
/// Spot testnet REST host: fake balances, same API.
pub const TESTNET_REST_URL: &str = "https://testnet.binance.vision";
/// Spot market-data WebSocket host for real trading.
pub const LIVE_WS_URL: &str = "wss://stream.binance.com:9443";
/// Spot testnet market-data WebSocket host.
pub const TESTNET_WS_URL: &str = "wss://stream.testnet.binance.vision";
/// Spot demo-trading REST host (keys from demo.binance.com): fake
/// balances, mainnet-like prices, same API.
pub const DEMO_REST_URL: &str = "https://demo-api.binance.com";
/// Spot demo-trading market-data WebSocket host.
pub const DEMO_WS_URL: &str = "wss://demo-stream.binance.com";

/// Venue id of Binance.US (`binance-us:BTCUSD`): a separate exchange for
/// US residents with its own books, pairs (USD quotes) and accounts, on the
/// same spot API as Binance. No testnet (`testnet.binance.us` 404,
/// 2026-12-21): its only host is real money.
pub const US_VENUE: &str = "binance-us";
/// Binance.US REST host: keyless market data and, with a key, real orders.
pub const US_REST_URL: &str = "https://api.binance.us";
/// Binance.US market-data WebSocket host (combined `/stream`, same kline
/// frames as Binance; checked 2026-12-21).
pub const US_WS_URL: &str = "wss://stream.binance.us:9443";
