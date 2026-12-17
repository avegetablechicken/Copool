//! Commands forwarded to the process holding the data directory, which the
//! instance lock keeps a second process from opening: the app, or a
//! command line running a proxy. It listens on `cli.sock` in the data
//! directory, a Unix socket only its own user can connect to; Windows has
//! none yet, and its command line keeps needing the data directory free.
//!
//! One JSON message a line. The command line sends `hello` with its
//! command, then for a sign-in the lines typed in and `eof` when its input
//! ends; closing the connection cancels the command. The host answers with
//! `out` and `err` text as the command writes it, then `exit`.
use crate::args::Command;
use crate::commands::{self, Host, Io, Place, Sink};
use copool_core::Application;
use serde::{Deserialize, Serialize};
use std::{path::Path, sync::Arc};
use tokio::sync::{mpsc, watch};

/// Bumped when a message or command changes shape.
const VERSION: u32 = 3;

/// The largest message read: an import of 16 MiB, escaped.
const LIMIT: usize = 40 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Request {
    Hello { version: u32, command: Command },
    Line(String),
    Eof,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Reply {
    Out(String),
    Err(String),
    Exit(i32),
}

/// The longest socket path every Unix takes (macOS's `sun_path` holds 104
/// bytes with its terminator, Linux's 108).
const SOCKET_PATH_LIMIT: usize = 100;

/// Where the holder of `data_dir` listens: `cli.sock` in it, or, when that
/// path is too long for a socket, a file named for the directory in the
/// user's runtime or temporary directory (on macOS `$TMPDIR`, the user's
/// own; elsewhere `$XDG_RUNTIME_DIR` when set). Both ends check that the
/// other is their own user, so a shared `/tmp` lends no access.
pub(crate) fn socket(data_dir: &Path) -> std::path::PathBuf {
    let own = data_dir.join("cli.sock");
    if own.as_os_str().len() <= SOCKET_PATH_LIMIT {
        return own;
    }
    let data_dir = std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_owned());
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|dir| !dir.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join(format!(
        "copool-{:016x}.sock",
        fnv1a(data_dir.as_os_str().as_encoded_bytes())
    ))
}

/// FNV-1a: the same for every build, as the app's and a command line's
/// names for one directory must be.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// This process's user, whom both ends of the socket must be.
#[cfg(unix)]
fn own_user() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

/// Forwards the command to the process holding the data directory, and
/// returns its exit code; none when no process listens there, so that the
/// command line opens the directory itself.
#[cfg(unix)]
pub(crate) async fn forward(data_dir: &Path, command: Command) -> Option<i32> {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let stream = tokio::net::UnixStream::connect(socket(data_dir))
        .await
        .ok()?;
    if stream.peer_cred().ok().map(|peer| peer.uid()) != Some(own_user()) {
        return None;
    }
    let interactive = matches!(command, Command::Login { .. });
    let (read, mut write) = stream.into_split();
    let hello = Request::Hello {
        version: VERSION,
        command,
    };
    if send(&mut write, &hello).await.is_err() {
        return None;
    }
    // A sign-in takes the callback addresses pasted in.
    let typing = interactive.then(|| {
        tokio::spawn(async move {
            let mut lines = commands::read_stdin();
            while let Some(line) = lines.recv().await {
                if send(&mut write, &Request::Line(line)).await.is_err() {
                    return;
                }
            }
            let _ = send(&mut write, &Request::Eof).await;
            // Kept open: closing it would cancel the command.
            std::future::pending::<()>().await;
        })
    });
    let mut replies = BufReader::new(read).lines();
    let code = loop {
        match replies.next_line().await {
            Ok(Some(line)) => match serde_json::from_str::<Reply>(&line) {
                Ok(Reply::Out(text)) => print!("{text}"),
                Ok(Reply::Err(text)) => eprint!("{text}"),
                Ok(Reply::Exit(code)) => break code,
                Err(error) => {
                    eprintln!("copool: unreadable reply from Copool: {error}");
                    break 1;
                }
            },
            Ok(None) | Err(_) => {
                eprintln!("copool: Copool closed the connection before the command ended");
                break 1;
            }
        }
    };
    if let Some(typing) = typing {
        typing.abort();
    }
    let _ = std::io::Write::flush(&mut std::io::stdout());
    Some(code)
}

#[cfg(not(unix))]
pub(crate) async fn forward(_data_dir: &Path, _command: Command) -> Option<i32> {
    None
}

#[cfg(unix)]
async fn send<W: tokio::io::AsyncWrite + Unpin, T: Serialize>(
    write: &mut W,
    message: &T,
) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let mut line = serde_json::to_vec(message).map_err(std::io::Error::other)?;
    line.push(b'\n');
    write.write_all(&line).await?;
    write.flush().await
}

/// Runs the commands forwarded to this process, which holds the data
/// directory through `app`, until the process ends. Only one process holds
/// the directory, so a socket file left there is a former holder's and is
/// replaced.
pub async fn serve(app: Arc<Application>, host: Arc<dyn Host>) {
    #[cfg(unix)]
    if let Err(error) = serve_unix(app, host).await {
        eprintln!("Copool command line socket: {error}");
    }
    #[cfg(not(unix))]
    let _ = (app, host);
}

#[cfg(unix)]
async fn serve_unix(app: Arc<Application>, host: Arc<dyn Host>) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let path = socket(&app.paths.data_dir);
    match std::fs::remove_file(&path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let listener = tokio::net::UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    let uid = own_user();
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                eprintln!("Copool command line socket: {error}");
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                continue;
            }
        };
        if stream.peer_cred().ok().map(|peer| peer.uid()) != Some(uid) {
            continue;
        }
        tokio::spawn(connection(stream, app.clone(), host.clone()));
    }
}

/// Sends a command's output to the command line that forwarded it.
struct Remote(mpsc::UnboundedSender<Reply>);
impl Sink for Remote {
    fn out(&self, text: String) {
        let _ = self.0.send(Reply::Out(text));
    }
    fn err(&self, text: String) {
        let _ = self.0.send(Reply::Err(text));
    }
}

#[cfg(unix)]
async fn connection(stream: tokio::net::UnixStream, app: Arc<Application>, host: Arc<dyn Host>) {
    use tokio::io::BufReader;
    let (read, mut write) = stream.into_split();
    let mut requests = BufReader::new(read);
    let (replies, mut outgoing) = mpsc::unbounded_channel::<Reply>();
    let writer = tokio::spawn(async move {
        while let Some(reply) = outgoing.recv().await {
            if send(&mut write, &reply).await.is_err() {
                break;
            }
        }
    });
    let command = match next(&mut requests).await {
        Some(Request::Hello { version, command }) if version == VERSION => Ok(command),
        _ => Err("This Copool speaks another version of the command line; use the copool that came with it"),
    };
    let code = match command {
        Err(error) => {
            let _ = replies.send(Reply::Err(format!("copool: {error}\n")));
            1
        }
        Ok(command) => {
            let (lines, input) = mpsc::unbounded_channel();
            let (cancel, cancelled) = watch::channel(false);
            // The rest of the connection: lines typed in, until the command
            // line's input ends; closing it cancels the command.
            let reader = tokio::spawn(async move {
                let mut lines = Some(lines);
                loop {
                    match next(&mut requests).await {
                        Some(Request::Line(line)) => {
                            if let Some(lines) = &lines {
                                let _ = lines.send(line);
                            }
                        }
                        Some(Request::Eof) => lines = None,
                        Some(Request::Hello { .. }) => {}
                        None => {
                            let _ = cancel.send(true);
                            return;
                        }
                    }
                }
            });
            let io = Io::new(Arc::new(Remote(replies.clone())), input, cancelled);
            let result = commands::execute(&app, command, io, Place::Host(host)).await;
            reader.abort();
            match result {
                Ok(()) => 0,
                Err(error) => {
                    let _ = replies.send(Reply::Err(format!(
                        "copool: {}\n",
                        crate::render::error(&error)
                    )));
                    1
                }
            }
        }
    };
    let _ = replies.send(Reply::Exit(code));
    drop(replies);
    let _ = writer.await;
}

/// The next request; none once the connection ends or sends what is not one.
#[cfg(unix)]
async fn next<R: tokio::io::AsyncBufRead + Unpin>(read: &mut R) -> Option<Request> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt};
    let mut line = Vec::new();
    let mut limited = read.take(LIMIT as u64);
    match limited.read_until(b'\n', &mut line).await {
        Ok(0) | Err(_) => None,
        Ok(_) => serde_json::from_slice(&line).ok(),
    }
}
