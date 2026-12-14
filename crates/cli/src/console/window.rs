//! Opens a URL as an app window: a Chromium-family browser's `--app` mode
//! (a window with no tabs or address bar, its own Dock / taskbar entry),
//! else the default browser. Nothing to configure: the first installed
//! browser on a fixed list wins. A failure only prints where to go.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// macOS bundles tried in order, under `/Applications` then
/// `~/Applications`.
const MAC_BROWSERS: [&str; 4] = [
    "Google Chrome",
    "Microsoft Edge",
    "Brave Browser",
    "Chromium",
];
/// Linux executables tried in order on `PATH`.
const LINUX_BROWSERS: [&str; 6] = [
    "google-chrome",
    "google-chrome-stable",
    "chromium",
    "chromium-browser",
    "microsoft-edge",
    "brave-browser",
];

/// Opens `url` in a window (see the module), without waiting for it.
pub(super) fn open(url: &str) {
    let argv = command(
        std::env::consts::OS,
        url,
        std::env::var_os("HOME").map(PathBuf::from).as_deref(),
        std::env::var_os("PATH"),
        &|p| p.exists(),
    );
    let Some((program, args)) = argv.split_first() else {
        println!("open {url} in a browser");
        return;
    };
    match Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        // Reaped off the server's path: the launcher (`open`, `cmd`) exits
        // at once; a browser started directly lives on.
        Ok(mut child) => {
            std::thread::spawn(move || child.wait());
        }
        Err(e) => println!("couldn't start {program} ({e}): open {url} in a browser"),
    }
}

/// The program and arguments that open `url` on `os` (`std::env::consts::OS`
/// values); empty = no known way. `exists` checks a path (a test passes a
/// fake file system).
fn command(
    os: &str,
    url: &str,
    home: Option<&Path>,
    path: Option<OsString>,
    exists: &dyn Fn(&Path) -> bool,
) -> Vec<String> {
    let app = format!("--app={url}");
    match os {
        "macos" => {
            let mut roots = vec![PathBuf::from("/Applications")];
            roots.extend(home.map(|h| h.join("Applications")));
            let found = MAC_BROWSERS.iter().find_map(|name| {
                roots
                    .iter()
                    .map(|r| r.join(format!("{name}.app")))
                    .find(|p| exists(p))
            });
            match found {
                // `-n`: pass the arguments even when the browser runs
                // already (it hands them to the running instance).
                Some(bundle) => vec![
                    "open".into(),
                    "-na".into(),
                    bundle.to_string_lossy().into_owned(),
                    "--args".into(),
                    app,
                ],
                None => vec!["open".into(), url.into()],
            }
        }
        // Edge ships with Windows 10 and 11.
        "windows" => vec![
            "cmd".into(),
            "/C".into(),
            "start".into(),
            String::new(),
            "msedge".into(),
            app,
        ],
        _ => {
            let dirs: Vec<PathBuf> = path
                .map(|p| std::env::split_paths(&p).collect())
                .unwrap_or_default();
            let found = LINUX_BROWSERS
                .iter()
                .find(|b| dirs.iter().any(|d| exists(&d.join(b))));
            match found {
                Some(b) => vec![(*b).into(), app],
                None => vec!["xdg-open".into(), url.into()],
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "http://127.0.0.1:9186/";

    fn having(paths: &'static [&'static str]) -> impl Fn(&Path) -> bool {
        move |p| paths.iter().any(|q| Path::new(q) == p)
    }

    /// macOS: the first listed browser installed, system-wide before the
    /// user's own Applications; none → the default browser.
    #[test]
    fn macos_prefers_a_chromium_app_window() {
        let home = Path::new("/Users/me");
        let edge_and_brave = having(&[
            "/Users/me/Applications/Microsoft Edge.app",
            "/Applications/Brave Browser.app",
        ]);
        assert_eq!(
            command("macos", URL, Some(home), None, &edge_and_brave),
            [
                "open",
                "-na",
                "/Users/me/Applications/Microsoft Edge.app",
                "--args",
                "--app=http://127.0.0.1:9186/"
            ]
        );
        assert_eq!(
            command("macos", URL, Some(home), None, &having(&[])),
            ["open", URL]
        );
    }

    /// Linux: the first listed browser on PATH; none → xdg-open.
    #[test]
    fn linux_looks_on_path() {
        let path = Some(OsString::from("/usr/local/bin:/usr/bin"));
        let chromium = having(&["/usr/bin/chromium", "/usr/bin/brave-browser"]);
        assert_eq!(
            command("linux", URL, None, path.clone(), &chromium),
            ["chromium", "--app=http://127.0.0.1:9186/"]
        );
        assert_eq!(
            command("linux", URL, None, path, &having(&[])),
            ["xdg-open", URL]
        );
    }

    /// Windows: Edge, through `start` (its empty first argument is the
    /// window title).
    #[test]
    fn windows_uses_edge() {
        assert_eq!(
            command("windows", URL, None, None, &having(&[])),
            [
                "cmd",
                "/C",
                "start",
                "",
                "msedge",
                "--app=http://127.0.0.1:9186/"
            ]
        );
    }
}
