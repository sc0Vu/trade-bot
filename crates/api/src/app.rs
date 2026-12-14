//! What makes a page installable as an app (a PWA): a web app manifest and
//! its icons, shared by the dashboard and `trade-bot console`.
//!
//! Chrome and Edge offer "Install" for a page that links a manifest with a
//! name, a start URL, `display: standalone` and 192 and 512 px icons, when
//! served from a secure origin: HTTPS or loopback (`http://127.0.0.1`
//! counts). No service worker: the page is served by the binary and must
//! never come from a stale cache after an upgrade, and offline it has
//! nothing to show. Safari (macOS 14+) installs any page via File > Add to
//! Dock. An installed app is a window onto the same server: it works while
//! that server runs and needs nothing else.

use axum::Router;
use axum::http::header;
use axum::response::IntoResponse;
use axum::routing::get;

/// The app icon, 192 px (manifest and `apple-touch-icon`).
pub const ICON_192: &[u8] = include_bytes!("icon-192.png");
/// The app icon, 512 px (manifest; the macOS `.app` icon is built from it).
pub const ICON_512: &[u8] = include_bytes!("icon-512.png");

/// The manifest's JSON for an app named `name` that opens at `/`.
pub fn manifest(name: &str, short_name: &str) -> String {
    serde_json::json!({
        "name": name,
        "short_name": short_name,
        "start_url": "/",
        "scope": "/",
        "display": "standalone",
        "background_color": "#0f1216",
        "theme_color": "#2563eb",
        "icons": [
            { "src": "/icon-192.png", "sizes": "192x192", "type": "image/png" },
            { "src": "/icon-512.png", "sizes": "512x512", "type": "image/png" },
        ],
    })
    .to_string()
}

/// Routes `/app.webmanifest`, `/icon-192.png` and `/icon-512.png`. They
/// carry no data, so a token check need not cover them.
pub fn routes<S: Clone + Send + Sync + 'static>(name: &str, short_name: &str) -> Router<S> {
    let body = manifest(name, short_name);
    Router::new()
        .route(
            "/app.webmanifest",
            get(move || async move { ([(header::CONTENT_TYPE, "application/manifest+json")], body) }),
        )
        .route("/icon-192.png", get(|| async { png(ICON_192) }))
        .route("/icon-512.png", get(|| async { png(ICON_512) }))
}

fn png(bytes: &'static [u8]) -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "image/png")], bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What Chrome requires to offer "Install".
    #[test]
    fn manifest_has_what_install_needs() {
        let m: serde_json::Value = serde_json::from_str(&manifest("trade-bot x", "x")).unwrap();
        assert_eq!(m["name"], "trade-bot x");
        assert_eq!(m["start_url"], "/");
        assert_eq!(m["display"], "standalone");
        let sizes: Vec<_> = m["icons"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["sizes"].as_str().unwrap())
            .collect();
        assert_eq!(sizes, ["192x192", "512x512"]);
    }

    /// The icons are PNGs of the size their name says (IHDR width/height).
    #[test]
    fn icons_are_pngs_of_their_size() {
        for (bytes, side) in [(ICON_192, 192u32), (ICON_512, 512)] {
            assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
            let w = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
            let h = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
            assert_eq!((w, h), (side, side));
        }
    }
}
