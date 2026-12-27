//! Third-party browser code the pages load from our own origin: TradingView
//! Lightweight Charts™ (Apache-2.0), the candlestick chart of the dashboard
//! and `trade-bot console`.
//!
//! Vendored unmodified (`vendor/lightweight-charts/`: the standalone
//! production build, its LICENSE, the upstream NOTICE and a `SOURCE` file
//! with where it came from and its hashes), embedded in the binary and
//! served here, so a page never reaches a CDN: it works offline and no
//! third party learns that a bot's page is open. The file's SHA-256 is
//! pinned by a test, so a changed file can't slip in unnoticed.
//!
//! The license asks every page using it to show TradingView's attribution
//! notice ([`NOTICE`]) and a link to tradingview.com: both pages keep the
//! chart's default attribution logo (that link) and print the notice under
//! the chart.

use axum::Router;
use axum::http::header;
use axum::routing::get;

/// Upstream version, also in [`SCRIPT_PATH`]: a new version is a new URL,
/// so a browser never mixes a cached old file with a new page.
pub const CHARTS_VERSION: &str = "5.4.0";
/// Where the pages load the library from (it defines the global
/// `LightweightCharts`).
pub const SCRIPT_PATH: &str = "/vendor/lightweight-charts-5.4.0.js";
/// The standalone production build, as published on npm.
pub const CHARTS_JS: &str =
    include_str!("vendor/lightweight-charts/lightweight-charts.standalone.production.js");
/// Its license (Apache License 2.0), served at `/vendor/lightweight-charts/LICENSE`.
pub const LICENSE: &str = include_str!("vendor/lightweight-charts/LICENSE");
/// TradingView's attribution notice, served at `/vendor/lightweight-charts/NOTICE`.
pub const NOTICE: &str = include_str!("vendor/lightweight-charts/NOTICE");

/// Routes the library, its license and notice. They carry no data, so a
/// token check need not cover them (the dashboard serves them beside its
/// page); a year's caching is safe because the path names the version.
pub fn routes<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route(
            SCRIPT_PATH,
            get(|| async {
                (
                    [
                        (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
                        (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
                    ],
                    CHARTS_JS,
                )
            }),
        )
        .route(
            "/vendor/lightweight-charts/LICENSE",
            get(|| async { text(LICENSE) }),
        )
        .route(
            "/vendor/lightweight-charts/NOTICE",
            get(|| async { text(NOTICE) }),
        )
}

fn text(body: &'static str) -> ([(header::HeaderName, &'static str); 1], &'static str) {
    ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    /// The file is the one whose hash was checked against npm's
    /// `dist.integrity` when it was vendored (`SOURCE`).
    #[test]
    fn the_vendored_library_is_the_published_build() {
        let digest = Sha256::digest(CHARTS_JS.as_bytes());
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "c46c8cf0ece6dbb2c827220ac3c4f530b839766b3f87ec604c6e4a4587f48cbd"
        );
        assert!(CHARTS_JS.contains(&format!("Lightweight Charts™ v{CHARTS_VERSION}")));
        assert!(SCRIPT_PATH.contains(CHARTS_VERSION));
        assert!(LICENSE.contains("Apache License"));
        assert!(
            NOTICE.contains("TradingView, Inc.") && NOTICE.contains("https://www.tradingview.com/")
        );
    }

    #[tokio::test]
    async fn the_library_is_served_from_our_own_origin() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, routes::<()>()).await });
        let r = reqwest::get(format!("http://{addr}{SCRIPT_PATH}"))
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        assert!(
            r.headers()[header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .starts_with("text/javascript")
        );
        assert_eq!(r.text().await.unwrap(), CHARTS_JS);
        let n = reqwest::get(format!("http://{addr}/vendor/lightweight-charts/NOTICE"))
            .await
            .unwrap();
        assert_eq!(n.text().await.unwrap(), NOTICE);
    }
}
