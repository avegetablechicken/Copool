//! Copool's command line: the account pools' sign-ins, imports, switches and
//! API proxies, run from a terminal instead of the panel.
//!
//! It works on the app's data directory, through the same `Application`.
//! While another process holds that directory (the app, or a command line
//! running a proxy), the command is forwarded to it (`ipc`) and runs there,
//! so that the app shows at once what it changed; otherwise the command line
//! opens the directory itself. The `copool` binary runs it, and so does the
//! app's own executable given one of its commands (`is_command`), which on
//! macOS reaches Copool's Keychain item as the app does.
use copool_core::{ApiProxyStatus, Application, Pool};
use std::{ffi::OsString, sync::Arc, time::Duration};

mod args;
mod commands;
mod ipc;
mod render;

use args::Command;
pub use commands::{Answer, Host};
use commands::{Io, Place};
pub use ipc::serve;

/// The words that start a command; anything else opens the app.
const COMMANDS: &[&str] = &[
    "accounts",
    "list",
    "login",
    "import",
    "switch",
    "proxy",
    "refresh",
    "renew",
    "greet",
    "completion",
    "help",
    "--help",
    "-h",
    "version",
    "--version",
    "-V",
];

/// Whether the arguments after the program's name ask for the command line
/// rather than the app.
pub fn is_command(args: &[OsString]) -> bool {
    args.first()
        .and_then(|arg| arg.to_str())
        .is_some_and(|arg| COMMANDS.contains(&arg))
}

/// Runs the command the arguments after the program's name ask for, and
/// returns the process's exit code: 0 done, 1 failed, 2 misused.
pub fn run(args: Vec<OsString>) -> i32 {
    let Some(args) = args
        .into_iter()
        .map(OsString::into_string)
        .collect::<std::result::Result<Vec<_>, _>>()
        .ok()
    else {
        eprintln!("copool: arguments must be valid UTF-8");
        return 2;
    };
    let command = match args::parse(&args) {
        Ok(command) => command,
        Err(error) => {
            eprintln!("copool: {error}\nRun `copool help` for usage.");
            return 2;
        }
    };
    match command {
        Command::Help => {
            print!("{}", args::HELP);
            return 0;
        }
        Command::Version => {
            println!("copool {}", env!("CARGO_PKG_VERSION"));
            return 0;
        }
        Command::Completion => {
            print!("{}", zsh_completion());
            return 0;
        }
        _ => {}
    }
    let command = match args::resolve(command) {
        Ok(command) => command,
        Err(error) => {
            eprintln!("copool: {error}");
            return 1;
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("copool: {error}");
            return 1;
        }
    };
    let code = runtime.block_on(dispatch(command));
    // A blocking read of the Keychain or a file left running must not keep
    // the command from ending.
    runtime.shutdown_timeout(Duration::from_secs(1));
    code
}

type Result<T> = std::result::Result<T, String>;

/// The zsh completion script, `copool completion zsh`, with Unix line
/// endings whatever the checkout it was built from had: zsh reads a
/// carriage return as part of the line.
fn zsh_completion() -> String {
    include_str!("../completions/_copool").replace("\r\n", "\n")
}

/// Runs the command where the data directory is held: forwarded to the
/// process holding it, or here.
async fn dispatch(command: Command) -> i32 {
    let paths = match copool_core::Paths::discover() {
        Ok(paths) => paths,
        Err(error) => {
            eprintln!("copool: {error}");
            return 1;
        }
    };
    if let Some(code) = ipc::forward(&paths.data_dir, clone(&command)).await {
        return code;
    }
    let interactive = matches!(command, Command::Login { .. });
    let result = match open(paths) {
        Ok(app) => commands::execute(&app, command, Io::terminal(interactive), Place::Own).await,
        Err(error) => Err(error),
    };
    match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("copool: {}", render::error(&error));
            1
        }
    }
}

/// A copy of the command, through its serialized form, to keep after
/// forwarding it fails.
fn clone(command: &Command) -> Command {
    serde_json::from_value(serde_json::to_value(command).expect("a command serializes"))
        .expect("a command reads back")
}

/// Opens Copool's data directory, as the app does.
fn open(paths: copool_core::Paths) -> Result<Arc<Application>> {
    let app = Application::open(paths).map_err(|error| {
        if error.contains("already in use") {
            format!(
                "{error}, and its holder does not take commands (a Copool without the command line, \
                 or on Windows). Quit it first, or point COPOOL_DATA_DIR at another directory."
            )
        } else {
            error
        }
    })?;
    let app = app.into_shared();
    // A switch has the effects the app's switches have: the agents synced,
    // editors restarted and Codex launched as the settings ask.
    app.enable_desktop_effects();
    Ok(app)
}

/// The command line running a pool's proxy holds the data directory: it
/// takes the commands of other command lines meanwhile, and ends when one
/// stops its proxy.
struct Foreground {
    pool: Pool,
    stopped: tokio::sync::Notify,
}

impl Host for Foreground {
    fn stop_proxy<'a>(&'a self, app: &'a Application, pool: Pool) -> Answer<'a, ApiProxyStatus> {
        Box::pin(async move {
            let status = app.stop_proxy(pool).await?;
            if pool == self.pool {
                self.stopped.notify_one();
            }
            Ok(status)
        })
    }
}

/// Runs the pool's started proxy until interrupted, or stopped by another
/// command line, refreshing its accounts' usage meanwhile as the app's
/// background rounds do.
///
/// Boxed with its type named: it serves commands that may run proxies,
/// whose futures would otherwise contain its own.
pub(crate) fn foreground(
    app: &Arc<Application>,
    io: Io,
    pool: Pool,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + '_>> {
    Box::pin(async move {
        let host = Arc::new(Foreground {
            pool,
            stopped: tokio::sync::Notify::new(),
        });
        io.out("Press Ctrl-C to stop.");
        let refreshing = app.clone();
        let rounds = tokio::spawn(async move { refreshing.background_refresh(pool).await });
        let serving = tokio::spawn(serve(app.clone(), host.clone()));
        let stopped = tokio::select! {
            signal = stop_signal() => Some(signal),
            _ = host.stopped.notified() => None,
        };
        rounds.abort();
        serving.abort();
        match stopped {
            Some(signal) => {
                io.err(format!("Stopping ({signal})…"));
                app.stop_proxy(pool).await?;
            }
            None => io.err("Stopped by `copool proxy --stop`."),
        }
        Ok(())
    })
}

/// Waits for Ctrl-C, or on Unix a termination signal; names it.
async fn stop_signal() -> &'static str {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut terminate) = signal(SignalKind::terminate()) {
            return tokio::select! {
                _ = tokio::signal::ctrl_c() => "interrupted",
                _ = terminate.recv() => "terminated",
            };
        }
    }
    let _ = tokio::signal::ctrl_c().await;
    "interrupted"
}

#[cfg(test)]
mod tests;
