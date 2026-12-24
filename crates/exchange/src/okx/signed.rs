//! OKX account access: the three secrets, request signing, and the HTTP
//! transport behind a trait so tests never touch the network.
//!
//! OKX signs every private request with four headers (docs, REST
//! Authentication, read 2026-12-24): `OK-ACCESS-KEY`, `OK-ACCESS-PASSPHRASE`
//! (chosen when the key was made), `OK-ACCESS-TIMESTAMP` (ISO 8601 UTC with
//! milliseconds, `2020-12-08T09:08:57.715Z`; more than 30 s off OKX's
//! clock is refused, 50102) and `OK-ACCESS-SIGN` = base64(HMAC-SHA256(
//! secret, timestamp + METHOD + request path with its query + body)).
//!
//! Demo trading shares the production host; a request is a demo one when
//! it carries `x-simulated-trading: 1`, and a demo key works only there
//! (a production key is refused in demo and the other way round). The
//! header is set by the client from its [`Env`], on every request, never
//! per call: one client can't send a production request by mistake.
//!
//! Keys come only from environment variables (invariant 6); no value
//! appears in `Debug` output, logs or errors.

use crate::ExchangeError;
use crate::binance::signed::{Clock, Method};
use crate::rate_limit::{Kind, Limit, RateLimiter};
use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, KeyInit, Mac};
use serde_json::Value;
use sha2::Sha256;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

/// Default env var holding the API key.
pub const API_KEY_VAR: &str = "OKX_API_KEY";
/// Default env var holding the secret key.
pub const API_SECRET_VAR: &str = "OKX_API_SECRET";
/// Default env var holding the passphrase set when the key was created.
pub const PASSPHRASE_VAR: &str = "OKX_API_PASSPHRASE";

/// After a 429 (or code 50011 / 50061), hold every request this long: OKX
/// limits over 2 s windows.
const BACKOFF: Duration = Duration::from_secs(5);

/// Which OKX account a client trades: demo trading (fake balances, OKX's
/// demo order book) or production (real money).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Env {
    /// Every request carries `x-simulated-trading: 1`.
    Demo,
    /// Real money; reached only through the CLI's live gate (invariant 7).
    Live,
}

/// API key, secret and passphrase. `Debug` prints none of them.
#[derive(Clone)]
pub struct OkxCredentials {
    key: String,
    secret: String,
    passphrase: String,
}

impl fmt::Debug for OkxCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "OkxCredentials { key: <redacted>, secret: <redacted>, passphrase: <redacted> }",
        )
    }
}

impl OkxCredentials {
    pub fn new(
        key: impl Into<String>,
        secret: impl Into<String>,
        passphrase: impl Into<String>,
    ) -> Self {
        Self {
            key: key.into(),
            secret: secret.into(),
            passphrase: passphrase.into(),
        }
    }

    /// Reads the three variables a config names (`exchange.key_env`,
    /// `secret_env`, `passphrase_env`). Missing or blank is an error naming
    /// the variable, never echoing a value.
    pub fn from_env_named(
        key_var: &str,
        secret_var: &str,
        passphrase_var: &str,
    ) -> Result<Self, ExchangeError> {
        let need = |name: &str| {
            std::env::var(name)
                .ok()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| ExchangeError::Credentials(format!("{name} is not set")))
        };
        Ok(Self::new(
            need(key_var)?,
            need(secret_var)?,
            need(passphrase_var)?,
        ))
    }
}

/// Base64 HMAC-SHA256 of `prehash` keyed by `secret`: OKX's
/// `OK-ACCESS-SIGN`.
pub fn sign(secret: &str, prehash: &str) -> String {
    // HMAC accepts keys of any length, so this can't fail.
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(secret.as_bytes())
        .unwrap_or_else(|_| unreachable!("HMAC takes any key length"));
    mac.update(prehash.as_bytes());
    STANDARD.encode(mac.finalize().into_bytes())
}

/// `OK-ACCESS-TIMESTAMP` of a UTC millisecond time:
/// `2020-12-08T09:08:57.715Z`.
pub fn timestamp(ms: i64) -> String {
    let secs = crate::etoro::market::iso(ms);
    format!("{}.{:03}Z", secs.trim_end_matches('Z'), ms.rem_euclid(1000))
}

/// One HTTP call, already signed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OkxRequest {
    pub method: Method,
    /// Path with its query string (`/api/v5/trade/order?instId=..`), as
    /// signed.
    pub path: String,
    /// JSON body of a POST, as signed; empty for a GET.
    pub body: String,
    /// Header names and values, the secrets' included (never logged).
    pub headers: Vec<(&'static str, String)>,
}

/// An HTTP answer: status and body text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OkxResponse {
    pub status: u16,
    pub body: String,
}

/// Sends OKX requests. Real code uses [`ReqwestOkx`]; tests a fake that
/// records requests and answers canned bodies.
#[async_trait]
pub trait OkxTransport: Send + Sync {
    async fn send(&self, base: &str, req: OkxRequest) -> Result<OkxResponse, ExchangeError>;
}

/// [`OkxTransport`] over reqwest, every request bounded by a timeout (one
/// that runs out is [`ExchangeError::Http`]: the run stops, and a submit
/// that timed out is found by the next reconcile).
#[derive(Clone)]
pub struct ReqwestOkx(reqwest::Client);

impl ReqwestOkx {
    pub fn new(timeout: Duration) -> Result<Self, ExchangeError> {
        reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .map(Self)
            .map_err(|e| ExchangeError::Http(format!("building HTTP client: {e}")))
    }
}

#[async_trait]
impl OkxTransport for ReqwestOkx {
    async fn send(&self, base: &str, req: OkxRequest) -> Result<OkxResponse, ExchangeError> {
        let url = format!("{base}{}", req.path);
        let mut b = match req.method {
            Method::Get => self.0.get(url),
            Method::Post => self.0.post(url).body(req.body),
            Method::Delete => self.0.delete(url),
        };
        for (k, v) in req.headers {
            b = b.header(k, v);
        }
        let res = b
            .send()
            .await
            .map_err(|e| ExchangeError::Http(e.without_url().to_string()))?;
        let status = res.status().as_u16();
        let body = res
            .text()
            .await
            .map_err(|e| ExchangeError::Http(e.without_url().to_string()))?;
        Ok(OkxResponse { status, body })
    }
}

/// Weights in the private request window ([`private_limits`]): 60 per 2 s.
/// OKX limits each private endpoint on its own, per user ID (trading ones
/// per user ID and instrument), over 2 s (docs, read 2026-12-24): place,
/// cancel, order details, pending orders and fills 60; fills history and
/// balance 10; account config 5; server time 10 per IP; the algo order
/// endpoints (place, cancel, details, pending list) 20. One shared window
/// of 60 with the smaller endpoints weighing 60/limit keeps each under its
/// own, whatever the mix (conservative: the trading ones are per
/// instrument).
pub fn weight(path: &str) -> u64 {
    match path {
        "/api/v5/trade/fills-history" | "/api/v5/account/balance" | "/api/v5/public/time" => 6,
        "/api/v5/account/config" => 12,
        "/api/v5/trade/order-algo"
        | "/api/v5/trade/cancel-algos"
        | "/api/v5/trade/orders-algo-pending" => 3,
        _ => 1,
    }
}

/// OKX's private limits as one window (see [`weight`]), with the process's
/// share ([`crate::rate_limit::headroom`]).
pub fn private_limits() -> Vec<Limit> {
    vec![Limit::with_headroom(
        Kind::Weight,
        Duration::from_secs(2),
        60,
        crate::rate_limit::headroom(),
    )]
}

/// OKX codes that say "slow down": 50011 rate limit, 50013 busy, 50061
/// the sub-account's order rate.
const SLOW_DOWN: [i64; 3] = [50011, 50013, 50061];

/// Client for OKX's signed endpoints, on one [`Env`].
///
/// Every reply is `{"code": "0", "msg": "", "data": [...]}`; a code other
/// than `"0"` is [`ExchangeError::Venue`] with OKX's code. An order
/// request that fails as a whole answers code `"1"` with the order's own
/// refusal in `data[0].sCode` / `sMsg`; [`post_one`](Self::post_one)
/// reports that one (51008 insufficient balance, …).
pub struct OkxSignedClient {
    base: String,
    transport: Box<dyn OkxTransport>,
    creds: OkxCredentials,
    clock: Box<dyn Clock>,
    env: Env,
    offset_ms: i64,
    limiter: Arc<RateLimiter>,
}

impl OkxSignedClient {
    pub fn new(
        base: impl Into<String>,
        transport: Box<dyn OkxTransport>,
        creds: OkxCredentials,
        clock: Box<dyn Clock>,
        env: Env,
    ) -> Self {
        Self {
            base: base.into().trim_end_matches('/').to_owned(),
            transport,
            creds,
            clock,
            env,
            offset_ms: 0,
            limiter: Arc::new(RateLimiter::new(private_limits())),
        }
    }

    /// Paces requests through `limiter` (share one among every client of
    /// one account: OKX counts private requests per user ID).
    pub fn with_limiter(mut self, limiter: Arc<RateLimiter>) -> Self {
        self.limiter = limiter;
        self
    }

    /// Demo trading or production.
    pub fn env(&self) -> Env {
        self.env
    }

    /// OKX's time as this client stamps requests, in ms.
    pub fn now_millis(&self) -> i64 {
        self.clock.now_millis() + self.offset_ms
    }

    /// Measures OKX's clock minus ours (`GET /api/v5/public/time`), so a
    /// skewed local clock doesn't get every request refused (50102).
    pub async fn sync_time(&mut self) -> Result<(), ExchangeError> {
        let before = self.clock.now_millis();
        let data = self
            .call(
                Method::Get,
                "/api/v5/public/time".into(),
                String::new(),
                false,
            )
            .await?;
        let server: i64 = data[0]["ts"]
            .as_str()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| ExchangeError::Decode("public/time ts".into()))?;
        let after = self.clock.now_millis();
        self.offset_ms = server - (before + after) / 2;
        Ok(())
    }

    /// Proves the key works before trading: `GET /api/v5/account/config`
    /// must answer with trade permission and an account mode that trades
    /// spot in `cash` mode (1 spot, 2 futures). A key refused (50101 wrong
    /// environment: a demo key on production or the other way round,
    /// 50105 passphrase, 50111 key, 50113 signature, 50119 unknown key) is
    /// [`ExchangeError::Credentials`] with a hint.
    pub async fn check_credentials(&self) -> Result<(), ExchangeError> {
        let data = self
            .get("/api/v5/account/config", &[])
            .await
            .map_err(|e| match e {
                ExchangeError::Venue { code, msg } if (50100..=50120).contains(&code) => {
                    ExchangeError::Credentials(format!(
                        "OKX refused the API key ({code}: {msg}); check key, secret and \
                         passphrase, its IP whitelist, and that it belongs to the configured \
                         network (demo trading keys and production keys are not \
                         interchangeable)"
                    ))
                }
                other => other,
            })?;
        let c = &data[0];
        let perm = c["perm"].as_str().unwrap_or_default();
        if !perm.split(',').any(|p| p.trim() == "trade") {
            return Err(ExchangeError::Credentials(
                "OKX API key works but lacks the trade permission".into(),
            ));
        }
        match c["acctLv"].as_str() {
            Some("1" | "2") => Ok(()),
            Some(lv) => Err(ExchangeError::Credentials(format!(
                "OKX account mode {lv} trades spot on margin (cross), not cash; this bot \
                 trades spot in cash mode: switch the account to spot mode (1) or futures \
                 mode (2) on the web or app"
            ))),
            None => Err(ExchangeError::Decode("account config acctLv".into())),
        }
    }

    /// Signed GET of `path` with `query`; the reply's `data`.
    pub async fn get(&self, path: &str, query: &[(&str, String)]) -> Result<Value, ExchangeError> {
        let q = query
            .iter()
            .map(|(k, v)| format!("{k}={}", encode(v)))
            .collect::<Vec<_>>()
            .join("&");
        let full = if q.is_empty() {
            path.to_owned()
        } else {
            format!("{path}?{q}")
        };
        self.call(Method::Get, full, String::new(), true).await
    }

    /// Signed POST of `body` (one JSON object) to `path`, for an endpoint
    /// acting on one order: the order's entry of `data`. Its own refusal
    /// (`sCode` ≠ `"0"`, the envelope then saying `"1"`) is
    /// [`ExchangeError::Venue`] with the order's code.
    pub async fn post_one(&self, path: &str, body: &Value) -> Result<Value, ExchangeError> {
        let data = self
            .call(Method::Post, path.to_owned(), body.to_string(), true)
            .await?;
        one_result(&data)
    }

    async fn call(
        &self,
        method: Method,
        path: String,
        body: String,
        signed: bool,
    ) -> Result<Value, ExchangeError> {
        let bare = path.split('?').next().unwrap_or(&path).to_owned();
        self.limiter
            .acquire(weight(&bare), 0)
            .await
            .map_err(|e| ExchangeError::RateLimited(e.to_string()))?;
        let mut headers = vec![
            ("Content-Type", "application/json".to_owned()),
            ("User-Agent", "trade-bot".to_owned()),
        ];
        if self.env == Env::Demo {
            headers.push(("x-simulated-trading", "1".to_owned()));
        }
        if signed {
            let ts = timestamp(self.now_millis());
            let verb = match method {
                Method::Get => "GET",
                Method::Post => "POST",
                Method::Delete => "DELETE",
            };
            let sig = sign(&self.creds.secret, &format!("{ts}{verb}{path}{body}"));
            headers.extend([
                ("OK-ACCESS-KEY", self.creds.key.clone()),
                ("OK-ACCESS-SIGN", sig),
                ("OK-ACCESS-TIMESTAMP", ts),
                ("OK-ACCESS-PASSPHRASE", self.creds.passphrase.clone()),
            ]);
        }
        let res = self
            .transport
            .send(
                &self.base,
                OkxRequest {
                    method,
                    path,
                    body,
                    headers,
                },
            )
            .await?;
        let parsed = parse_reply(&res.body);
        let slow = res.status == 429
            || matches!(&parsed, Err(ExchangeError::Venue { code, .. }) if SLOW_DOWN.contains(code));
        if slow {
            self.limiter.block_for(BACKOFF);
            metrics::counter!(crate::metrics::RATE_LIMITED).increment(1);
            tracing::warn!(path = %bare, "OKX rate limit hit; holding every request");
        }
        match parsed {
            Err(ExchangeError::Decode(m)) => Err(ExchangeError::Decode(format!(
                "{bare}: HTTP {}: {m}",
                res.status
            ))),
            Err(e) => Err(e),
            Ok(_) if res.status >= 400 => {
                Err(ExchangeError::Http(format!("{bare}: HTTP {}", res.status)))
            }
            Ok(v) => Ok(v),
        }
    }
}

/// The `data` of an OKX reply; a `code` other than `"0"` is
/// [`ExchangeError::Venue`] (code 1 = an order request whose entry says
/// why; see [`one_result`]).
fn parse_reply(body: &str) -> Result<Value, ExchangeError> {
    let v: Value =
        serde_json::from_str(body).map_err(|e| ExchangeError::Decode(format!("reply: {e}")))?;
    let code = v["code"]
        .as_str()
        .ok_or_else(|| ExchangeError::Decode("reply without code".into()))?;
    if code != "0" {
        let code: i64 = code.parse().unwrap_or(-1);
        // An order refused alone: its own code beats the envelope's "1".
        if code == 1
            && let Some(e) = v["data"].as_array().and_then(|a| a.first())
            && let Err(err) = one_result_entry(e)
        {
            return Err(err);
        }
        return Err(ExchangeError::Venue {
            code,
            msg: v["msg"].as_str().unwrap_or_default().to_owned(),
        });
    }
    Ok(v["data"].clone())
}

/// The single entry of an order endpoint's `data`, or its refusal.
fn one_result(data: &Value) -> Result<Value, ExchangeError> {
    let e = data
        .as_array()
        .and_then(|a| a.first())
        .ok_or_else(|| ExchangeError::Decode("order reply without data".into()))?;
    one_result_entry(e)?;
    Ok(e.clone())
}

fn one_result_entry(e: &Value) -> Result<(), ExchangeError> {
    match e["sCode"].as_str() {
        None | Some("0") => Ok(()),
        Some(c) => Err(ExchangeError::Venue {
            code: c.parse().unwrap_or(-1),
            msg: e["sMsg"].as_str().unwrap_or_default().to_owned(),
        }),
    }
}

/// Percent-encodes everything outside the URL unreserved set (values here
/// are instrument ids, order ids and numbers); signed as sent.
fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b',' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    /// Records every request; answers from a queue of canned bodies.
    #[derive(Clone, Default)]
    pub struct FakeOkx {
        pub sent: Arc<Mutex<Vec<OkxRequest>>>,
        pub replies: Arc<Mutex<VecDeque<OkxResponse>>>,
    }

    impl FakeOkx {
        pub fn reply(&self, status: u16, body: &str) {
            self.replies.lock().unwrap().push_back(OkxResponse {
                status,
                body: body.into(),
            });
        }
        /// A `code "0"` reply with `data`.
        pub fn ok(&self, data: &str) {
            self.reply(200, &format!(r#"{{"code":"0","msg":"","data":{data}}}"#));
        }
        pub fn sent(&self) -> Vec<OkxRequest> {
            self.sent.lock().unwrap().clone()
        }
        /// Paths (with query) of every request, in order.
        pub fn paths(&self) -> Vec<String> {
            self.sent().into_iter().map(|r| r.path).collect()
        }
    }

    #[async_trait]
    impl OkxTransport for FakeOkx {
        async fn send(&self, _base: &str, req: OkxRequest) -> Result<OkxResponse, ExchangeError> {
            self.sent.lock().unwrap().push(req.clone());
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| ExchangeError::Http(format!("no canned reply for {}", req.path)))
        }
    }

    pub fn header<'a>(req: &'a OkxRequest, name: &str) -> Option<&'a str> {
        req.headers
            .iter()
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.as_str())
    }

    /// A demo client on `t` at local time 1,607,418,537,715 ms
    /// (2020-12-08T09:08:57.715Z).
    pub fn client(t: &FakeOkx) -> OkxSignedClient {
        OkxSignedClient::new(
            "https://www.okx.com",
            Box::new(t.clone()),
            OkxCredentials::new("test-key", "test-secret", "test-pass"),
            Box::new(crate::binance::signed::fake::FixedClock(1_607_418_537_715)),
            Env::Demo,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{FakeOkx, client, header};
    use super::*;
    use serde_json::json;

    /// The docs' own timestamp example, from its millisecond time.
    #[test]
    fn timestamp_is_iso_with_milliseconds() {
        assert_eq!(timestamp(1_607_418_537_715), "2020-12-08T09:08:57.715Z");
        assert_eq!(timestamp(1_607_418_537_005), "2020-12-08T09:08:57.005Z");
    }

    /// Signatures computed independently (Python `hmac` + `base64`) over
    /// the docs' prehash shape: timestamp + METHOD + path?query + body.
    #[test]
    fn signature_is_base64_hmac_of_the_prehash() {
        assert_eq!(
            sign(
                "test-secret",
                "2020-12-08T09:08:57.715ZGET/api/v5/account/balance?ccy=BTC"
            ),
            "5KlCItRxE039QKll2OJlbYeUcSiPGR/z10UR7bbl68o="
        );
        assert_eq!(
            sign(
                "test-secret",
                r#"2020-12-08T09:08:57.715ZPOST/api/v5/trade/order{"instId":"BTC-USDT"}"#
            ),
            "xWraHx4luijR63s4vvbNLs/m4EDn5vcTMsgpkSfvg/M="
        );
    }

    /// A signed GET carries the four headers, the query inside the signed
    /// path, and, on a demo client, the demo header.
    #[tokio::test]
    async fn get_signs_the_query_and_marks_demo() {
        let t = FakeOkx::default();
        t.ok(r#"[{"ccy":"BTC"}]"#);
        let data = client(&t)
            .get("/api/v5/account/balance", &[("ccy", "BTC".into())])
            .await
            .unwrap();
        assert_eq!(data[0]["ccy"], "BTC");
        let r = &t.sent()[0];
        assert_eq!(t.paths(), ["/api/v5/account/balance?ccy=BTC"]);
        assert_eq!(header(r, "OK-ACCESS-KEY"), Some("test-key"));
        assert_eq!(header(r, "OK-ACCESS-PASSPHRASE"), Some("test-pass"));
        assert_eq!(
            header(r, "OK-ACCESS-TIMESTAMP"),
            Some("2020-12-08T09:08:57.715Z")
        );
        assert_eq!(
            header(r, "OK-ACCESS-SIGN"),
            Some("5KlCItRxE039QKll2OJlbYeUcSiPGR/z10UR7bbl68o=")
        );
        assert_eq!(header(r, "x-simulated-trading"), Some("1"));
    }

    /// A production client never sends the demo header.
    #[tokio::test]
    async fn live_client_sends_no_demo_header() {
        let t = FakeOkx::default();
        t.ok("[]");
        let c = OkxSignedClient::new(
            "x",
            Box::new(t.clone()),
            OkxCredentials::new("k", "s", "p"),
            Box::new(crate::binance::signed::fake::FixedClock(0)),
            Env::Live,
        );
        c.get("/api/v5/trade/orders-pending", &[]).await.unwrap();
        assert_eq!(header(&t.sent()[0], "x-simulated-trading"), None);
    }

    /// The body is signed exactly as sent.
    #[tokio::test]
    async fn post_signs_the_body_and_returns_the_entry() {
        let t = FakeOkx::default();
        t.ok(r#"[{"ordId":"312269865356374016","clOrdId":"tbx","sCode":"0","sMsg":""}]"#);
        let e = client(&t)
            .post_one("/api/v5/trade/order", &json!({"instId": "BTC-USDT"}))
            .await
            .unwrap();
        assert_eq!(e["ordId"], "312269865356374016");
        let r = &t.sent()[0];
        assert_eq!(r.body, r#"{"instId":"BTC-USDT"}"#);
        assert_eq!(
            header(r, "OK-ACCESS-SIGN"),
            Some("xWraHx4luijR63s4vvbNLs/m4EDn5vcTMsgpkSfvg/M=")
        );
    }

    /// An order refused alone answers code "1"; the error is the order's
    /// own code and reason (51008 insufficient balance: a rejection).
    #[tokio::test]
    async fn an_order_refusal_is_its_own_code() {
        let t = FakeOkx::default();
        t.reply(
            200,
            r#"{"code":"1","msg":"All operations failed","data":[{"ordId":"","clOrdId":"tbx","sCode":"51008","sMsg":"Order failed. Insufficient USDT balance in account"}]}"#,
        );
        let e = client(&t)
            .post_one("/api/v5/trade/order", &json!({}))
            .await
            .unwrap_err();
        assert!(matches!(e, ExchangeError::Venue { code: 51008, .. }), "{e}");
        assert!(e.is_order_rejection());
    }

    /// A refused key (HTTP 401, code 50119) is a credentials error with a
    /// hint; the key's value is never in it.
    #[tokio::test]
    async fn a_refused_key_is_a_credentials_error() {
        let t = FakeOkx::default();
        t.reply(401, r#"{"msg":"API key doesn't exist","code":"50119"}"#);
        let e = client(&t).check_credentials().await.unwrap_err();
        assert!(matches!(e, ExchangeError::Credentials(_)), "{e}");
        assert!(e.to_string().contains("50119"), "{e}");
        assert!(!e.to_string().contains("test-key"), "{e}");
        assert!(!format!("{:?}", OkxCredentials::new("a1", "b2", "c3")).contains("a1"));
    }

    /// Spot (1) and futures (2) modes trade spot in cash mode; the margin
    /// modes (3, 4) don't, and a key without trade permission can't trade.
    #[tokio::test]
    async fn account_mode_and_permission_are_checked() {
        for (lv, perm, ok) in [
            ("1", "read_only,trade", true),
            ("2", "read_only,trade", true),
            ("3", "read_only,trade", false),
            ("1", "read_only", false),
        ] {
            let t = FakeOkx::default();
            t.ok(&format!(r#"[{{"acctLv":"{lv}","perm":"{perm}"}}]"#));
            assert_eq!(
                client(&t).check_credentials().await.is_ok(),
                ok,
                "{lv} {perm}"
            );
        }
    }

    /// Server time minus the local clock becomes the stamp offset.
    #[tokio::test]
    async fn sync_time_moves_the_stamp() {
        let t = FakeOkx::default();
        t.ok(r#"[{"ts":"1607418547715"}]"#);
        let mut c = client(&t);
        c.sync_time().await.unwrap();
        assert_eq!(c.now_millis(), 1_607_418_547_715);
        assert_eq!(
            header(&t.sent()[0], "OK-ACCESS-KEY"),
            None,
            "time is public"
        );
    }

    /// Each endpoint's share of the 60-a-window stays within its own
    /// limit per 2 s (docs): 60 / weight ≥ requests allowed is never
    /// exceeded. Algo endpoints: 20 → weight 3.
    #[test]
    fn weights_keep_each_endpoint_under_its_limit() {
        for (path, limit) in [
            ("/api/v5/trade/order", 60),
            ("/api/v5/trade/fills-history", 10),
            ("/api/v5/account/config", 5),
            ("/api/v5/trade/order-algo", 20),
            ("/api/v5/trade/cancel-algos", 20),
            ("/api/v5/trade/orders-algo-pending", 20),
        ] {
            assert!(60 / weight(path) <= limit, "{path}");
        }
        assert_eq!(weight("/api/v5/trade/order-algo"), 3);
    }

    /// A 429 holds every later request; the error stops the run.
    #[tokio::test(start_paused = true)]
    async fn rate_limit_holds_requests() {
        let t = FakeOkx::default();
        t.reply(429, r#"{"code":"50011","msg":"Too Many Requests"}"#);
        t.ok("[]");
        let c = client(&t);
        let e = c.get("/api/v5/trade/fills", &[]).await.unwrap_err();
        assert!(!e.is_order_rejection());
        let start = tokio::time::Instant::now();
        c.get("/api/v5/trade/fills", &[]).await.unwrap();
        assert!(start.elapsed() >= BACKOFF);
    }
}
