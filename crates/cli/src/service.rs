//! `trade-bot service install | remove | status`: run one config as a
//! service the operating system starts and restarts.
//!
//! The service files are the templates in `deploy/service/` (embedded, so
//! a release binary carries them), filled in for one config: a systemd
//! user unit on Linux, a launchd agent on macOS. Both run as the user, not
//! root (the user's keys, repo and data). Restarted after a failure, not
//! after a clean exit; exit code 3 (the kill switch tripped, see
//! [`crate::NEEDS_A_PERSON`]) is not restarted by systemd, and is retried
//! and refused once a minute by launchd, which can't tell exit codes apart.
//!
//! Keys stay out of the service file (invariant 6): `--env-file` names a
//! file only the user can read, loaded into the environment at start; the
//! bot still reads its keys from the environment alone. Real money stays
//! behind the three locks (invariant 7): a config with `mode = "live"` or
//! `network = "live"` is installed only with `--live --i-understand` typed
//! on the install command, and the service then runs with them; anything
//! else runs `--paper`. Windows: not supported (use the container).

use anyhow::{Context, bail};
use std::path::{Path, PathBuf};

const SYSTEMD: &str = include_str!("../../../deploy/service/trade-bot.service");
const LAUNCHD: &str = include_str!("../../../deploy/service/trade-bot.plist");

#[derive(clap::Subcommand)]
pub(crate) enum ServiceCommand {
    /// Write the service file for a config and start it.
    Install(InstallArgs),
    /// Stop the service and delete its file.
    Remove(NameArgs),
    /// Show the service's state: running / stopped / failed, pid, since,
    /// last exit code (3: the kill switch).
    Status(NameArgs),
}

#[derive(clap::Args)]
pub(crate) struct InstallArgs {
    /// The run's config file.
    #[arg(long)]
    config: PathBuf,
    /// File with the keys (`ETORO_PRIVATE_KEY=...` lines), readable only by
    /// you (chmod 600). Never put keys in the config or the service file.
    #[arg(long)]
    env_file: PathBuf,
    /// Service name; default `trade-bot-<config file stem>`.
    #[arg(long)]
    name: Option<String>,
    /// The binary to run; default this one. Use an installed or release
    /// binary: `cargo clean` deletes the ones under `target/`.
    #[arg(long)]
    bin: Option<PathBuf>,
    /// Real money (the config must say `mode = "live"` and
    /// `network = "live"`); needs `--i-understand` too.
    #[arg(long)]
    live: bool,
    #[arg(long, requires = "live")]
    i_understand: bool,
    /// Print the service file instead of installing it.
    #[arg(long)]
    dry_run: bool,
}

#[derive(clap::Args)]
pub(crate) struct NameArgs {
    /// The service name given at install (default `trade-bot-<config
    /// stem>`).
    name: String,
}

/// What a service file is filled in with.
#[derive(Debug, PartialEq, Eq)]
struct Spec {
    name: String,
    workdir: PathBuf,
    env_file: PathBuf,
    /// The bot's command line: binary, `run`, flags.
    args: Vec<String>,
    log: PathBuf,
}

pub(crate) fn run(cmd: ServiceCommand) -> anyhow::Result<()> {
    if !cfg!(unix) {
        bail!(
            "services are supported on Linux (systemd) and macOS (launchd); on Windows run the container"
        );
    }
    match cmd {
        ServiceCommand::Install(a) => install(a),
        ServiceCommand::Remove(a) => remove(&a.name),
        ServiceCommand::Status(a) => status(&a.name),
    }
}

/// `trade-bot-<stem>`, reduced to letters, digits, `-` and `_`.
fn default_name(config: &Path) -> String {
    let stem = config
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("run")
        .trim_end_matches(".local");
    let clean: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    format!("trade-bot-{clean}")
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
}

/// Whether `cfg` would trade real money (either lock set in the config).
fn real_money(cfg: &crate::config::Config) -> bool {
    cfg.mode == crate::config::Mode::Live
        || cfg.exchange.network == exchange::binance::Network::Live
}

/// The run flags: `--paper`, or `--live --i-understand` when the config is
/// live (`real`) and the installer typed both; refused otherwise.
fn run_flags(real: bool, live: bool, i_understand: bool) -> anyhow::Result<Vec<String>> {
    match (real, live, i_understand) {
        (false, false, _) => Ok(vec!["--paper".into()]),
        (true, true, true) => Ok(vec!["--live".into(), "--i-understand".into()]),
        (true, _, _) => bail!(
            "this config trades real money (mode or network \"live\"): install it only with \
             --live --i-understand, typed here; the service will then trade live at every start"
        ),
        (false, true, _) => {
            bail!("--live with a paper config: drop --live, or make the config live")
        }
    }
}

/// Refuses a missing env file, and on unix one others can read: it holds
/// keys. Windows has no mode bits to read (ACLs decide), so there the file
/// only has to exist, and a note says permissions went unchecked; `config
/// check --env-file` and `audit --env-file` work there, only `service` is
/// unix-only.
pub(crate) fn check_env_file(path: &Path) -> anyhow::Result<()> {
    let meta = std::fs::metadata(path).with_context(|| {
        format!(
            "env file {}: create it with your keys, chmod 600",
            path.display()
        )
    })?;
    if !meta.is_file() {
        bail!("env file {} is not a file", path.display());
    }
    check_private(path, &meta)
}

#[cfg(unix)]
fn check_private(path: &Path, meta: &std::fs::Metadata) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = meta.permissions().mode();
    if mode & 0o077 != 0 {
        bail!(
            "env file {} is readable by others (mode {:o}); it holds keys: chmod 600 {}",
            path.display(),
            mode & 0o777,
            path.display()
        );
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_private(path: &Path, _: &std::fs::Metadata) -> anyhow::Result<()> {
    eprintln!(
        "note: env file {}: permissions not checked on this platform; keep it readable by \
         you only (it holds keys)",
        path.display()
    );
    Ok(())
}

fn install(a: InstallArgs) -> anyhow::Result<()> {
    let config = std::fs::canonicalize(&a.config)
        .with_context(|| format!("config {}", a.config.display()))?;
    // Loads and validates it, as a run would at start.
    let cfg = crate::config::Config::load(Some(&config))?;
    let flags = run_flags(real_money(&cfg), a.live, a.i_understand)?;
    let env_file = std::fs::canonicalize(&a.env_file).with_context(|| {
        format!(
            "env file {}: create it with your keys, chmod 600",
            a.env_file.display()
        )
    })?;
    check_env_file(&env_file)?;
    let name = a.name.unwrap_or_else(|| default_name(&config));
    if !valid_name(&name) {
        bail!("service name {name:?}: letters, digits, '-', '_' and '.' only (at most 64)");
    }
    let bin = match a.bin {
        Some(b) => std::fs::canonicalize(&b).with_context(|| format!("binary {}", b.display()))?,
        None => std::env::current_exe().context("finding this binary")?,
    };
    if bin.components().any(|c| c.as_os_str() == "target") {
        eprintln!(
            "warning: {} is a build output: `cargo clean` deletes it and the service stops \
             starting; prefer a release binary (--bin)",
            bin.display()
        );
    }
    let workdir = std::env::current_dir().context("working directory")?;
    let mut args = vec![bin.display().to_string(), "run".into()];
    args.extend(flags.iter().cloned());
    args.extend(["--config".into(), config.display().to_string()]);
    let spec = Spec {
        log: workdir.join("data/logs").join(format!("{name}.log")),
        name,
        workdir,
        env_file,
        args,
    };
    let (text, path) = if cfg!(target_os = "macos") {
        (
            render_launchd(&spec),
            home()?
                .join("Library/LaunchAgents")
                .join(format!("{}.plist", spec.name)),
        )
    } else {
        (
            render_systemd(&spec),
            home()?
                .join(".config/systemd/user")
                .join(format!("{}.service", spec.name)),
        )
    };
    if a.dry_run {
        println!("# would write {}\n{text}", path.display());
        return Ok(());
    }
    if flags.iter().any(|f| f == "--live") {
        eprintln!("LIVE: this service trades real money at every start, without asking again");
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::create_dir_all(spec.workdir.join("data/logs"))?;
    std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
    if cfg!(target_os = "macos") {
        let domain = format!("gui/{}", uid()?);
        // Replacing an older copy: unload it first (absent = fine).
        let _ = sh(
            "launchctl",
            &["bootout", &format!("{domain}/{}", spec.name)],
        );
        sh(
            "launchctl",
            &["bootstrap", &domain, &path.display().to_string()],
        )?;
        println!(
            "installed {} ({}): starts at login and after a failure; log {}",
            spec.name,
            path.display(),
            spec.log.display()
        );
    } else {
        sh("systemctl", &["--user", "daemon-reload"])?;
        sh("systemctl", &["--user", "enable", "--now", &spec.name])?;
        println!(
            "installed {} ({}): log with `journalctl --user -u {}`. To start at boot rather than \
             at login: loginctl enable-linger $USER",
            spec.name,
            path.display(),
            spec.name
        );
    }
    Ok(())
}

fn remove(name: &str) -> anyhow::Result<()> {
    if !valid_name(name) {
        bail!("not a service name: {name:?}");
    }
    if cfg!(target_os = "macos") {
        let path = home()?
            .join("Library/LaunchAgents")
            .join(format!("{name}.plist"));
        // bootout sends SIGTERM: the bot closes out before it exits.
        let _ = sh("launchctl", &["bootout", &format!("gui/{}/{name}", uid()?)]);
        remove_file(&path)?;
    } else {
        let path = home()?
            .join(".config/systemd/user")
            .join(format!("{name}.service"));
        let _ = sh("systemctl", &["--user", "disable", "--now", name]);
        remove_file(&path)?;
        sh("systemctl", &["--user", "daemon-reload"])?;
    }
    println!("removed {name}: stopped (open orders cancelled on the way out; positions stay)");
    Ok(())
}

fn status(name: &str) -> anyhow::Result<()> {
    if !valid_name(name) {
        bail!("not a service name: {name:?}");
    }
    let s = query(Manager::current(), &System, name)?;
    let state = serde_json::to_value(s.state)?;
    println!("{name}: {}", state.as_str().unwrap_or("?"));
    if let Some(pid) = s.pid {
        println!("{name}: pid {pid}");
    }
    if let Some(since) = &s.since {
        println!("{name}: since {since}");
    }
    if let Some(code) = s.last_exit {
        println!("{name}: last exit code {code}");
    }
    if let Some(d) = &s.detail {
        println!("{name}: {d}");
    }
    if Manager::current() == Manager::Systemd {
        println!("{name}: log with `journalctl --user -u {name}`");
    }
    Ok(())
}

fn remove_file(path: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            bail!("no service file at {}", path.display())
        }
        Err(e) => Err(e).with_context(|| format!("removing {}", path.display())),
    }
}

fn home() -> anyhow::Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .context("HOME is not set")
}

fn uid() -> anyhow::Result<String> {
    let out = std::process::Command::new("id").arg("-u").output()?;
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// Runs `cmd args`; an error carries its stderr.
fn sh(cmd: &str, args: &[&str]) -> anyhow::Result<()> {
    let out = std::process::Command::new(cmd)
        .args(args)
        .output()
        .with_context(|| format!("running {cmd}"))?;
    if !out.status.success() {
        bail!(
            "{cmd} {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// systemd quoting: each argument in double quotes, `"`, `\` and `%`
/// escaped (`%` is a specifier, `%%` a literal one).
fn systemd_arg(s: &str) -> String {
    let inner = s
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%");
    format!("\"{inner}\"")
}

fn render_systemd(s: &Spec) -> String {
    let exec: Vec<String> = s.args.iter().map(|a| systemd_arg(a)).collect();
    SYSTEMD
        .replace("{{NAME}}", &s.name)
        .replace(
            "{{WORKDIR}}",
            &systemd_arg(&s.workdir.display().to_string()),
        )
        .replace(
            "{{ENV_FILE}}",
            &systemd_arg(&s.env_file.display().to_string()),
        )
        .replace("{{EXEC}}", &exec.join(" "))
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn render_launchd(s: &Spec) -> String {
    let args: Vec<String> = s
        .args
        .iter()
        .map(|a| format!("    <string>{}</string>", xml(a)))
        .collect();
    LAUNCHD
        .replace("{{NAME}}", &xml(&s.name))
        .replace("{{WORKDIR}}", &xml(&s.workdir.display().to_string()))
        .replace("{{ENV_FILE}}", &xml(&s.env_file.display().to_string()))
        .replace("{{LOG}}", &xml(&s.log.display().to_string()))
        .replace("{{ARGS}}", &args.join("\n"))
}

// --- Reading back what `install` wrote, and driving it (the console's
// *My bots*: list, state, start / stop / restart).

/// The service manager of this machine, which decides where `install`
/// writes and which commands drive a service.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Manager {
    /// Linux: systemd user units in `~/.config/systemd/user`.
    Systemd,
    /// macOS: launchd agents in `~/Library/LaunchAgents`, domain `gui/<uid>`.
    Launchd,
    /// Anything else: no services (the container instead).
    Unsupported,
}

impl Manager {
    /// This machine's, as `install` picks it.
    pub(crate) fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::Launchd
        } else if cfg!(target_os = "linux") {
            Self::Systemd
        } else {
            Self::Unsupported
        }
    }

    /// The directory `install` writes service files to, and their suffix.
    fn files(self, home: &Path) -> Option<(PathBuf, &'static str)> {
        match self {
            Self::Systemd => Some((home.join(".config/systemd/user"), "service")),
            Self::Launchd => Some((home.join("Library/LaunchAgents"), "plist")),
            Self::Unsupported => None,
        }
    }
}

/// A service `install` wrote, read back from its file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Installed {
    /// The service name (systemd unit / launchd label = file stem).
    pub name: String,
    /// The service file.
    pub file: PathBuf,
    /// The bot's working directory (`data/` is under it).
    pub workdir: PathBuf,
    /// The bot's command line: binary, `run`, flags.
    pub args: Vec<String>,
}

impl Installed {
    /// Whether the service trades real money at start: `install` wrote
    /// `--live --i-understand` only for a live config typed with both.
    pub(crate) fn live(&self) -> bool {
        self.args.iter().any(|a| a == "--live")
    }

    /// The `--config` the service runs.
    pub(crate) fn config(&self) -> Option<PathBuf> {
        let i = self.args.iter().position(|a| a == "--config")?;
        self.args.get(i + 1).map(PathBuf::from)
    }
}

/// Every service `install` wrote for `manager` under `home`, by name.
/// Files that aren't ours (other agents and units in the same directory)
/// are skipped: ours are recognised by the template's shape and a `run`
/// command line. A missing directory = none.
pub(crate) fn installed(manager: Manager, home: &Path) -> Vec<Installed> {
    let Some((dir, suffix)) = manager.files(home) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out: Vec<Installed> = entries
        .filter_map(Result::ok)
        .filter_map(|e| {
            let file = e.path();
            if file.extension().and_then(|s| s.to_str()) != Some(suffix) {
                return None;
            }
            let name = file.file_stem()?.to_str()?.to_owned();
            if !valid_name(&name) {
                return None;
            }
            let text = std::fs::read_to_string(&file).ok()?;
            let (workdir, args) = match manager {
                Manager::Systemd => parse_systemd(&text)?,
                Manager::Launchd => parse_launchd(&text, &name)?,
                Manager::Unsupported => return None,
            };
            Some(Installed {
                name,
                file,
                workdir,
                args,
            })
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// The quoted arguments [`systemd_arg`] wrote, back as text; `None` when
/// the line isn't a sequence of them.
fn systemd_words(line: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut chars = line.trim().chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ' ' => continue,
            '"' => {}
            _ => return None,
        }
        let mut word = String::new();
        loop {
            match chars.next()? {
                '"' => break,
                '\\' => word.push(chars.next()?),
                '%' => {
                    if chars.next()? != '%' {
                        return None;
                    }
                    word.push('%');
                }
                c => word.push(c),
            }
        }
        out.push(word);
    }
    Some(out)
}

/// `(workdir, args)` of a unit [`render_systemd`] wrote; `None` for any
/// other unit.
fn parse_systemd(text: &str) -> Option<(PathBuf, Vec<String>)> {
    if !text
        .lines()
        .any(|l| l.starts_with("Description=trade-bot ("))
    {
        return None;
    }
    let value = |key: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
    };
    let workdir = systemd_words(value("WorkingDirectory")?)?;
    let args = systemd_words(value("ExecStart")?)?;
    let [workdir] = <[String; 1]>::try_from(workdir).ok()?;
    (args.get(1).map(String::as_str) == Some("run")).then(|| (PathBuf::from(workdir), args))
}

fn unxml(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
}

/// The `<string>` values after `<key>{key}</key>`: the one string, or
/// every string of the array that follows.
fn plist_strings(text: &str, key: &str) -> Option<Vec<String>> {
    let start = text.find(&format!("<key>{key}</key>"))? + key.len() + 11;
    let rest = text[start..].trim_start();
    let body = if let Some(array) = rest.strip_prefix("<array>") {
        &array[..array.find("</array>")?]
    } else {
        let end = rest.find("</string>")? + "</string>".len();
        &rest[..end]
    };
    let mut out = Vec::new();
    let mut s = body;
    while let Some(i) = s.find("<string>") {
        let after = &s[i + "<string>".len()..];
        let j = after.find("</string>")?;
        out.push(unxml(&after[..j]));
        s = &after[j..];
    }
    Some(out)
}

/// The shell line the launchd template loads the env file with.
const LAUNCHD_SHELL: &str = r#"set -a; . "$1"; set +a; shift; exec "$@""#;

/// `(workdir, args)` of an agent [`render_launchd`] wrote for `label`;
/// `None` for any other plist.
fn parse_launchd(text: &str, label: &str) -> Option<(PathBuf, Vec<String>)> {
    if plist_strings(text, "Label")?.first()? != label {
        return None;
    }
    let program = plist_strings(text, "ProgramArguments")?;
    // /bin/sh -c <shell line> sh <env file> <bot args...>
    if program.len() < 7 || program[0] != "/bin/sh" || program[2] != LAUNCHD_SHELL {
        return None;
    }
    let args = program[5..].to_vec();
    if args[1] != "run" {
        return None;
    }
    let workdir = plist_strings(text, "WorkingDirectory")?
        .into_iter()
        .next()?;
    Some((PathBuf::from(workdir), args))
}

/// What a command printed and whether it succeeded.
#[derive(Clone, Debug, Default)]
pub(crate) struct Output {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Runs a program with a fixed argument list (never through a shell). The
/// console's real one is [`System`]; tests pass a fake, so no test ever
/// starts or stops a real service.
pub(crate) trait Runner: Send + Sync {
    fn run(&self, program: &str, args: &[String]) -> std::io::Result<Output>;
}

/// Runs the real programs.
pub(crate) struct System;

impl Runner for System {
    fn run(&self, program: &str, args: &[String]) -> std::io::Result<Output> {
        let out = std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()?;
        Ok(Output {
            success: out.status.success(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}

/// Runs `program args`; failure carries its stderr.
fn call(r: &dyn Runner, program: &str, args: &[&str]) -> anyhow::Result<Output> {
    let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    let out = r
        .run(program, &args)
        .with_context(|| format!("running {program}"))?;
    if !out.success {
        bail!("{program} {}: {}", args.join(" "), out.stderr.trim());
    }
    Ok(out)
}

/// A service as its manager sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    Running,
    /// Starting, or waiting to be restarted after a failure.
    Starting,
    /// Closing out after SIGTERM.
    Stopping,
    /// Not running; ended cleanly or was stopped.
    Stopped,
    /// Not running after a non-zero exit (exit 3: kill switch).
    Failed,
    /// The manager doesn't have it loaded (launchd after `bootout`; at the
    /// next login it is loaded again).
    NotLoaded,
    /// A state this parser doesn't know; `detail` has the manager's word.
    Unknown,
}

/// What the manager says about one service.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct Supervised {
    pub state: State,
    pub pid: Option<u32>,
    /// When the running process started, as the manager words it (systemd)
    /// or computed from its elapsed time (launchd).
    pub since: Option<String>,
    /// The last exit code, when the process last exited (not killed).
    pub last_exit: Option<i32>,
    /// More words: the manager's own state name, a signal, exit 3's
    /// meaning.
    pub detail: Option<String>,
}

/// systemctl properties read for one unit.
const SYSTEMD_PROPS: &str =
    "LoadState,ActiveState,SubState,MainPID,ExecMainStartTimestamp,ExecMainCode,ExecMainStatus";

/// Reads one installed service's state from its manager.
pub(crate) fn query(m: Manager, r: &dyn Runner, name: &str) -> anyhow::Result<Supervised> {
    match m {
        Manager::Systemd => {
            let out = call(
                r,
                "systemctl",
                &["--user", "show", name, "--property", SYSTEMD_PROPS],
            )?;
            Ok(parse_systemctl_show(&out.stdout))
        }
        Manager::Launchd => {
            let target = format!("gui/{}/{name}", launchd_uid(r)?);
            let out = r
                .run("launchctl", &["print".into(), target])
                .context("running launchctl")?;
            if !out.success {
                // "Could not find service ... in domain": not loaded.
                return Ok(Supervised {
                    state: State::NotLoaded,
                    pid: None,
                    since: None,
                    last_exit: None,
                    detail: None,
                });
            }
            let mut s = parse_launchctl_print(&out.stdout);
            if let Some(pid) = s.pid {
                let ps = r.run(
                    "ps",
                    &["-o".into(), "etime=".into(), "-p".into(), pid.to_string()],
                );
                if let Some(secs) = ps
                    .ok()
                    .filter(|o| o.success)
                    .and_then(|o| parse_etime(&o.stdout))
                {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs());
                    let start = i64::try_from(now.saturating_sub(secs)).unwrap_or(0) * 1000;
                    s.since = Some(crate::date::format(bot_core::Timestamp::from_millis(start)));
                }
            }
            Ok(s)
        }
        Manager::Unsupported => bail!("services are not supported on this platform"),
    }
}

/// `systemctl show --property ...` output: `Key=Value` lines.
fn parse_systemctl_show(text: &str) -> Supervised {
    let props: std::collections::HashMap<&str, &str> = text
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim(), v.trim()))
        .collect();
    let get = |k: &str| props.get(k).copied().unwrap_or_default();
    let (active, sub) = (get("ActiveState"), get("SubState"));
    let state = if get("LoadState") == "not-found" {
        State::NotLoaded
    } else {
        match active {
            "active" | "reloading" => State::Running,
            "activating" => State::Starting,
            "deactivating" => State::Stopping,
            "inactive" => State::Stopped,
            "failed" => State::Failed,
            _ => State::Unknown,
        }
    };
    let pid = get("MainPID").parse::<u32>().ok().filter(|p| *p > 0);
    let status = get("ExecMainStatus").parse::<i32>().ok();
    // ExecMainCode: 1 = exited (status = exit code), 2 = killed, 3 = dumped
    // (status = signal); 0 = never ran.
    let (last_exit, signal) = match get("ExecMainCode") {
        "1" => (status, None),
        "2" | "3" => (None, status),
        _ => (None, None),
    };
    let start = get("ExecMainStartTimestamp");
    let since = (pid.is_some() && !start.is_empty() && start != "n/a").then(|| start.to_owned());
    let mut detail = vec![format!("{active}/{sub}")];
    if let Some(sig) = signal {
        detail.push(format!("killed by signal {sig}"));
    }
    if last_exit == Some(crate::NEEDS_A_PERSON) && state != State::Running {
        detail.push("exit 3: kill switch tripped or set".into());
    }
    Supervised {
        state,
        pid,
        since,
        last_exit,
        detail: Some(detail.join("; ")),
    }
}

/// `launchctl print gui/<uid>/<label>` output: only the service's own
/// fields (one tab deep: nested blocks hold `pid`s and `state`s of their
/// own) are read.
fn parse_launchctl_print(text: &str) -> Supervised {
    let mut fields = std::collections::HashMap::new();
    for line in text.lines() {
        let Some(rest) = line.strip_prefix('\t') else {
            continue;
        };
        if rest.starts_with('\t') {
            continue;
        }
        if let Some((k, v)) = rest.split_once(" = ") {
            fields.entry(k.trim()).or_insert(v.trim());
        }
    }
    let get = |k: &str| fields.get(k).copied();
    let leading_int = |v: &str| {
        let end = v
            .char_indices()
            .find(|&(i, c)| !(c.is_ascii_digit() || (i == 0 && c == '-')))
            .map_or(v.len(), |(i, _)| i);
        v[..end].parse::<i32>().ok()
    };
    let last_exit = get("last exit code").and_then(leading_int);
    let signal = get("last terminating signal");
    let pid = get("pid").and_then(|p| p.parse::<u32>().ok());
    let word = get("state").unwrap_or_default();
    let state = match word {
        "running" => State::Running,
        "not running" if last_exit.is_some_and(|c| c != 0) || signal.is_some() => State::Failed,
        "not running" => State::Stopped,
        "spawn scheduled" | "xpcproxy" => State::Starting,
        _ => State::Unknown,
    };
    let mut detail = vec![word.to_owned()];
    if let Some(sig) = signal {
        detail.push(format!("last signal: {sig}"));
    }
    if last_exit == Some(crate::NEEDS_A_PERSON) && state != State::Running {
        detail.push("exit 3: kill switch tripped or set".into());
    }
    Supervised {
        state,
        pid: pid.filter(|_| state == State::Running),
        since: None,
        last_exit,
        detail: Some(detail.join("; ")),
    }
}

/// `ps -o etime=`: `[[dd-]hh:]mm:ss` → seconds.
fn parse_etime(text: &str) -> Option<u64> {
    let t = text.trim();
    let (days, clock) = match t.split_once('-') {
        Some((d, c)) => (d.parse::<u64>().ok()?, c),
        None => (0, t),
    };
    let parts: Vec<u64> = clock
        .split(':')
        .map(|p| p.parse::<u64>().ok())
        .collect::<Option<_>>()?;
    let (h, m, s) = match parts.as_slice() {
        [m, s] => (0, *m, *s),
        [h, m, s] => (*h, *m, *s),
        _ => return None,
    };
    Some(((days * 24 + h) * 60 + m) * 60 + s)
}

/// The user id for launchd's `gui/<uid>` domain.
fn launchd_uid(r: &dyn Runner) -> anyhow::Result<String> {
    let uid = call(r, "id", &["-u"])?.stdout.trim().to_owned();
    if uid.is_empty() || !uid.bytes().all(|b| b.is_ascii_digit()) {
        bail!("id -u answered {uid:?}");
    }
    Ok(uid)
}

/// What the console may ask a service's manager to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Action {
    Start,
    Stop,
    Restart,
}

/// How long a launchd restart waits for the old process to close out
/// (the agent's `ExitTimeOut` is 120 s, then launchd kills it).
const LAUNCHD_STOP_WAIT: std::time::Duration = std::time::Duration::from_secs(130);

/// Asks `svc`'s manager to start, stop or restart it. Stopping always goes
/// through the manager, which sends SIGTERM (the bot closes out: cancels
/// its orders, records fills) and only after the file's timeout (120 s) a
/// kill; never a kill of its own.
///
/// systemd: `reset-failed` (a unit past its start limit refuses a start
/// otherwise), then `start | stop | restart --no-block` (queued: the page
/// follows the state). launchd: start = `kickstart` when loaded, else
/// `bootstrap` of the file; stop = `bootout` (unloads it until the next
/// login or start); restart = stop, wait until unloaded, bootstrap.
pub(crate) fn act(m: Manager, r: &dyn Runner, svc: &Installed, a: Action) -> anyhow::Result<()> {
    let name = svc.name.as_str();
    if !valid_name(name) {
        bail!("not a service name: {name:?}");
    }
    match m {
        Manager::Systemd => {
            if a != Action::Stop {
                let _ = call(r, "systemctl", &["--user", "reset-failed", name]);
            }
            let verb = match a {
                Action::Start => "start",
                Action::Stop => "stop",
                Action::Restart => "restart",
            };
            call(r, "systemctl", &["--user", verb, "--no-block", name])?;
        }
        Manager::Launchd => {
            let domain = format!("gui/{}", launchd_uid(r)?);
            let target = format!("{domain}/{name}");
            let file = svc.file.display().to_string();
            let loaded = |r: &dyn Runner| {
                r.run("launchctl", &["print".into(), target.clone()])
                    .is_ok_and(|o| o.success)
            };
            match a {
                Action::Start if loaded(r) => {
                    call(r, "launchctl", &["kickstart", &target])?;
                }
                Action::Start => {
                    call(r, "launchctl", &["bootstrap", &domain, &file])?;
                }
                Action::Stop => {
                    call(r, "launchctl", &["bootout", &target])?;
                }
                Action::Restart => {
                    if loaded(r) {
                        call(r, "launchctl", &["bootout", &target])?;
                        let until = std::time::Instant::now() + LAUNCHD_STOP_WAIT;
                        while loaded(r) {
                            if std::time::Instant::now() > until {
                                bail!("{name} still loaded {LAUNCHD_STOP_WAIT:?} after bootout");
                            }
                            std::thread::sleep(std::time::Duration::from_secs(1));
                        }
                    }
                    call(r, "launchctl", &["bootstrap", &domain, &file])?;
                }
            }
        }
        Manager::Unsupported => bail!("services are not supported on this platform"),
    }
    Ok(())
}

/// A [`Runner`] that runs nothing: answers from a closure, records every
/// call. Shared with the console's tests.
#[cfg(test)]
pub(crate) mod fake {
    use super::{Output, Runner};
    use std::sync::Mutex;

    type Answer = Box<dyn Fn(&str, &[String]) -> Output + Send + Sync>;

    pub(crate) struct FakeRunner {
        answer: Answer,
        pub calls: Mutex<Vec<String>>,
    }

    impl FakeRunner {
        pub(crate) fn new(
            answer: impl Fn(&str, &[String]) -> Output + Send + Sync + 'static,
        ) -> Self {
            Self {
                answer: Box::new(answer),
                calls: Mutex::new(Vec::new()),
            }
        }

        /// Every call so far, as `program arg arg`.
        pub(crate) fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Runner for FakeRunner {
        fn run(&self, program: &str, args: &[String]) -> std::io::Result<Output> {
            let mut line = vec![program.to_owned()];
            line.extend(args.iter().cloned());
            self.calls.lock().unwrap().push(line.join(" "));
            Ok((self.answer)(program, args))
        }
    }

    pub(crate) fn ok(stdout: &str) -> Output {
        Output {
            success: true,
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    pub(crate) fn fail(stderr: &str) -> Output {
        Output {
            success: false,
            stdout: String::new(),
            stderr: stderr.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> Spec {
        Spec {
            name: "trade-bot-etoro-demo".into(),
            workdir: "/home/me/trade bot".into(),
            env_file: "/home/me/.trade-bot.env".into(),
            args: vec![
                "/usr/local/bin/trade-bot".into(),
                "run".into(),
                "--paper".into(),
                "--config".into(),
                "/home/me/trade bot/config/50%.toml".into(),
            ],
            log: "/home/me/trade bot/data/logs/trade-bot-etoro-demo.log".into(),
        }
    }

    /// None of the placeholders the command fills is left.
    fn no_placeholders(text: &str) -> bool {
        [
            "{{NAME}}",
            "{{WORKDIR}}",
            "{{ENV_FILE}}",
            "{{EXEC}}",
            "{{ARGS}}",
            "{{LOG}}",
        ]
        .iter()
        .all(|p| !text.contains(p))
    }

    #[test]
    fn names_come_from_the_config_file() {
        assert_eq!(
            default_name(Path::new("/x/config/etoro-demo.local.toml")),
            "trade-bot-etoro-demo"
        );
        assert_eq!(default_name(Path::new("a b.toml")), "trade-bot-a-b");
        assert!(valid_name("trade-bot-x_1.2"));
        for bad in ["", "a/b", "../x", "a b", &"x".repeat(65)] {
            assert!(!valid_name(bad), "{bad:?}");
        }
    }

    /// Every placeholder is filled; paths with spaces are quoted and `%`
    /// doubled (a systemd specifier otherwise); the restart rules are in.
    #[test]
    fn the_systemd_unit_is_filled_in_and_quoted() {
        let u = render_systemd(&spec());
        assert!(no_placeholders(&u), "{u}");
        assert!(u.contains("WorkingDirectory=\"/home/me/trade bot\""));
        assert!(u.contains("EnvironmentFile=\"/home/me/.trade-bot.env\""));
        assert!(u.contains(
            "ExecStart=\"/usr/local/bin/trade-bot\" \"run\" \"--paper\" \"--config\" \
             \"/home/me/trade bot/config/50%%.toml\""
        ));
        assert!(u.contains("Restart=on-failure") && u.contains("RestartPreventExitStatus=3"));
        assert!(!u.contains("\nEnvironment="), "keys only via the env file");
    }

    /// One <string> per argument after the env file; XML escaped.
    #[test]
    fn the_launchd_agent_is_filled_in_and_escaped() {
        let mut s = spec();
        s.args[4] = "/a&b/<c>.toml".into();
        let p = render_launchd(&s);
        assert!(no_placeholders(&p), "{p}");
        assert!(p.contains("<string>trade-bot-etoro-demo</string>"));
        assert!(p.contains(
            "<string>/home/me/.trade-bot.env</string>\n    <string>/usr/local/bin/trade-bot</string>\n    <string>run</string>"
        ));
        assert!(p.contains("<string>/a&amp;b/&lt;c&gt;.toml</string>"));
        assert!(p.contains("<key>SuccessfulExit</key>"));
    }

    /// Every platform (Windows too, for `config check` / `audit
    /// --env-file`): a missing path or a directory is refused with what to
    /// do, never "not supported".
    #[test]
    fn a_missing_env_file_or_a_directory_is_refused_on_every_platform() {
        let missing = std::env::temp_dir().join(format!("tb-no-env-{}", std::process::id()));
        let err = check_env_file(&missing).unwrap_err().to_string();
        assert!(err.contains("create it with your keys"), "{err}");
        let err = check_env_file(&std::env::temp_dir())
            .unwrap_err()
            .to_string();
        assert!(err.contains("is not a file"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn an_env_file_others_can_read_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join(format!("tb-env-{}", std::process::id()));
        std::fs::write(&path, "ETORO_PRIVATE_KEY=x\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = check_env_file(&path).unwrap_err().to_string();
        assert!(err.contains("chmod 600"), "{err}");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(check_env_file(&path).is_ok());
        std::fs::remove_file(&path).unwrap();
    }

    /// Paper config → `--paper`. A live config needs both flags typed at
    /// install; `--live` on a paper config is refused too.
    #[test]
    fn real_money_needs_both_flags_at_install() {
        assert_eq!(run_flags(false, false, false).unwrap(), vec!["--paper"]);
        assert_eq!(
            run_flags(true, true, true).unwrap(),
            vec!["--live", "--i-understand"]
        );
        assert!(run_flags(true, false, false).is_err());
        assert!(run_flags(true, true, false).is_err());
        assert!(run_flags(false, true, true).is_err());
    }

    /// A temp dir as `$HOME`, removed by the caller.
    fn temp_home(tag: &str) -> PathBuf {
        let home = std::env::temp_dir().join(format!("tb-svc-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        home
    }

    /// What `install` wrote is read back to the same command line and
    /// working directory (spaces, `%`, XML characters included); other
    /// units / agents in the directory, and files of another suffix, are
    /// not listed.
    #[test]
    fn installed_services_are_read_back_from_their_files() {
        let mut s = spec();
        s.args[4] = "/home/me/trade bot/config/a&b<50%>.toml".into();
        for (m, render, dir, suffix) in [
            (
                Manager::Systemd,
                render_systemd as fn(&Spec) -> String,
                ".config/systemd/user",
                "service",
            ),
            (
                Manager::Launchd,
                render_launchd,
                "Library/LaunchAgents",
                "plist",
            ),
        ] {
            let home = temp_home(suffix);
            let dir = home.join(dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(format!("{}.{suffix}", s.name)), render(&s)).unwrap();
            std::fs::write(
                dir.join(format!("other.{suffix}")),
                "[Service]\nExecStart=/usr/bin/foo\n<key>Label</key><string>other</string>",
            )
            .unwrap();
            std::fs::write(dir.join(format!("{}.txt", s.name)), render(&s)).unwrap();
            let found = installed(m, &home);
            assert_eq!(found.len(), 1, "{m:?}: {found:?}");
            let svc = &found[0];
            assert_eq!(svc.name, "trade-bot-etoro-demo");
            assert_eq!(svc.workdir, PathBuf::from("/home/me/trade bot"));
            assert_eq!(svc.args, s.args, "{m:?}");
            assert_eq!(
                svc.config(),
                Some(PathBuf::from("/home/me/trade bot/config/a&b<50%>.toml"))
            );
            assert!(!svc.live());
            std::fs::remove_dir_all(&home).unwrap();
        }
        assert!(installed(Manager::Unsupported, Path::new("/")).is_empty());
        assert!(installed(Manager::Systemd, Path::new("/nonexistent-home")).is_empty());
    }

    #[test]
    fn a_live_service_is_one_installed_with_live() {
        let mut s = spec();
        s.args[2] = "--live".into();
        s.args.insert(3, "--i-understand".into());
        let (_, args) = parse_systemd(&render_systemd(&s)).unwrap();
        let svc = Installed {
            name: s.name.clone(),
            file: PathBuf::new(),
            workdir: PathBuf::new(),
            args,
        };
        assert!(svc.live());
    }

    /// Hand-written from systemctl(1) `show` (`Key=Value`, one per line,
    /// properties as asked) and systemd.exec(5) / org.freedesktop.systemd1(5)
    /// (`ExecMainCode` = CLD_* code: 1 exited, 2 killed): not captured from
    /// a machine (none here runs systemd).
    #[test]
    fn systemctl_show_is_read() {
        let running = "LoadState=loaded\nActiveState=active\nSubState=running\nMainPID=4242\n\
            ExecMainStartTimestamp=Sat 2026-12-26 09:00:01 UTC\nExecMainCode=0\nExecMainStatus=0\n";
        let s = parse_systemctl_show(running);
        assert_eq!(s.state, State::Running);
        assert_eq!(s.pid, Some(4242));
        assert_eq!(s.since.as_deref(), Some("Sat 2026-12-26 09:00:01 UTC"));
        assert_eq!(s.last_exit, None);

        let killed_switch = "LoadState=loaded\nActiveState=failed\nSubState=failed\nMainPID=0\n\
            ExecMainStartTimestamp=Sat 2026-12-26 09:00:01 UTC\nExecMainCode=1\nExecMainStatus=3\n";
        let s = parse_systemctl_show(killed_switch);
        assert_eq!(
            (s.state, s.pid, s.since.clone(), s.last_exit),
            (State::Failed, None, None, Some(3))
        );
        assert!(s.detail.unwrap().contains("kill switch"));

        let signalled = "LoadState=loaded\nActiveState=failed\nSubState=failed\nMainPID=0\n\
            ExecMainStartTimestamp=n/a\nExecMainCode=2\nExecMainStatus=9\n";
        let s = parse_systemctl_show(signalled);
        assert_eq!((s.state, s.last_exit), (State::Failed, None));
        assert!(s.detail.unwrap().contains("signal 9"));

        let stopped = "ActiveState=inactive\nSubState=dead\nLoadState=loaded\nMainPID=0\n\
            ExecMainStartTimestamp=\nExecMainCode=1\nExecMainStatus=0\n";
        assert_eq!(parse_systemctl_show(stopped).state, State::Stopped);
        assert_eq!(parse_systemctl_show(stopped).last_exit, Some(0));

        let restarting = "LoadState=loaded\nActiveState=activating\nSubState=auto-restart\n";
        assert_eq!(parse_systemctl_show(restarting).state, State::Starting);
        let closing =
            "LoadState=loaded\nActiveState=deactivating\nSubState=stop-sigterm\nMainPID=7\n";
        assert_eq!(parse_systemctl_show(closing).state, State::Stopping);
        let gone = "LoadState=not-found\nActiveState=inactive\nSubState=dead\n";
        assert_eq!(parse_systemctl_show(gone).state, State::NotLoaded);
    }

    /// `running` is trimmed from real `launchctl print gui/501/<label>`
    /// output on macOS 15 (Darwin 24.6), nested blocks kept (their `port`
    /// / `pid`-like lines must not count); the exit-3 sample is
    /// hand-written in the same shape (field names as seen on that
    /// machine: `state = not running`, `last exit code = ...`).
    #[test]
    fn launchctl_print_is_read() {
        let running = "gui/501/trade-bot-demo = {\n\tactive count = 1\n\tpath = /Users/me/Library/LaunchAgents/trade-bot-demo.plist\n\
            \ttype = LaunchAgent\n\tstate = running\n\n\tprogram = /bin/sh\n\targuments = {\n\t\t/bin/sh\n\t\t-c\n\t}\n\n\
            \tdomain = gui/501 [100002]\n\truns = 1\n\tpid = 2668\n\timmediate reason = launch job demand\n\
            \tlast exit code = (never exited)\n\n\tpid-local endpoints = {\n\t\t\"com.apple.tsm.portname\" = {\n\
            \t\t\tport = 0xc5103\n\t\t\tpid = 1\n\t\t}\n\t}\n\tjob state = running\n}\n";
        let s = parse_launchctl_print(running);
        assert_eq!(
            (s.state, s.pid, s.last_exit),
            (State::Running, Some(2668), None)
        );

        let tripped = "gui/501/trade-bot-demo = {\n\tstate = not running\n\truns = 4\n\
            \tlast exit code = 3\n\tjob state = exited\n}\n";
        let s = parse_launchctl_print(tripped);
        assert_eq!(
            (s.state, s.pid, s.last_exit),
            (State::Failed, None, Some(3))
        );
        assert!(s.detail.unwrap().contains("kill switch"));

        let clean = "x = {\n\tstate = not running\n\tlast exit code = 0\n}\n";
        assert_eq!(parse_launchctl_print(clean).state, State::Stopped);
        let never = "x = {\n\tstate = not running\n\tlast exit code = (never exited)\n}\n";
        assert_eq!(parse_launchctl_print(never).state, State::Stopped);
        let signalled = "x = {\n\tstate = not running\n\tlast terminating signal = Killed: 9\n}\n";
        assert_eq!(parse_launchctl_print(signalled).state, State::Failed);
        let code_with_words = "x = {\n\tstate = not running\n\tlast exit code = 78: EX_CONFIG\n}\n";
        assert_eq!(parse_launchctl_print(code_with_words).last_exit, Some(78));
    }

    /// Shapes as `ps -o etime=` printed them on macOS (`02-23:37:40`).
    #[test]
    fn ps_elapsed_time_is_read() {
        assert_eq!(
            parse_etime("02-23:37:40\n"),
            Some(2 * 86_400 + 23 * 3600 + 37 * 60 + 40)
        );
        assert_eq!(parse_etime("  01:02:03"), Some(3723));
        assert_eq!(parse_etime("05:09"), Some(309));
        assert_eq!(parse_etime(""), None);
        assert_eq!(parse_etime("ps: process id too large"), None);
    }

    fn svc() -> Installed {
        Installed {
            name: "trade-bot-demo".into(),
            file: "/home/me/Library/LaunchAgents/trade-bot-demo.plist".into(),
            workdir: "/home/me/bot".into(),
            args: spec().args,
        }
    }

    /// The exact commands per action; stop never sends a signal itself.
    #[test]
    fn systemd_actions_go_through_systemctl() {
        use fake::{FakeRunner, ok};
        for (a, verb) in [
            (Action::Start, "start"),
            (Action::Stop, "stop"),
            (Action::Restart, "restart"),
        ] {
            let r = FakeRunner::new(|_, _| ok(""));
            act(Manager::Systemd, &r, &svc(), a).unwrap();
            let mut want = vec![];
            if a != Action::Stop {
                want.push("systemctl --user reset-failed trade-bot-demo".to_owned());
            }
            want.push(format!("systemctl --user {verb} --no-block trade-bot-demo"));
            assert_eq!(r.calls(), want);
        }
        let r = FakeRunner::new(|_, a| {
            if a.iter().any(|x| x == "start") {
                fake::fail("Unit trade-bot-demo.service not found.")
            } else {
                ok("")
            }
        });
        let err = act(Manager::Systemd, &r, &svc(), Action::Start).unwrap_err();
        assert!(err.to_string().contains("not found"), "{err}");
    }

    /// launchd: start bootstraps an unloaded agent and kickstarts a loaded
    /// one; stop = bootout (SIGTERM, then the file's ExitTimeOut);
    /// restart waits for the old one to leave before bootstrapping.
    #[test]
    fn launchd_actions_go_through_launchctl() {
        use fake::{FakeRunner, fail, ok};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let answer = |loaded_prints: usize| {
            let prints = AtomicUsize::new(0);
            move |p: &str, a: &[String]| match (p, a.first().map(String::as_str)) {
                ("id", _) => ok("501\n"),
                ("launchctl", Some("print")) => {
                    if prints.fetch_add(1, Ordering::SeqCst) < loaded_prints {
                        ok("gui/501/trade-bot-demo = {\n\tstate = running\n}\n")
                    } else {
                        fail("Could not find service")
                    }
                }
                _ => ok(""),
            }
        };
        let target = "gui/501/trade-bot-demo";
        let file = "/home/me/Library/LaunchAgents/trade-bot-demo.plist";
        let run = |a: Action, loaded_prints: usize| {
            let r = FakeRunner::new(answer(loaded_prints));
            act(Manager::Launchd, &r, &svc(), a).unwrap();
            r.calls()
                .into_iter()
                .filter(|c| c != "id -u")
                .collect::<Vec<_>>()
        };
        assert_eq!(
            run(Action::Start, 0),
            vec![
                format!("launchctl print {target}"),
                format!("launchctl bootstrap gui/501 {file}")
            ]
        );
        assert_eq!(
            run(Action::Start, 1),
            vec![
                format!("launchctl print {target}"),
                format!("launchctl kickstart {target}")
            ]
        );
        assert_eq!(
            run(Action::Stop, 1),
            vec![format!("launchctl bootout {target}")]
        );
        assert_eq!(
            run(Action::Restart, 1),
            vec![
                format!("launchctl print {target}"),
                format!("launchctl bootout {target}"),
                format!("launchctl print {target}"),
                format!("launchctl bootstrap gui/501 {file}")
            ]
        );
    }

    /// State read through the fake: launchd's unloaded answer, and a
    /// running one with its start time from `ps`.
    #[test]
    fn state_is_queried_through_the_runner() {
        use fake::{FakeRunner, fail, ok};
        let r = FakeRunner::new(|p, _| match p {
            "id" => ok("501\n"),
            _ => fail("Could not find service"),
        });
        assert_eq!(
            query(Manager::Launchd, &r, "x").unwrap().state,
            State::NotLoaded
        );
        let r = FakeRunner::new(|p, _| match p {
            "id" => ok("501\n"),
            "ps" => ok("01:00\n"),
            _ => ok("x = {\n\tstate = running\n\tpid = 77\n}\n"),
        });
        let s = query(Manager::Launchd, &r, "x").unwrap();
        assert_eq!((s.state, s.pid), (State::Running, Some(77)));
        assert!(s.since.unwrap().ends_with("UTC"));
        assert!(r.calls().contains(&"ps -o etime= -p 77".to_owned()));
        let r = FakeRunner::new(|_, _| ok("LoadState=loaded\nActiveState=active\nMainPID=5\n"));
        assert_eq!(query(Manager::Systemd, &r, "x").unwrap().pid, Some(5));
        assert_eq!(
            r.calls(),
            vec![format!(
                "systemctl --user show x --property {SYSTEMD_PROPS}"
            )]
        );
    }
}
