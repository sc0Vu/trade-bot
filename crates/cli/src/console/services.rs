//! The console's view of the bots installed with `trade-bot service`
//! ([`crate::service`]): each one's supervisor state, and Start / Stop /
//! Restart through its service manager.
//!
//! Only services `service install` wrote are listed (read back from their
//! files in the manager's directory), and only those can be named: an
//! action on any other name is refused before a command runs. Commands run
//! with a fixed argument list, never a shell ([`crate::service::Runner`]).
//!
//! Stopping always goes through the manager (systemd `stop`, launchd
//! `bootout`): it sends SIGTERM and the bot closes out (cancels its
//! orders, records fills; [`crate::shutdown`]); the console never kills a
//! process itself. A start is refused while the bot's kill-switch marker
//! exists (the bot would refuse it too, exit 3); and a service installed
//! live (`--live --i-understand`, typed at install) starts or restarts
//! only after its name is typed on the page: real money is never one click
//! away. One action at a time per service.

use super::bots::{BotEntry, read_list};
use super::{Console, Failure, bad};
use crate::service::{self, Action, Installed, Manager, Runner, Supervised};
use axum::Json;
use axum::extract::{Path as UrlPath, State};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// What the console drives services with.
pub(crate) struct Services {
    manager: Manager,
    /// `$HOME`: service files are under it. `None` = no services.
    home: Option<PathBuf>,
    runner: Arc<dyn Runner>,
    /// The latest action per service: running, or how it ended.
    actions: Mutex<HashMap<String, ActionView>>,
}

impl Services {
    /// This machine's manager, `$HOME`, real commands.
    pub(crate) fn system() -> Self {
        Self::new(
            Manager::current(),
            std::env::var_os("HOME").map(PathBuf::from),
            Arc::new(service::System),
        )
    }

    pub(crate) fn new(manager: Manager, home: Option<PathBuf>, runner: Arc<dyn Runner>) -> Self {
        Self {
            manager,
            home,
            runner,
            actions: Mutex::new(HashMap::new()),
        }
    }

    fn installed(&self) -> Vec<Installed> {
        self.home
            .as_deref()
            .map_or_else(Vec::new, |h| service::installed(self.manager, h))
    }

    fn actions(&self) -> std::sync::MutexGuard<'_, HashMap<String, ActionView>> {
        self.actions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The latest action asked of one service.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub(crate) struct ActionView {
    pub action: Action,
    /// Still running (the manager's command hasn't returned).
    pub running: bool,
    /// Why it failed, once it ended.
    pub error: Option<String>,
}

/// `GET /api/services`.
#[derive(Debug, Serialize)]
pub(crate) struct ServicesView {
    pub manager: Manager,
    pub services: Vec<ServiceView>,
}

#[derive(Debug, Serialize)]
pub(crate) struct ServiceView {
    pub name: String,
    pub file: String,
    pub config: Option<String>,
    /// Installed with `--live --i-understand`: real money.
    pub live: bool,
    /// What the manager says; `None` with `state_error`.
    pub state: Option<Supervised>,
    pub state_error: Option<String>,
    /// The kill-switch marker's text when it exists: starts refused.
    pub kill_switch: Option<String>,
    /// Where the marker is (or would be), under the service's directory.
    pub kill_marker: Option<String>,
    /// Why the config couldn't be read (marker and bot link unknown then).
    pub config_error: Option<String>,
    /// The `bots.json` entry this service is (by name, config `name`, or
    /// its `[api] listen` address).
    pub bot: Option<String>,
    pub action: Option<ActionView>,
}

/// What the service's own config tells: its kill-switch marker and API
/// address. Loaded like `run` would (its `BOT_*` overrides are the
/// console's environment, not the service's env file).
struct FromConfig {
    marker: PathBuf,
    name: Option<String>,
    api: Option<std::net::SocketAddr>,
}

fn from_config(svc: &Installed) -> Result<FromConfig, String> {
    let path = svc.config().ok_or("no --config in the service's command")?;
    let cfg = crate::config::Config::load(Some(&path)).map_err(|e| format!("{e:#}"))?;
    Ok(FromConfig {
        marker: svc.workdir.join(crate::preflight::kill_marker(&cfg)),
        name: cfg.name.clone(),
        api: cfg.api.enabled.then_some(cfg.api.listen),
    })
}

/// The bot-list entry that is this service: same name (with or without
/// `trade-bot-`), the config's `name`, or the API address its config
/// serves on (a loopback address matches any loopback host).
fn linked_bot(svc: &Installed, cfg: Option<&FromConfig>, list: &[BotEntry]) -> Option<String> {
    let short = svc.name.strip_prefix("trade-bot-").unwrap_or(&svc.name);
    let by_name = list.iter().find(|b| {
        b.name == svc.name
            || b.name == short
            || cfg.and_then(|c| c.name.as_deref()) == Some(b.name.as_str())
    });
    let by_url = || {
        let api = cfg?.api?;
        list.iter().find(|b| {
            let Ok(url) = reqwest::Url::parse(&b.url) else {
                return false;
            };
            let port = url.port_or_known_default() == Some(api.port());
            let host = url.host_str().unwrap_or_default();
            let host = match host.trim_matches(['[', ']']).parse::<std::net::IpAddr>() {
                Ok(ip) => ip == api.ip() || (ip.is_loopback() && api.ip().is_loopback()),
                Err(_) => host == "localhost" && api.ip().is_loopback(),
            };
            port && host
        })
    };
    by_name.or_else(by_url).map(|b| b.name.clone())
}

fn view(c: &Console, list: &[BotEntry]) -> ServicesView {
    let s = &c.services;
    let actions = s.actions().clone();
    let services = s
        .installed()
        .into_iter()
        .map(|svc| {
            let (state, state_error) = match service::query(s.manager, s.runner.as_ref(), &svc.name)
            {
                Ok(st) => (Some(st), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            };
            let cfg = from_config(&svc);
            let (kill_switch, kill_marker, config_error) = match &cfg {
                Ok(f) => (
                    std::fs::read_to_string(&f.marker)
                        .ok()
                        .map(|t| t.trim().to_owned()),
                    Some(f.marker.display().to_string()),
                    None,
                ),
                Err(e) => (None, None, Some(e.clone())),
            };
            ServiceView {
                bot: linked_bot(&svc, cfg.as_ref().ok(), list),
                file: svc.file.display().to_string(),
                config: svc.config().map(|p| p.display().to_string()),
                live: svc.live(),
                state,
                state_error,
                kill_switch,
                kill_marker,
                config_error,
                action: actions.get(&svc.name).cloned(),
                name: svc.name,
            }
        })
        .collect();
    ServicesView {
        manager: s.manager,
        services,
    }
}

/// `GET /api/services`: every installed service and its state.
pub(crate) async fn overview(State(c): State<Console>) -> Result<Json<ServicesView>, Failure> {
    let list = read_list(&c.data_dir).unwrap_or_default();
    tokio::task::spawn_blocking(move || view(&c, &list))
        .await
        .map(Json)
        .map_err(|e| Failure(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

/// `POST /api/services/{name}` body.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ActionRequest {
    pub action: Action,
    /// The service's name, typed on the page: needed to start or restart a
    /// live service.
    #[serde(default)]
    pub confirm: Option<String>,
}

/// Why `req` may not run on `svc` now (kill switch, live without its
/// name typed); `None` = go.
fn refusal(svc: &Installed, req: &ActionRequest) -> Option<Failure> {
    if req.action == Action::Stop {
        return None;
    }
    if let Ok(f) = from_config(svc)
        && let Ok(text) = std::fs::read_to_string(&f.marker)
    {
        return Some(Failure(
            StatusCode::CONFLICT,
            format!(
                "{}: the kill switch is set ({}). Review it, then clear it: run the bot once by \
                 hand with --clear-kill-switch, or delete {}; then start it here",
                svc.name,
                text.trim(),
                f.marker.display()
            ),
        ));
    }
    if svc.live() && req.confirm.as_deref() != Some(svc.name.as_str()) {
        return Some(bad(format!(
            "{} trades real money: type its name ({}) to confirm",
            svc.name, svc.name
        )));
    }
    None
}

/// `POST /api/services/{name}`: start, stop or restart one installed
/// service. Answers once the action is under way (`202`); the page follows
/// its state and the action's outcome in `/api/services`.
pub(crate) async fn act(
    State(c): State<Console>,
    UrlPath(name): UrlPath<String>,
    Json(req): Json<ActionRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), Failure> {
    let s = c.services.clone();
    if s.manager == Manager::Unsupported {
        return Err(bad("services are not supported on this platform"));
    }
    let installed = {
        let s = s.clone();
        tokio::task::spawn_blocking(move || s.installed())
            .await
            .map_err(|e| Failure(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    };
    let Some(svc) = installed.into_iter().find(|i| i.name == name) else {
        return Err(Failure(
            StatusCode::NOT_FOUND,
            format!("no service {name:?} installed by trade-bot service"),
        ));
    };
    if let Some(f) = refusal(&svc, &req) {
        return Err(f);
    }
    {
        let mut actions = s.actions();
        if actions.get(&name).is_some_and(|a| a.running) {
            return Err(Failure(
                StatusCode::CONFLICT,
                format!("{name}: an action is already running"),
            ));
        }
        actions.insert(
            name.clone(),
            ActionView {
                action: req.action,
                running: true,
                error: None,
            },
        );
    }
    let action = req.action;
    tokio::task::spawn_blocking(move || {
        let res = service::act(s.manager, s.runner.as_ref(), &svc, action);
        s.actions().insert(
            name,
            ActionView {
                action,
                running: false,
                error: res.err().map(|e| format!("{e:#}")),
            },
        );
    });
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({ "action": action })),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::fake::{FakeRunner, ok};

    /// A temp `$HOME` with one systemd unit `trade-bot-<name>` running
    /// `config` (written there too) from `workdir` = that home.
    fn home_with(tag: &str, config: &str, live: bool) -> PathBuf {
        let home =
            std::env::temp_dir().join(format!("tb-console-svc-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let units = home.join(".config/systemd/user");
        std::fs::create_dir_all(&units).unwrap();
        let cfg = home.join("bot.toml");
        std::fs::write(&cfg, config).unwrap();
        let flags = if live {
            "\"--live\" \"--i-understand\""
        } else {
            "\"--paper\""
        };
        std::fs::write(
            units.join(format!("trade-bot-{tag}.service")),
            format!(
                "[Unit]\nDescription=trade-bot (trade-bot-{tag})\n[Service]\n\
                 WorkingDirectory=\"{}\"\nExecStart=\"/bin/trade-bot\" \"run\" {flags} \"--config\" \"{}\"\n",
                home.display(),
                cfg.display()
            ),
        )
        .unwrap();
        home
    }

    const PAPER: &str = r#"
whitelist = ["BTCUSDT"]
name = "trend"
[exchange]
network = "testnet"
interval = "1h"
[strategy]
name = "buy_and_hold"
[strategy.params]
coin = "BTCUSDT"
quote_amount = "100"
fee = "0.001"
slippage_bps = "5"
[api]
enabled = true
listen = "127.0.0.1:9301"
"#;

    fn console(home: &std::path::Path, runner: Arc<FakeRunner>) -> Console {
        let mut c = super::super::tests::console_at_data(&home.join("data"));
        c.services = Arc::new(Services::new(
            Manager::Systemd,
            Some(home.to_owned()),
            runner,
        ));
        c
    }

    async fn wait_idle(c: &Console, name: &str) -> ActionView {
        for _ in 0..200 {
            if let Some(a) = c.services.actions().get(name).filter(|a| !a.running) {
                return a.clone();
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("action on {name} never ended");
    }

    fn req(action: Action, confirm: Option<&str>) -> Json<ActionRequest> {
        Json(ActionRequest {
            action,
            confirm: confirm.map(str::to_owned),
        })
    }

    /// The list shows the manager's state, the bot-list entry it is (by
    /// config `name`), and the kill marker under the service's directory;
    /// a start is then refused with how to clear it, a stop still runs.
    #[tokio::test]
    async fn a_service_is_listed_and_a_set_kill_switch_refuses_its_start() {
        let home = home_with("demo", PAPER, false);
        let runner = Arc::new(FakeRunner::new(|_, a| {
            if a.iter().any(|x| x == "show") {
                ok(
                    "LoadState=loaded\nActiveState=failed\nSubState=failed\nMainPID=0\nExecMainCode=1\nExecMainStatus=3\n",
                )
            } else {
                ok("")
            }
        }));
        let c = console(&home, runner.clone());
        std::fs::create_dir_all(home.join("data")).unwrap();
        std::fs::write(
            home.join("data/bots.json"),
            r#"[{"name":"trend","url":"http://127.0.0.1:9999"}]"#,
        )
        .unwrap();
        let marker = home.join("data/kill-switch/binance-testnet-trend.txt");
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        std::fs::write(&marker, "2026-12-26 09:00 UTC: drawdown 20% reached\n").unwrap();

        let Json(v) = overview(State(c.clone())).await.unwrap();
        assert_eq!(v.manager, Manager::Systemd);
        let s = &v.services[0];
        assert_eq!(s.name, "trade-bot-demo");
        assert!(!s.live);
        assert_eq!(s.config_error, None);
        assert_eq!(s.bot.as_deref(), Some("trend"));
        assert_eq!(s.state.as_ref().unwrap().last_exit, Some(3));
        assert_eq!(
            s.kill_switch.as_deref(),
            Some("2026-12-26 09:00 UTC: drawdown 20% reached")
        );
        assert_eq!(s.kill_marker.as_deref(), Some(marker.to_str().unwrap()));

        let err = act(
            State(c.clone()),
            UrlPath("trade-bot-demo".into()),
            req(Action::Start, None),
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, StatusCode::CONFLICT);
        assert!(err.1.contains("--clear-kill-switch"), "{}", err.1);
        assert!(!runner.calls().iter().any(|c| c.contains(" start ")));

        let (code, _) = act(
            State(c.clone()),
            UrlPath("trade-bot-demo".into()),
            req(Action::Stop, None),
        )
        .await
        .unwrap();
        assert_eq!(code, StatusCode::ACCEPTED);
        assert_eq!(wait_idle(&c, "trade-bot-demo").await.error, None);
        assert!(
            runner
                .calls()
                .contains(&"systemctl --user stop --no-block trade-bot-demo".to_owned())
        );
        std::fs::remove_dir_all(&home).unwrap();
    }

    /// A live service starts only with its name typed; an unknown name is
    /// refused before any command; a second action waits for the first.
    #[tokio::test]
    async fn a_live_service_needs_its_name_typed_and_names_are_checked() {
        let home = home_with("live", PAPER, true);
        let gate = Arc::new(std::sync::Barrier::new(2));
        let held = gate.clone();
        let runner = Arc::new(FakeRunner::new(move |_, a| {
            if a.iter().any(|x| x == "restart") {
                held.wait();
            }
            ok("")
        }));
        let c = console(&home, runner.clone());
        let name = "trade-bot-live";

        let err = act(
            State(c.clone()),
            UrlPath(name.into()),
            req(Action::Start, None),
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        assert!(err.1.contains("real money"), "{}", err.1);
        let err = act(
            State(c.clone()),
            UrlPath(name.into()),
            req(Action::Restart, Some("trade-bot")),
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, StatusCode::BAD_REQUEST);

        let err = act(
            State(c.clone()),
            UrlPath("sshd".into()),
            req(Action::Stop, None),
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, StatusCode::NOT_FOUND);
        assert!(runner.calls().is_empty(), "{:?}", runner.calls());

        let (code, _) = act(
            State(c.clone()),
            UrlPath(name.into()),
            req(Action::Restart, Some(name)),
        )
        .await
        .unwrap();
        assert_eq!(code, StatusCode::ACCEPTED);
        // The restart is held inside the runner: a second action is refused.
        let err = act(
            State(c.clone()),
            UrlPath(name.into()),
            req(Action::Stop, None),
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, StatusCode::CONFLICT);
        gate.wait();
        assert_eq!(wait_idle(&c, name).await.action, Action::Restart);
        assert!(
            runner
                .calls()
                .contains(&format!("systemctl --user restart --no-block {name}"))
        );
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_service_links_to_its_bot_by_name_or_api_address() {
        let svc = Installed {
            name: "trade-bot-grid".into(),
            file: PathBuf::new(),
            workdir: PathBuf::new(),
            args: vec![],
        };
        let entry = |name: &str, url: &str| BotEntry {
            name: name.into(),
            url: url.into(),
            token_env: None,
        };
        let cfg = FromConfig {
            marker: PathBuf::new(),
            name: None,
            api: Some("127.0.0.1:9301".parse().unwrap()),
        };
        assert_eq!(
            linked_bot(&svc, None, &[entry("grid", "http://127.0.0.1:1")]).as_deref(),
            Some("grid")
        );
        assert_eq!(
            linked_bot(&svc, Some(&cfg), &[entry("x", "http://localhost:9301")]).as_deref(),
            Some("x")
        );
        assert_eq!(
            linked_bot(&svc, Some(&cfg), &[entry("x", "http://127.0.0.1:9302")]),
            None
        );
        assert_eq!(
            linked_bot(&svc, Some(&cfg), &[entry("x", "http://10.0.0.5:9301")]),
            None
        );
    }

    /// Other platforms: an empty list and every action refused.
    #[tokio::test]
    async fn unsupported_platforms_list_nothing_and_refuse_actions() {
        let runner = Arc::new(FakeRunner::new(|_, _| ok("")));
        let dir = std::env::temp_dir();
        let mut c = super::super::tests::console_at_data(&dir);
        c.services = Arc::new(Services::new(
            Manager::Unsupported,
            Some(dir),
            runner.clone(),
        ));
        let Json(v) = overview(State(c.clone())).await.unwrap();
        assert_eq!((v.manager, v.services.len()), (Manager::Unsupported, 0));
        let err = act(State(c), UrlPath("x".into()), req(Action::Stop, None))
            .await
            .unwrap_err();
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        assert!(runner.calls().is_empty());
    }
}
