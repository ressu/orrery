use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};
use clap::Parser;

use orrery::config::Config;
use orrery::server::{App, Paths};
use orrery::{agent_process, avahi, expand_home, history, job_queue, logfile, unix_socket, web};

#[derive(Parser)]
#[command(version = orrery_build::LONG_VERSION, about = "Experimental Moonraker-compatible API server for Klipper")]
struct Cli {
    /// The printer's data folder.
    #[arg(short = 'd', long = "data", env = "ORRERY_DATA_PATH", value_name = "data folder", global = true)]
    data_path: Option<PathBuf>,
    /// The config file. Defaults to config/orrery.toml in the data folder if present.
    #[arg(short = 'c', long = "config", env = "ORRERY_CONFIG", value_name = "orrery.toml", global = true)]
    orrery_config: Option<PathBuf>,
    /// The log file. The default is logs/orrery.log in the data folder.
    #[arg(short = 'l', long = "log", value_name = "log file")]
    log_file: Option<PathBuf>,
    /// The unix socket for local clients and agents. The default is comms/moonraker.sock in the
    /// data folder.
    #[arg(short = 'u', long = "socket", env = "ORRERY_SOCKET", value_name = "unix socket")]
    unix_socket: Option<PathBuf>,
    /// The database folder. The default is database in the data folder, or [database] database_path.
    #[arg(long = "database", env = "ORRERY_DATABASE_PATH", value_name = "database folder", global = true)]
    database_path: Option<PathBuf>,
    /// Log only to the terminal.
    #[arg(short = 'n', long = "no-log", conflicts_with = "log_file")]
    no_log_file: bool,
    /// Log more detail.
    #[arg(short = 'v', long)]
    verbose: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(clap::Subcommand)]
enum Command {
    /// List, show, rotate, create, or delete the API keys that orrery.toml declares, or change a
    /// key's role. orrery must be running: the command asks it over the unix socket.
    Key {
        #[command(subcommand)]
        action: KeyAction,
    },
    /// List, add, or delete local users, or set their passwords. Roles come from orrery.toml's
    /// [authorization.users]. orrery must be running: the command asks it over the unix socket.
    User {
        #[command(subcommand)]
        action: UserAction,
    },
    /// Check that this orrery can start with the config and the database, without starting it.
    /// An update runs it from the new version, before the new version takes effect.
    Preflight,
    /// Update orrery to its latest release. The running orrery does the update and restarts;
    /// when it doesn't answer, orrery-updater replaces the programs, and orrery runs them once
    /// it restarts.
    SelfUpdate {
        /// Install this release instead, such as 0.4.0 or v0.4.0. Works on development builds too.
        #[arg(long = "version", value_name = "version")]
        tag: Option<String>,
        /// Install the latest release even on a development build or when already installed.
        #[arg(long)]
        force: bool,
        /// The repository to take the release from, as owner/name. orrery-updater installs it.
        #[arg(long, value_name = "owner/name")]
        repo: Option<String>,
    },
    /// Put back the programs the last update replaced, from .previous/. The running orrery
    /// restarts with them; when it doesn't answer, they take effect once it restarts.
    Rollback,
    /// Run with sudo. Writes orrery.service, the orrery-admin group, and a polkit rule that lets
    /// orrery.service manage services, reboot, and shut down. Run it again after an upgrade.
    /// -d and --config go into the service; without them, the installed ones stay.
    Setup(SetupArgs),
    /// Edit a section in orrery.toml or upgrade it from moonraker.conf.
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
}

#[derive(clap::Subcommand)]
enum ConfigAction {
    /// Edit a single section in orrery.toml from stdin or a file (offline only).
    Edit {
        /// Section name to edit, such as "server" or "update_manager.crowsnest".
        #[arg(long, value_name = "section")]
        section: String,
        /// Read the section's TOML from this file instead of stdin.
        #[arg(long, value_name = "file")]
        file: Option<PathBuf>,
        /// Merge options into the existing section instead of replacing it.
        #[arg(long, conflicts_with = "replace")]
        merge: bool,
        /// Replace the existing section (default).
        #[arg(long, conflicts_with = "merge")]
        replace: bool,
    },
    /// Upgrade orrery.toml and convert supported moonraker.conf options into it.
    Upgrade {
        /// Show what would change without writing orrery.toml.
        #[arg(long)]
        dry_run: bool,
        /// Temporarily disable reading moonraker.conf and only read orrery.toml.
        #[arg(long)]
        no_moonraker: bool,
    },
}

#[derive(clap::Args)]
struct SetupArgs {
    /// Report what's in place, and change nothing. It works without sudo.
    #[arg(long, conflicts_with_all = ["remove", "disable_moonraker", "start", "migrate", "force", "alias_moonraker", "no_alias_moonraker", "log_cleanup", "no_log_cleanup", "klipper_plugin", "no_klipper_plugin"])]
    check: bool,
    /// Stop and disable orrery.service, then remove the unit, the polkit rule, and the group.
    #[arg(long, conflicts_with_all = ["strict", "disable_moonraker", "start", "migrate", "force", "alias_moonraker", "no_alias_moonraker", "log_cleanup", "no_log_cleanup", "klipper_plugin", "no_klipper_plugin"])]
    remove: bool,
    /// Let orrery manage only its allowed services: moonraker.asvc, Klipper's and orrery's own,
    /// and agents' units. Run setup again after adding one.
    #[arg(long)]
    strict: bool,
    /// Stop and disable moonraker.service.
    #[arg(long)]
    disable_moonraker: bool,
    /// Enable orrery.service and start it, or restart it if it runs.
    #[arg(long)]
    start: bool,
    /// Switch from Moonraker to orrery: --disable-moonraker, --start, and --force.
    #[arg(long)]
    migrate: bool,
    /// Make moonraker.service a name for orrery.service, so services that start or wait for
    /// Moonraker get orrery. It's the default with Moonraker compatibility; later runs keep
    /// the choice.
    #[arg(long, conflicts_with = "no_alias_moonraker")]
    alias_moonraker: bool,
    /// Leave moonraker.service to Moonraker, as when trying orrery beside it. Later runs keep
    /// the choice.
    #[arg(long)]
    no_alias_moonraker: bool,
    /// Remove files in the logs folder that nothing has touched for 14 days, whichever program
    /// wrote them. Later runs keep the choice.
    #[arg(long, conflicts_with = "no_log_cleanup")]
    log_cleanup: bool,
    /// Leave the logs folder as it is. Later runs keep the choice.
    #[arg(long)]
    no_log_cleanup: bool,
    /// Symlink klipper/orrery.py into Klipper's klippy/extras folder. Defaults to on when [lighting.*] is configured.
    #[arg(long, conflicts_with = "no_klipper_plugin")]
    klipper_plugin: bool,
    /// Do not link klipper/orrery.py into Klipper, and remove an existing link.
    #[arg(long)]
    no_klipper_plugin: bool,
    /// Stop and disable Moonraker, and move its own unit file aside to
    /// moonraker.service.orrery-saved, so moonraker.service can be a name for orrery.service.
    /// --remove puts it back.
    #[arg(long)]
    force: bool,
}

#[derive(clap::Subcommand)]
enum UserAction {
    /// List the users, with their roles from orrery.toml.
    List,
    /// Add a user. The command asks for the password.
    Add { name: String },
    /// Delete a user. Their sessions end at once.
    Delete { name: String },
    /// Set a user's password. Their sessions end at once.
    Password { name: String },
}

#[derive(clap::Subcommand)]
enum KeyAction {
    /// List the keys and their roles, without their secrets.
    List,
    /// Print a key, such as homeassistant, agent.spoolman, or moonraker.
    Show { name: String },
    /// Give a key a new secret, and print it. The old secret stops working at once.
    Rotate { name: String },
    /// Add a key to orrery.toml's [authorization.keys] under a role, and print its secret. It
    /// works at once.
    Create {
        name: String,
        /// The key's role.
        #[arg(long, value_parser = ["viewer", "operator", "admin"])]
        role: String,
    },
    /// Remove a key from orrery.toml's [authorization.keys], and delete its secret. It stops
    /// working at once.
    Delete { name: String },
    /// Move a key to another role in orrery.toml's [authorization.keys]. It keeps its secret, and
    /// has the new role at once.
    Role {
        name: String,
        #[arg(value_parser = ["viewer", "operator", "admin"])]
        role: String,
    },
}

fn resolve_paths(cli: &Cli) -> Result<Paths> {
    let data = expand_home(cli.data_path.as_deref().unwrap_or(Path::new("~/printer_data")))?;
    let (toml, _) = orrery_config_path(cli, &data)?;
    let config_file = orrery::config::moonraker_conf_path(&toml, &expand_home(Path::new("~"))?)?;
    let log_file = match &cli.log_file {
        _ if cli.no_log_file => None,
        Some(path) => Some(expand_home(path)?),
        None => Some(data.join("logs/orrery.log")),
    };
    let database = cli.database_path.as_deref().map(expand_home).transpose()?;
    Ok(Paths { data, config_file, log_file, database })
}

/// Logs to the terminal and, unless `-n` is given, to the log file. The returned guard flushes
/// the file when it's dropped. A log file that can't be opened becomes a warning.
/// How many lines may wait for the log file's writer.
const LOG_BUFFER_LINES: usize = 4096;

fn init_logging(cli: &Cli, paths: &Paths) -> (Option<tracing_appender::non_blocking::WorkerGuard>, Option<String>) {
    use tracing_subscriber::prelude::*;

    let level = if cli.verbose { "debug" } else { "info" };
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| level.into());
    let mut guard = None;
    let mut warning = None;
    let file_layer = paths.log_file.as_ref().and_then(|path| {
        let header = format!(
            "orrery {}\ndata path: {}\nconfig file: {}\nlog file: {}",
            orrery_build::LONG_VERSION,
            paths.data.display(),
            paths.config_file.display(),
            path.display()
        );
        let opened =
            path.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| logfile::LogFile::open(path, header));
        match opened {
            Ok(file) => {
                // tracing-appender's default buffer, 128,000 lines, takes 4 MB as soon as it's made.
                // Lines past the limit are dropped, not waited for.
                let (writer, g) = tracing_appender::non_blocking::NonBlockingBuilder::default()
                    .buffered_lines_limit(LOG_BUFFER_LINES)
                    .finish(file.share());
                guard = Some(g);
                Some(tracing_subscriber::fmt::layer().with_ansi(false).with_writer(writer))
            }
            Err(e) => {
                warning = Some(format!(
                    "Unable to create log file at '{}': {e}. Make sure orrery can write to the folder '{}'.",
                    path.display(),
                    path.parent().unwrap_or(Path::new("")).display()
                ));
                None
            }
        }
    });
    // The journal records when each line came, so lines that go there leave out the time.
    let journal = stdout_is_journal();
    tracing_subscriber::registry()
        .with(filter)
        .with((!journal).then(|| tracing_subscriber::fmt::layer().with_ansi(false)))
        .with(journal.then(|| tracing_subscriber::fmt::layer().event_format(JournalFormat)))
        .with(file_layer)
        .init();
    (guard, warning)
}

/// Lines for the journal, such as `<4>WARN orrery::web: …`. journald takes the `<4>` as the
/// line's priority and adds the time itself.
struct JournalFormat;

impl<S, N> tracing_subscriber::fmt::FormatEvent<S, N> for JournalFormat
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    N: for<'a> tracing_subscriber::fmt::FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &tracing_subscriber::fmt::FmtContext<'_, S, N>,
        mut writer: tracing_subscriber::fmt::format::Writer<'_>,
        event: &tracing::Event<'_>,
    ) -> std::fmt::Result {
        let meta = event.metadata();
        let priority = match *meta.level() {
            tracing::Level::ERROR => 3,
            tracing::Level::WARN => 4,
            tracing::Level::INFO => 6,
            _ => 7,
        };
        write!(writer, "<{priority}>{} {}: ", meta.level(), meta.target())?;
        ctx.field_format().format_fields(writer.by_ref(), event)?;
        writeln!(writer)
    }
}

/// Whether stdout goes to the systemd journal. systemd sets `JOURNAL_STREAM` to the device and
/// inode of that stream; a child process with other output inherits the variable too, so it's
/// compared with stdout.
fn stdout_is_journal() -> bool {
    let Some((dev, ino)) = std::env::var("JOURNAL_STREAM").ok().and_then(|s| {
        let (dev, ino) = s.split_once(':')?;
        Some((dev.parse::<u64>().ok()?, ino.parse::<u64>().ok()?))
    }) else {
        return false;
    };
    // The stat fields' types differ between targets.
    #[allow(clippy::unnecessary_cast)]
    rustix::fs::fstat(std::io::stdout()).is_ok_and(|st| st.st_dev as u64 == dev && st.st_ino as u64 == ino)
}

/// Where `orrery.toml` is, and whether it must exist.
fn orrery_config_path(cli: &Cli, data: &Path) -> Result<(PathBuf, bool)> {
    match &cli.orrery_config {
        Some(path) => Ok((expand_home(path)?, true)),
        None => Ok((data.join("config/orrery.toml"), false)),
    }
}

fn setup_command(cli: &Cli, args: &SetupArgs) -> ExitCode {
    let euid = rustix::process::geteuid();
    let exe = match std::env::current_exe().and_then(|e| e.canonicalize()) {
        Ok(exe) => exe,
        Err(e) => {
            eprintln!("orrery can't set up: it can't tell where its own binary is: {e}");
            return ExitCode::FAILURE;
        }
    };
    let options = orrery::setup::Options {
        check: args.check,
        remove: args.remove,
        strict: args.strict,
        disable_moonraker: args.disable_moonraker || args.migrate,
        start: args.start || args.migrate,
        alias: match (args.alias_moonraker, args.no_alias_moonraker) {
            (true, _) => Some(true),
            (_, true) => Some(false),
            _ => None,
        },
        log_cleanup: match (args.log_cleanup, args.no_log_cleanup) {
            (true, _) => Some(true),
            (_, true) => Some(false),
            _ => None,
        },
        klipper_plugin: match (args.klipper_plugin, args.no_klipper_plugin) {
            (true, _) => Some(true),
            (_, true) => Some(false),
            _ => None,
        },
        force: args.force || args.migrate,
        data_path: cli.data_path.clone(),
        orrery_config: cli.orrery_config.clone(),
        sudo_user: std::env::var("SUDO_USER").ok(),
        is_root: euid.is_root(),
        uid: euid.as_raw(),
        exe,
        cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
    };
    match orrery::setup::run(&options, Path::new("/"), &mut orrery::setup::System) {
        Ok(report) => {
            for line in &report.lines {
                println!("{line}");
            }
            if report.ok { ExitCode::SUCCESS } else { ExitCode::FAILURE }
        }
        Err(e) => {
            eprintln!("orrery can't set up: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// Runs orrery until it's stopped. Returns whether a client asked it to restart.
async fn run(
    paths: Paths,
    socket_path: PathBuf,
    toml: (PathBuf, bool),
    log_warning: Option<String>,
    verbose: bool,
) -> Result<bool> {
    for dir in [paths.data.clone(), paths.data.join("comms"), paths.logs_dir(), paths.gcodes_dir(), paths.config_dir()]
    {
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let mut config = Config::load_optional(&paths.config_file)?;
    let (toml_path, required) = toml;
    if required || toml_path.exists() {
        config.load_toml(&toml_path)?;
        tracing::info!("Read orrery's config from {}", toml_path.display());
    } else {
        config.set_missing_toml(&toml_path);
    }
    let section = config.section("server");
    let host = section.get_str("host", "0.0.0.0");
    let port = section.get_int("port", 7125)?;
    drop(section);
    tracing::info!("orrery {} starting, data folder {}", orrery_build::LONG_VERSION, paths.data.display());
    let app = App::new(config, paths)?;
    match app.config.sanitized_toml_string() {
        Ok(toml) => tracing::debug!("Parsed configuration:\n{toml}"),
        Err(e) => tracing::warn!("Could not format configuration for debug log: {e:#}"),
    }
    if let Some(warning) = log_warning {
        tracing::warn!("{warning}");
        app.add_warning(warning);
    }
    app.start();
    // Kept until orrery exits, which removes the socket file.
    let _socket = unix_socket::start(&app, &socket_path).await?;
    let agents = agent_process::start(&app, _socket.as_ref().map(|_| socket_path.as_path()), verbose);
    let addr = format!("{host}:{port}");
    let listener = tokio::net::TcpListener::bind(&addr).await.with_context(|| format!("listening on {addr}"))?;
    tracing::info!("Listening on {addr}");
    let service = web::router(app.clone()).into_make_service_with_connect_info::<std::net::SocketAddr>();
    let restart = Arc::new(AtomicBool::new(false));
    axum::serve(listener, service).with_graceful_shutdown(shutdown_signal(app.clone(), restart.clone())).await?;
    agents.stop().await;
    avahi::on_exit(&app).await;
    job_queue::on_exit(&app).await;
    history::on_exit(&app).await;
    Ok(restart.load(Ordering::Relaxed))
}

async fn shutdown_signal(app: Arc<App>, restart: Arc<AtomicBool>) {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
        _ = app.restart.notified() => restart.store(true, Ordering::Relaxed),
    }
    tracing::info!("Shutting down");
    let _ = app.shutdown.send(true);
}

/// Starts orrery's program again in this process, with the same arguments. It's started by
/// the name it was run with, not `/proc/self/exe`, so a binary copied over the old one runs.
fn restart() -> ExitCode {
    let mut args = std::env::args_os();
    let program = args.next().unwrap_or_else(|| "orrery".into());
    let e = std::process::Command::new(&program).args(args).exec();
    eprintln!("orrery can't restart: running {} failed: {e}", Path::new(&program).display());
    ExitCode::FAILURE
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Some(Command::Setup(args)) = &cli.command {
        return setup_command(&cli, args);
    }
    let paths = match resolve_paths(&cli) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("orrery can't start: {e:#}");
            return ExitCode::FAILURE;
        }
    };
    let socket_path = match &cli.unix_socket {
        Some(path) => expand_home(path),
        None => Ok(paths.data.join("comms/moonraker.sock")),
    };
    let toml = match orrery_config_path(&cli, &paths.data) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("orrery can't start: {e:#}");
            return ExitCode::FAILURE;
        }
    };
    let socket_path = match socket_path {
        Ok(p) => p,
        Err(e) => {
            eprintln!("orrery can't start: {e:#}");
            return ExitCode::FAILURE;
        }
    };
    match &cli.command {
        Some(Command::Key { action }) => return key_command(&socket_path, action),
        Some(Command::User { action }) => return user_command(&socket_path, action),
        Some(Command::Preflight) => {
            let report = orrery::preflight::run(&paths, (&toml.0, toml.1));
            for line in &report.lines {
                println!("{line}");
            }
            return if report.ok { ExitCode::SUCCESS } else { ExitCode::FAILURE };
        }
        Some(Command::SelfUpdate { tag, force, repo }) => {
            return self_update_command(&cli, &socket_path, false, tag.as_deref(), *force, repo.as_deref());
        }
        Some(Command::Rollback) => return self_update_command(&cli, &socket_path, true, None, false, None),
        Some(Command::Config { action }) => return config_command(&paths, &toml.0, action),
        Some(Command::Setup(_)) | None => {}
    }
    let (_log_guard, log_warning) = init_logging(&cli, &paths);
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("orrery can't start: {e}");
            return ExitCode::FAILURE;
        }
    };
    let result = runtime.block_on(run(paths, socket_path, toml, log_warning, cli.verbose));
    // Ends the tasks that are left, and writes out the log, before a restart replaces the
    // process.
    drop(runtime);
    drop(_log_guard);
    match result {
        Ok(true) => restart(),
        Ok(false) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("orrery can't start: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// How long `orrery self-update` waits for the running orrery's update: a download on a slow
/// connection, and the preflight.
const SELF_UPDATE_LIMIT: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// `orrery self-update` and `orrery rollback`: asks the running orrery, which checks for a
/// print and restarts, or runs orrery-updater beside this program when orrery doesn't answer,
/// or has no update manager. `--force`, `--version`, and `--repo` always go to orrery-updater.
fn self_update_command(
    cli: &Cli,
    socket: &Path,
    rollback: bool,
    tag: Option<&str>,
    force: bool,
    repo: Option<&str>,
) -> ExitCode {
    let (method, application) =
        if rollback { ("machine.update.rollback", "rollback_orrery") } else { ("machine.update.upgrade", "orrery") };
    if !force && tag.is_none() && repo.is_none() {
        let (mut said, mut complete) = (Vec::<String>::new(), false);
        let watched = unix_socket::call_watching(
            socket,
            method,
            serde_json::json!({"name": "orrery"}),
            SELF_UPDATE_LIMIT,
            |event, params| {
                let message = &params[0];
                if event == "notify_update_response" && message["application"] == application {
                    let line = message["message"].as_str().unwrap_or_default().to_owned();
                    println!("{line}");
                    said.push(line);
                    complete |= message["complete"] == true;
                }
            },
        );
        match watched {
            // orrery restarts at the end, which may close the connection before the answer.
            Ok(unix_socket::Watched::Closed) if !complete => {
                eprintln!("orrery closed the connection before the update finished. Its log says why.");
                return ExitCode::FAILURE;
            }
            Ok(unix_socket::Watched::Answered(_) | unix_socket::Watched::Closed) => {
                if said.is_empty() {
                    println!("orrery {} is the latest release.", orrery_build::VERSION);
                }
                return ExitCode::SUCCESS;
            }
            // No update manager, so no method or no entry for orrery.
            Ok(unix_socket::Watched::Refused(404 | -32601, message)) => {
                println!("orrery has no update manager running ({message}), so orrery-updater does it without orrery.");
            }
            Ok(unix_socket::Watched::Refused(_, message)) => {
                // The update dialog's messages usually said it already.
                if !said.iter().any(|line| line.ends_with(&message)) {
                    eprintln!("{message}");
                }
                return ExitCode::FAILURE;
            }
            Err(e) => println!("orrery doesn't answer ({e:#}), so orrery-updater does it without orrery."),
        }
    }
    let dir = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)).unwrap_or_default();
    let updater = dir.join("orrery-updater");
    let mut command = std::process::Command::new(&updater);
    command.arg(if rollback { "rollback" } else { "self-update" });
    if let Some(tag) = tag {
        command.args(["--version", tag]);
    }
    if force {
        command.arg("--force");
    }
    if let Some(repo) = repo {
        command.args(["--repo", repo]);
    }
    command.arg("--");
    // orrery's own options, for the preflight, which runs in another folder.
    let cwd = std::env::current_dir().unwrap_or_default();
    for (flag, path) in [("-d", &cli.data_path), ("--config", &cli.orrery_config)] {
        if let Some(path) = path {
            let path = expand_home(path).unwrap_or_else(|_| path.clone());
            command.arg(flag).arg(cwd.join(path));
        }
    }
    let e = command.exec();
    eprintln!("orrery can't run {}: {e}", updater.display());
    ExitCode::FAILURE
}

/// `orrery key …`: one request to the running orrery, over the unix socket, where orrery's own
/// user is admin. A secret goes alone to stdout, so a script can take it; the rest goes to
/// stderr.
fn key_command(socket: &Path, action: &KeyAction) -> ExitCode {
    use serde_json::json;
    let (method, params) = match action {
        KeyAction::List => ("orrery.access.key.list", json!({})),
        KeyAction::Show { name } => ("orrery.access.key.get", json!({"name": name})),
        KeyAction::Rotate { name } => ("orrery.access.key.rotate", json!({"name": name})),
        KeyAction::Create { name, role } => ("orrery.access.key.create", json!({"name": name, "role": role})),
        KeyAction::Delete { name } => ("orrery.access.key.delete", json!({"name": name})),
        KeyAction::Role { name, role } => ("orrery.access.key.set_role", json!({"name": name, "role": role})),
    };
    match unix_socket::call(socket, method, params) {
        Ok(result) if matches!(action, KeyAction::List) => {
            let keys = result["keys"].as_array().cloned().unwrap_or_default();
            if keys.is_empty() {
                println!("No keys. Keys are listed by role in orrery.toml's [authorization.keys].");
                return ExitCode::SUCCESS;
            }
            let rows: Vec<Vec<String>> = keys
                .iter()
                .map(|k| {
                    let name = k["name"].as_str().unwrap_or_default();
                    let note = if name == "moonraker" {
                        "Moonraker's API key; [moonraker_compat] legacy_key_role = false turns it off"
                    } else {
                        ""
                    };
                    vec![name.to_owned(), k["role"].as_str().unwrap_or_default().to_owned(), note.to_owned()]
                })
                .collect();
            print_table(&["NAME", "ROLE", ""], &rows);
            ExitCode::SUCCESS
        }
        Ok(result) if matches!(action, KeyAction::Create { .. }) => {
            eprintln!(
                "Created the key {} ({}) in orrery.toml.",
                result["name"].as_str().unwrap_or_default(),
                result["role"].as_str().unwrap_or_default()
            );
            println!("{}", result["key"].as_str().unwrap_or_default());
            ExitCode::SUCCESS
        }
        Ok(result) if matches!(action, KeyAction::Delete { .. }) => {
            eprintln!(
                "Deleted the key {} ({}) from orrery.toml.",
                result["name"].as_str().unwrap_or_default(),
                result["role"].as_str().unwrap_or_default()
            );
            ExitCode::SUCCESS
        }
        Ok(result) if matches!(action, KeyAction::Role { .. }) => {
            let (name, role) =
                (result["name"].as_str().unwrap_or_default(), result["role"].as_str().unwrap_or_default());
            if result["changed"].as_bool() == Some(true) {
                let old = result["previous_role"].as_str().unwrap_or_default();
                eprintln!("The key {name} has the role {role} now, instead of {old}.");
            } else {
                eprintln!("The key {name} already has the role {role}.");
            }
            ExitCode::SUCCESS
        }
        Ok(result) => {
            println!("{}", result["key"].as_str().unwrap_or_default());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("orrery key: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// `orrery user add|delete|password`: one request to the running orrery, over the unix socket,
/// where orrery's own user is admin. A password is read from the terminal, never taken as an
/// argument, so it stays out of the shell's history.
fn user_command(socket: &Path, action: &UserAction) -> ExitCode {
    let result = (|| -> Result<String> {
        Ok(match action {
            UserAction::List => {
                let result = unix_socket::call(socket, "orrery.access.user.list", serde_json::json!({}))?;
                let users = result["users"].as_array().cloned().unwrap_or_default();
                if users.is_empty() {
                    return Ok("No users. Add one with: orrery user add <name>".to_owned());
                }
                let rows: Vec<Vec<String>> = users
                    .iter()
                    .map(|u| {
                        vec![
                            u["username"].as_str().unwrap_or_default().to_owned(),
                            u["source"].as_str().unwrap_or_default().to_owned(),
                            u["role"].as_str().unwrap_or("none: not in [authorization.users]").to_owned(),
                            u["created_on"].as_f64().map(date).unwrap_or_default(),
                            if u["has_tokens"].as_bool() == Some(true) { "yes" } else { "no" }.to_owned(),
                        ]
                    })
                    .collect();
                print_table(&["NAME", "SOURCE", "ROLE", "ADDED", "TOKENS"], &rows);
                return Ok(String::new());
            }
            UserAction::Add { name } => {
                let password = read_new_password()?;
                unix_socket::call(
                    socket,
                    "access.post_user",
                    serde_json::json!({"username": name, "password": password}),
                )?;
                format!("Added the user {name}. Their role comes from orrery.toml's [authorization.users].")
            }
            UserAction::Delete { name } => {
                unix_socket::call(socket, "access.delete_user", serde_json::json!({"username": name}))?;
                format!("Deleted the user {name}.")
            }
            UserAction::Password { name } => {
                let password = read_new_password()?;
                unix_socket::call(
                    socket,
                    "orrery.access.user.password",
                    serde_json::json!({"username": name, "password": password}),
                )?;
                format!("Set the password of {name}. Their other sessions have ended.")
            }
        })
    })();
    match result {
        Ok(message) => {
            if !message.is_empty() {
                println!("{message}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("orrery user: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// Asks for a new password twice, without showing it.
fn read_new_password() -> Result<String> {
    let first = read_hidden("Password: ")?;
    if first.is_empty() {
        anyhow::bail!("the password is empty");
    }
    if read_hidden("The same password again: ")? != first {
        anyhow::bail!("the two passwords differ");
    }
    Ok(first)
}

/// Reads a line from the terminal with echo off.
fn read_hidden(prompt: &str) -> Result<String> {
    use rustix::termios::{LocalModes, OptionalActions, tcgetattr, tcsetattr};
    use std::io::{BufRead, Write};
    let stdin = std::io::stdin();
    let old = tcgetattr(&stdin).map_err(|_| anyhow::anyhow!("the password has to be typed in a terminal"))?;
    let mut quiet = old.clone();
    quiet.local_modes.remove(LocalModes::ECHO);
    eprint!("{prompt}");
    std::io::stderr().flush()?;
    tcsetattr(&stdin, OptionalActions::Now, &quiet)?;
    let mut line = String::new();
    let read = stdin.lock().read_line(&mut line);
    tcsetattr(&stdin, OptionalActions::Now, &old)?;
    eprintln!();
    read?;
    Ok(line.trim_end_matches(['\n', '\r']).to_owned())
}

/// Prints rows in columns, under a header.
fn print_table(header: &[&str], rows: &[Vec<String>]) {
    let mut widths: Vec<usize> = header.iter().map(|h| h.len()).collect();
    for row in rows {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(cell.chars().count());
        }
    }
    let line = |cells: Vec<&str>| {
        let padded: Vec<String> = cells.iter().zip(&widths).map(|(c, w)| format!("{c:<w$}")).collect();
        println!("{}", padded.join("  ").trim_end());
    };
    line(header.to_vec());
    for row in rows {
        line(row.iter().map(String::as_str).collect());
    }
}

/// A Unix time as a date, `2026-11-21`, in UTC.
fn date(secs: f64) -> String {
    let (year, month, day) = logfile::civil_days((secs / 86400.0).floor() as i64);
    format!("{year}-{month:02}-{day:02}")
}

fn config_command(paths: &Paths, toml_path: &Path, action: &ConfigAction) -> ExitCode {
    match action {
        ConfigAction::Edit { section, file, merge, replace: _ } => {
            let input = match file {
                Some(path) => match std::fs::read_to_string(path) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("orrery can't read {}: {e}", path.display());
                        return ExitCode::FAILURE;
                    }
                },
                None => {
                    use std::io::Read;
                    let mut buf = String::new();
                    if let Err(e) = std::io::stdin().read_to_string(&mut buf) {
                        eprintln!("orrery can't read stdin: {e}");
                        return ExitCode::FAILURE;
                    }
                    buf
                }
            };
            match orrery::config_edit::edit_section_file(toml_path, section, &input, *merge) {
                Ok(true) => {
                    println!("Updated [{section}] in {}.", toml_path.display());
                    ExitCode::SUCCESS
                }
                Ok(false) => {
                    println!("[{section}] in {} is already up to date.", toml_path.display());
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("{e:#}");
                    ExitCode::FAILURE
                }
            }
        }
        ConfigAction::Upgrade { dry_run, no_moonraker } => {
            let moonraker_conf = (!no_moonraker).then_some(paths.config_file.as_path());
            match orrery::config_upgrade::run(toml_path, moonraker_conf, *dry_run) {
                Ok(report) => {
                    if report.changes.is_empty() {
                        println!("{} is already up to date.", toml_path.display());
                        return ExitCode::SUCCESS;
                    }
                    for line in &report.changes {
                        println!("{line}");
                    }
                    if *dry_run {
                        println!("\n--- {} (dry-run) ---\n{}", toml_path.display(), report.upgraded_toml);
                    } else if let Some(bak) = &report.backup_path {
                        println!("Saved backup to {}.", bak.display());
                        println!("Upgraded {}.", toml_path.display());
                    } else {
                        println!("Wrote {}.", toml_path.display());
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("{e:#}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn dates() {
        assert_eq!(super::date(0.0), "1970-01-01");
        assert_eq!(super::date(1_795_219_200.0), "2026-11-21");
        assert_eq!(super::date(951_782_400.0), "2000-02-29");
    }
}
