//! The command line's commands, read from its arguments.
use copool_core::Pool;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub(crate) const HELP: &str = "\
Copool command line: manage the Codex, Claude Code, Antigravity and Grok
account pools without the panel.

Usage:
  copool accounts <pool> [--refresh] [--json]
      List the pool's accounts; * marks the one its tool uses. A Sub2api
      or CLIProxyAPI provider is listed once, by its configuration's name,
      with its upstream accounts' usage numbered under it.
      --refresh asks every account's usage first.
  copool login <pool> [--workspace <id>] [--no-browser]
      Sign in to the pool's service in a browser and add the account.
      Over SSH, open the printed address anywhere and paste the address
      the browser ends on back into the terminal.
      --workspace pins a Codex sign-in to a ChatGPT workspace.
  copool import <pool> --current
      Import the login the pool's tool (codex, claude, agy, grok) uses now.
  copool import <pool> <file.json | ->
      Import exported logins from a JSON file, or from standard input.
  copool switch <pool> <account>
      Give the pool's tool this account's login, or point it at a
      provider. <account> is the account's id, email or label, or a
      provider's configuration name or id, or part of one.
  copool switch <pool> --smart [--json]
      Switch to the account with the most quota left.
  copool refresh <pool> [<account>] [--json]
      Ask the usage of every account and provider of the pool, or of one
      account, or of all of a provider's accounts, then list them.
  copool renew <pool> <account>
      Renew the account's login now, whatever its renewal setting.
  copool greet <pool> <account> [--own | --third-party] [--no-wait]
      Say hi with the account, without switching to it, so that its usage
      windows start now; then wait, up to 3 minutes, for its usage to show
      them started (--no-wait does not). A provider's account is named
      <provider>#<n>, as listed. On a card reporting a third-party pool
      beside its own (Antigravity's Claude models), --own or --third-party
      greets that pool alone; by default each one not started yet.
  copool proxy <pool> [--port <port>]
      Start the pool's local API proxy (codex, claude, antigravity).
      With the Copool app running, the app runs it; otherwise it runs here
      until Ctrl-C. --port is saved as the pool's proxy port.
  copool proxy <pool> --activate [--port <port>]
      Point the pool's tool (Codex, Claude Code, agy) at the pool's proxy,
      starting it first if it is not running.
  copool proxy <pool> --deactivate
      Point the pool's tool back at its own login.
  copool proxy <pool> --stop | --status
      Stop the pool's proxy, or show it and whether its tool uses it.
  copool completion zsh
      Print the zsh completion script. Save it as _copool in your own
      completions directory on $fpath (e.g. ~/.zsh/completions/_copool,
      or ~/.oh-my-zsh/custom/completions/_copool with oh-my-zsh).
  copool help | version

Pools: codex, claude, antigravity (agy), grok.

The command line works on the app's data directory (COPOOL_DATA_DIR
overrides it). While the Copool app, or a `copool proxy` run here, has it
open, the commands run there, and the app shows what they change.
";

/// A command, as given, or as forwarded to the process holding the data
/// directory (`ipc`).
#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "camelCase")]
pub(crate) enum Command {
    Help,
    Version,
    /// The completion script for a shell; printed where given, never
    /// forwarded.
    #[serde(skip)]
    Completion,
    Accounts {
        pool: Pool,
        refresh: bool,
        json: bool,
    },
    Login {
        pool: Pool,
        workspace: Option<String>,
        browser: bool,
    },
    Import {
        pool: Pool,
        source: ImportSource,
    },
    Switch {
        pool: Pool,
        target: SwitchTarget,
        json: bool,
    },
    Proxy {
        pool: Pool,
        port: Option<u16>,
        action: ProxyAction,
    },
    Refresh {
        pool: Pool,
        account: Option<String>,
        json: bool,
    },
    Renew {
        pool: Pool,
        account: String,
    },
    Greet {
        pool: Pool,
        account: String,
        /// The pool a card with a third-party pool greets alone: the third
        /// party's, or its own; each not started yet without.
        third_party: Option<bool>,
        wait: bool,
    },
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ImportSource {
    /// The login the pool's tool uses.
    Current,
    File(PathBuf),
    Stdin,
    /// A file's or standard input's content, read where the command was
    /// given (`resolve`).
    Json(String),
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ProxyAction {
    Start,
    Stop,
    Status,
    /// Starts the proxy unless running, and points the pool's tool at it.
    Activate,
    /// Points the pool's tool back at its own login.
    Deactivate,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum SwitchTarget {
    Account(String),
    /// The account with the most quota left.
    Smart,
}

/// A command's arguments after its name: its positional words and flags,
/// each flag taken once.
struct Words<'a> {
    positional: Vec<&'a str>,
    flags: Vec<(&'a str, Option<&'a str>)>,
}

impl<'a> Words<'a> {
    /// Reads `args`; `valued` names the flags that take a value, as
    /// `--flag value` or `--flag=value`. After `--` every word is positional.
    fn read(args: &'a [String], switches: &[&str], valued: &[&str]) -> Result<Self, String> {
        let mut words = Words {
            positional: vec![],
            flags: vec![],
        };
        let mut rest = args.iter().map(String::as_str);
        let mut literal = false;
        while let Some(arg) = rest.next() {
            if literal || arg == "-" || !arg.starts_with('-') {
                words.positional.push(arg);
                continue;
            }
            if arg == "--" {
                literal = true;
                continue;
            }
            let (name, inline) = match arg.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (arg, None),
            };
            if words.flags.iter().any(|(seen, _)| *seen == name) {
                return Err(format!("{name} given twice"));
            }
            if valued.contains(&name) {
                let value = match inline {
                    Some(value) => value,
                    None => rest.next().ok_or(format!("{name} needs a value"))?,
                };
                words.flags.push((name, Some(value)));
            } else if switches.contains(&name) {
                if inline.is_some() {
                    return Err(format!("{name} takes no value"));
                }
                words.flags.push((name, None));
            } else {
                return Err(format!("unknown option {name}"));
            }
        }
        Ok(words)
    }
    fn has(&self, name: &str) -> bool {
        self.flags.iter().any(|(flag, _)| *flag == name)
    }
    fn value(&self, name: &str) -> Option<&'a str> {
        self.flags
            .iter()
            .find(|(flag, _)| *flag == name)
            .and_then(|(_, value)| *value)
    }
    /// The pool, the first positional word, and the rest.
    fn pool(&self, command: &str) -> Result<(Pool, &[&'a str]), String> {
        let (first, rest) = self.positional.split_first().ok_or(format!(
            "{command} needs a pool: codex, claude, antigravity or grok"
        ))?;
        Ok((pool(first)?, rest))
    }
}

pub(crate) fn pool(name: &str) -> Result<Pool, String> {
    Ok(match name.to_ascii_lowercase().as_str() {
        "codex" | "chatgpt" | "openai" => Pool::Codex,
        "claude" | "claude-code" => Pool::Claude,
        "antigravity" | "agy" | "gemini" => Pool::Antigravity,
        "grok" | "xai" => Pool::Grok,
        _ => {
            return Err(format!(
                "unknown pool \"{name}\": use codex, claude, antigravity or grok"
            ))
        }
    })
}

/// The one account a command names.
fn one_account(command: &str, rest: &[&str]) -> Result<String, String> {
    match rest {
        [account] => Ok((*account).to_owned()),
        [] => Err(format!("{command}: name an account")),
        [_, extra, ..] => Err(format!("{command}: unexpected argument \"{extra}\"")),
    }
}

fn none_left(command: &str, rest: &[&str]) -> Result<(), String> {
    match rest.first() {
        Some(extra) => Err(format!("{command}: unexpected argument \"{extra}\"")),
        None => Ok(()),
    }
}

pub(crate) fn parse(args: &[String]) -> Result<Command, String> {
    let Some((name, rest)) = args.split_first() else {
        return Ok(Command::Help);
    };
    Ok(match name.as_str() {
        "help" | "--help" | "-h" => Command::Help,
        "version" | "--version" | "-V" => Command::Version,
        "completion" => match rest {
            [shell] if shell == "zsh" => Command::Completion,
            [] => return Err("completion: name a shell: zsh".into()),
            [shell] => {
                return Err(format!(
                    "completion: no script for \"{shell}\"; zsh has one"
                ))
            }
            [_, extra, ..] => return Err(format!("completion: unexpected argument \"{extra}\"")),
        },
        "accounts" | "list" => {
            let words = Words::read(rest, &["--refresh", "--json"], &[])?;
            let (pool, rest) = words.pool(name)?;
            none_left(name, rest)?;
            Command::Accounts {
                pool,
                refresh: words.has("--refresh"),
                json: words.has("--json"),
            }
        }
        "login" => {
            let words = Words::read(rest, &["--no-browser"], &["--workspace"])?;
            let (pool, rest) = words.pool(name)?;
            none_left(name, rest)?;
            let workspace = words.value("--workspace").map(str::to_owned);
            if workspace.is_some() && pool != Pool::Codex {
                return Err("--workspace is for Codex sign-ins only".into());
            }
            Command::Login {
                pool,
                workspace,
                browser: !words.has("--no-browser"),
            }
        }
        "import" => {
            let words = Words::read(rest, &["--current"], &[])?;
            let (pool, rest) = words.pool(name)?;
            let source = match (words.has("--current"), rest) {
                (true, []) => ImportSource::Current,
                (false, ["-"]) => ImportSource::Stdin,
                (false, [file]) => ImportSource::File(PathBuf::from(file)),
                (true, [_, ..]) => return Err("import: give --current or a file, not both".into()),
                (false, []) => {
                    return Err(
                        "import: give --current, a JSON file, or - for standard input".into(),
                    )
                }
                (false, [_, extra, ..]) => {
                    return Err(format!("import: unexpected argument \"{extra}\""))
                }
            };
            Command::Import { pool, source }
        }
        "switch" => {
            let words = Words::read(rest, &["--smart", "--json"], &[])?;
            let (pool, rest) = words.pool(name)?;
            let target = match (words.has("--smart"), rest) {
                (true, []) => SwitchTarget::Smart,
                (false, [account]) => SwitchTarget::Account((*account).to_owned()),
                (true, [_, ..]) => {
                    return Err("switch: give an account or --smart, not both".into())
                }
                (false, []) => return Err("switch: name an account, or give --smart".into()),
                (false, [_, extra, ..]) => {
                    return Err(format!("switch: unexpected argument \"{extra}\""))
                }
            };
            Command::Switch {
                pool,
                target,
                json: words.has("--json"),
            }
        }
        "proxy" => {
            const ACTIONS: [(&str, ProxyAction); 4] = [
                ("--stop", ProxyAction::Stop),
                ("--status", ProxyAction::Status),
                ("--activate", ProxyAction::Activate),
                ("--deactivate", ProxyAction::Deactivate),
            ];
            let words = Words::read(rest, &ACTIONS.map(|(flag, _)| flag), &["--port"])?;
            let (pool, rest) = words.pool(name)?;
            none_left(name, rest)?;
            if pool == Pool::Grok {
                return Err("the Grok pool has no API proxy".into());
            }
            let mut given = ACTIONS.into_iter().filter(|(flag, _)| words.has(flag));
            let action = match (given.next(), given.next()) {
                (None, _) => ProxyAction::Start,
                (Some((_, action)), None) => action,
                (Some((first, _)), Some((second, _))) => {
                    return Err(format!("proxy: give {first} or {second}, not both"))
                }
            };
            if !matches!(action, ProxyAction::Start | ProxyAction::Activate) && words.has("--port")
            {
                return Err("proxy: --port is for starting the proxy".into());
            }
            let port = words
                .value("--port")
                .map(|port| match port.parse::<u16>() {
                    Ok(port) if port > 0 => Ok(port),
                    _ => Err(format!("invalid port \"{port}\"")),
                })
                .transpose()?;
            Command::Proxy { pool, port, action }
        }
        "refresh" => {
            let words = Words::read(rest, &["--json"], &[])?;
            let (pool, rest) = words.pool(name)?;
            let account = match rest {
                [] => None,
                [account] => Some((*account).to_owned()),
                [_, extra, ..] => return Err(format!("refresh: unexpected argument \"{extra}\"")),
            };
            Command::Refresh {
                pool,
                account,
                json: words.has("--json"),
            }
        }
        "renew" => {
            let words = Words::read(rest, &[], &[])?;
            let (pool, rest) = words.pool(name)?;
            Command::Renew {
                pool,
                account: one_account(name, rest)?,
            }
        }
        "greet" => {
            let words = Words::read(rest, &["--own", "--third-party", "--no-wait"], &[])?;
            let (pool, rest) = words.pool(name)?;
            if pool == Pool::Grok {
                return Err("the Grok pool has no window to start".into());
            }
            let third_party = match (words.has("--own"), words.has("--third-party")) {
                (true, true) => return Err("greet: give --own or --third-party, not both".into()),
                (true, false) => Some(false),
                (false, true) => Some(true),
                (false, false) => None,
            };
            Command::Greet {
                pool,
                account: one_account(name, rest)?,
                third_party,
                wait: !words.has("--no-wait"),
            }
        }
        other => return Err(format!("unknown command \"{other}\"")),
    })
}

/// The largest import read, as the core takes it.
const IMPORT_LIMIT: u64 = 16 * 1024 * 1024;

/// Reads an import's file or standard input where the command was given,
/// for the command may run in another process, with another directory.
pub(crate) fn resolve(command: Command) -> Result<Command, String> {
    let Command::Import { pool, source } = command else {
        return Ok(command);
    };
    use std::io::Read;
    let mut content = String::new();
    let source = match source {
        ImportSource::File(path) => {
            let file = std::fs::File::open(&path)
                .map_err(|error| format!("{}: {error}", path.display()))?;
            if !file.metadata().map_err(|e| e.to_string())?.is_file() {
                return Err(format!("{}: not a file", path.display()));
            }
            file.take(IMPORT_LIMIT + 1)
                .read_to_string(&mut content)
                .map_err(|error| format!("{}: {error}", path.display()))?;
            ImportSource::Json(content)
        }
        ImportSource::Stdin => {
            std::io::stdin()
                .take(IMPORT_LIMIT + 1)
                .read_to_string(&mut content)
                .map_err(|error| format!("standard input: {error}"))?;
            ImportSource::Json(content)
        }
        other => other,
    };
    if matches!(&source, ImportSource::Json(c) if c.len() as u64 > IMPORT_LIMIT) {
        return Err("Import exceeds 16 MiB".into());
    }
    Ok(Command::Import { pool, source })
}
