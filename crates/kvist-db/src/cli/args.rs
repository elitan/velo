//! Command line of `kvistdb`.

use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use super::Target;
use super::exec::ExecOptions;
use crate::admin::OnConflict;

pub const USAGE: &str = "\
Kvist: a Postgres-compatible database that branches instantly

Start the server:
  kvistdb [--data-dir <DIR>] [--listen <HOST:PORT>] [--no-password]
          [--tls-cert <PEM> --tls-key <PEM>] [--retention-hours <N|forever>]

Manage branches of the running server:
  kvistdb branch create <NAME> [--from <BRANCH>] [--at <TIME>] [--ttl <DURATION>]
                                    Create a branch and print its connection string
  kvistdb branch list               List branches
  kvistdb branch url <NAME>         Print a branch's connection string
  kvistdb branch info <NAME>        Show a branch and when it expires
  kvistdb branch diff <NAME> [--base <BRANCH>]
                                    Show what a branch changed
  kvistdb branch merge <NAME> [--into <BRANCH>] [--strategy <abort|source|target>]
                                    Merge a branch. `source` or `target` wins conflicts
  kvistdb branch reset <NAME> [--from <BRANCH>]
                                    Replace a branch with a fresh copy
  kvistdb branch delete <NAME>      Delete a branch

Run a command with DATABASE_URL and KVIST_BRANCH set. The branch is created if needed:
  kvistdb branch exec <NAME> [--from <BRANCH>] [--ephemeral] [--ttl <DURATION>]
                             -- <COMMAND> [ARGS...]

Give an AI agent tools for branches and SQL (MCP server on stdin and stdout):
  kvistdb mcp

Options:
  --data-dir <DIR>   Where the data is stored. Default: ./kvistdb-data if it
                     exists, otherwise ~/.kvist/data
  --listen <ADDR>    Address to listen on. Default: 127.0.0.1:5432
  --no-password      Let anyone who can connect open every branch
  --tls-cert <PEM>   Offer TLS to clients. Needs --tls-key as well
  --tls-key <PEM>
  --retention-hours <N|forever>
                     How far back --at and time travel reach. Default: 168 (7 days).
                     Older history is dropped hourly; branches are always kept
  --from <BRANCH>    Branch to copy. Default: main
  --base, --into <BRANCH>
                     Branch to compare with or merge into. Default: main
  --at <TIME>        Copy the branch as it was, e.g. -5m, -2h or a timestamp
  --ttl <DURATION>   Delete the branch after this time, e.g. 30m, 2h or 1d
  --ephemeral        Delete the branch when the command ends
  --json             Print JSON, for scripts
  -h, --help         Show this help

Use a Kvist server instead of a local data directory (branch and mcp):
  --url <URL>        Address of its dashboard, or set KVIST_URL
  --api-key <KEY>    Or set KVIST_API_KEY, which keeps the key out of process lists
  --project <SLUG>   Or set KVIST_PROJECT. Default: the project of the key
  --confirm-protected
                     Let `branch merge` change a protected branch
There, `reset`, `diff` and `merge` use the parent of the branch instead of main";

#[derive(Debug)]
pub struct ServeOptions {
    pub data_dir: PathBuf,
    pub listen: SocketAddr,
    pub no_password: bool,
    /// Certificate and key files.
    pub tls: Option<(PathBuf, PathBuf)>,
    /// `None` keeps all history.
    pub retention: Option<Duration>,
}

#[derive(Debug)]
pub enum Command {
    Help,
    Serve(ServeOptions),
    Branch {
        target: Target,
        json: bool,
        action: Action,
    },
    Mcp(Target),
}

#[derive(Debug)]
pub enum Action {
    Create {
        name: String,
        from: Option<String>,
        at: Option<String>,
        ttl: Option<Duration>,
    },
    List,
    Info {
        name: String,
    },
    Url {
        name: String,
    },
    Diff {
        name: String,
        base: Option<String>,
    },
    Merge {
        name: String,
        into: Option<String>,
        strategy: OnConflict,
        confirm_protected: bool,
    },
    Reset {
        name: String,
        from: Option<String>,
    },
    Delete {
        name: String,
    },
    Exec(ExecOptions),
}

/// Parse a duration such as `90s`, `30m`, `2h` or `1d`.
pub fn parse_ttl(value: &str) -> Result<Duration, String> {
    let bad = || format!("invalid duration: {value} (use for example 30m, 2h or 1d)");
    let unit = value.chars().last().ok_or_else(bad)?;
    let seconds: u64 = match unit {
        's' => 1,
        'm' => 60,
        'h' => 3600,
        'd' => 86_400,
        _ => return Err(bad()),
    };
    let number = &value[..value.len() - 1];
    if !number.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    let total = number
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(seconds))
        .ok_or_else(bad)?;
    if total == 0 {
        return Err("a time limit must be longer than zero".into());
    }
    Ok(Duration::from_secs(total))
}

fn parse_retention(value: &str) -> Result<Option<Duration>, String> {
    if value == "forever" {
        return Ok(None);
    }
    let hours: u32 =
        (value.parse()).map_err(|_| "--retention-hours needs a whole number or `forever`")?;
    Ok(Some(Duration::from_secs(u64::from(hours) * 3600)))
}

fn parse_strategy(value: &str) -> Result<OnConflict, String> {
    match value {
        "abort" => Ok(OnConflict::Abort),
        "source" => Ok(OnConflict::Source),
        "target" => Ok(OnConflict::Target),
        _ => Err("--strategy must be abort, source or target".into()),
    }
}

fn default_data_dir(home: Option<OsString>) -> PathBuf {
    let local = PathBuf::from("kvistdb-data");
    match home {
        Some(home) if !local.exists() => PathBuf::from(home).join(".kvist/data"),
        _ => local,
    }
}

/// Parse the arguments after the program name. `env` looks up environment variables.
pub fn parse_args(
    args: impl IntoIterator<Item = OsString>,
    env: impl Fn(&str) -> Option<OsString>,
) -> Result<Command, String> {
    let mut words = Vec::new();
    // Options that were given, to reject those that do not fit the command.
    let mut given: Vec<String> = Vec::new();
    let mut data_dir = None;
    let mut listen = None;
    let mut cert = None;
    let mut key = None;
    let mut retention = None;
    let mut from = None;
    let mut at = None;
    let mut ttl = None;
    let mut base = None;
    let mut into = None;
    let mut strategy = None;
    let mut url = None;
    let mut api_key = None;
    let mut project = None;
    let mut child: Option<Vec<OsString>> = None;

    let mut args = args.into_iter();
    while let Some(raw_arg) = args.next() {
        let arg = raw_arg
            .to_str()
            // Without the argument, which can have a key in it.
            .ok_or("an argument is not UTF-8 text")?;
        if arg.starts_with("--") && arg != "--" {
            given.push(arg.to_string());
        }
        let mut value_os = || args.next().ok_or_else(|| format!("{arg} needs a value"));
        let mut value_str = || -> Result<String, String> {
            let v = value_os()?;
            v.into_string()
                // Without the value, which can be a key.
                .map_err(|_| format!("{arg} needs UTF-8 text"))
        };
        match arg {
            "-h" | "--help" => return Ok(Command::Help),
            "--" => {
                child = Some(args.by_ref().collect());
                break;
            }
            "--data-dir" => data_dir = Some(PathBuf::from(value_os()?)),
            "--listen" => {
                let v = value_str()?;
                listen = Some(v.parse().map_err(|_| format!("invalid address: {v}"))?);
            }
            "--no-password" | "--ephemeral" | "--json" | "--confirm-protected" => {}
            "--tls-cert" => cert = Some(PathBuf::from(value_os()?)),
            "--tls-key" => key = Some(PathBuf::from(value_os()?)),
            "--retention-hours" => retention = Some(parse_retention(&value_str()?)?),
            "--from" => from = Some(value_str()?),
            "--at" => at = Some(value_str()?),
            "--ttl" => ttl = Some(parse_ttl(&value_str()?)?),
            "--base" => base = Some(value_str()?),
            "--into" => into = Some(value_str()?),
            "--strategy" => strategy = Some(parse_strategy(&value_str()?)?),
            "--url" | "--api-key" | "--project" => {
                let value = value_str()?;
                // Most likely a variable that is not set.
                if value.is_empty() {
                    return Err(format!("{arg} is empty"));
                }
                match arg {
                    "--url" => url = Some(value),
                    "--api-key" => api_key = Some(value),
                    _ => project = Some(value),
                }
            }
            a if a.starts_with('-') => {
                // Without the value, which can be a key.
                return Err(match a.split_once('=') {
                    Some((option, _)) => {
                        format!("unknown option: {option}= (write a space instead of the =)")
                    }
                    None => format!("unknown option: {a}"),
                });
            }
            _ => words.push(arg.to_string()),
        }
    }

    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let has = |flag: &str| given.iter().any(|g| g == flag);
    let own_options: &[&str] = match words[..] {
        [] => &[
            "--listen",
            "--no-password",
            "--tls-cert",
            "--tls-key",
            "--retention-hours",
        ],
        ["mcp"] => &["--url", "--api-key", "--project"],
        ["branch", action, ..] => match action {
            "create" => &["--from", "--at", "--ttl"],
            "reset" => &["--from"],
            "diff" => &["--base"],
            "merge" => &["--into", "--strategy", "--confirm-protected"],
            "exec" => &["--from", "--ttl", "--ephemeral"],
            _ => &[],
        },
        _ => &[],
    };
    let for_branches = ["--json", "--url", "--api-key", "--project"];
    let is_branch = matches!(words[..], ["branch", ..]);

    let name = |n: &str| n.to_string();
    let action = match words[..] {
        [] | ["mcp"] => None,
        ["branch", "create", n] => Some(Action::Create {
            name: name(n),
            from,
            at,
            ttl,
        }),
        ["branch", "list"] => Some(Action::List),
        ["branch", "info", n] => Some(Action::Info { name: name(n) }),
        ["branch", "url", n] => Some(Action::Url { name: name(n) }),
        ["branch", "diff", n] => Some(Action::Diff {
            name: name(n),
            base,
        }),
        ["branch", "merge", n] => Some(Action::Merge {
            name: name(n),
            into,
            strategy: strategy.unwrap_or_default(),
            confirm_protected: has("--confirm-protected"),
        }),
        ["branch", "reset", n] => Some(Action::Reset {
            name: name(n),
            from,
        }),
        ["branch", "delete", n] => Some(Action::Delete { name: name(n) }),
        ["branch", "exec", n] => {
            let mut command = child.take().unwrap_or_default().into_iter();
            Some(Action::Exec(ExecOptions {
                name: name(n),
                from,
                ttl,
                ephemeral: has("--ephemeral"),
                program: command
                    .next()
                    .ok_or("branch exec needs a command after `--`")?,
                args: command.collect(),
            }))
        }
        _ => {
            // Not the rest: without `--`, the arguments of a command for `branch exec` end up here,
            // and they can have a password in them.
            let shown = words.iter().take(2).map(|w| {
                let is_name = w.bytes().all(|b| b.is_ascii_alphabetic() || b == b'-');
                if is_name { *w } else { "***" }
            });
            let shown: Vec<&str> = shown.collect();
            let more = if words.len() > 2 { " ..." } else { "" };
            return Err(format!("unknown command: {}{more}", shown.join(" ")));
        }
    };
    if child.is_some() {
        return Err("`--` only works with branch exec".into());
    }
    if let Some(flag) = given.iter().find(|g| {
        let g = g.as_str();
        g != "--data-dir" && !own_options.contains(&g) && !(is_branch && for_branches.contains(&g))
    }) {
        let command = match words[..] {
            [] => "when starting the server".to_string(),
            [first] => format!("with {first}"),
            [first, second, ..] => format!("with {first} {second}"),
        };
        return Err(format!("{flag} does not work {command}"));
    }

    if words.is_empty() {
        let tls = match (cert, key) {
            (Some(c), Some(k)) => Some((c, k)),
            (None, None) => None,
            _ => return Err("--tls-cert and --tls-key must be given together".into()),
        };
        return Ok(Command::Serve(ServeOptions {
            data_dir: data_dir.unwrap_or_else(|| default_data_dir(env("HOME"))),
            listen: listen.unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], 5432))),
            no_password: has("--no-password"),
            tls,
            retention: retention.unwrap_or(Some(Duration::from_secs(168 * 3600))),
        }));
    }

    if data_dir.is_some() && url.is_some() {
        return Err("use either --data-dir or --url".into());
    }
    let env_text = |name: &str| -> Result<Option<String>, String> {
        match env(name).filter(|v| !v.is_empty()) {
            Some(v) => v
                .into_string()
                .map(Some)
                .map_err(|_| format!("{name} is not UTF-8 text")),
            None => Ok(None),
        }
    };
    // An option wins over the environment.
    if url.is_none() && data_dir.is_none() {
        url = env_text("KVIST_URL")?;
    }
    let target = match url {
        Some(url) => Target::Remote {
            url,
            api_key: match api_key {
                Some(key) => Some(key),
                None => env_text("KVIST_API_KEY")?,
            },
            project: match project {
                Some(project) => Some(project),
                None => env_text("KVIST_PROJECT")?,
            },
        },
        None if api_key.is_some() || project.is_some() => {
            return Err("--api-key and --project need --url or KVIST_URL".into());
        }
        None => Target::Local {
            data_dir: data_dir.unwrap_or_else(|| default_data_dir(env("HOME"))),
        },
    };
    Ok(match action {
        Some(action) => Command::Branch {
            target,
            json: has("--json"),
            action,
        },
        None => Command::Mcp(target),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_with(s: &str, vars: &[(&str, &str)]) -> Result<Command, String> {
        parse_args(s.split_whitespace().map(OsString::from), |name| {
            let found = vars.iter().find(|(n, _)| *n == name);
            found.map(|(_, v)| OsString::from(v))
        })
    }

    fn parse(s: &str) -> Result<Command, String> {
        parse_with(s, &[])
    }

    #[test]
    fn parses_branch_commands_and_rejects_mistakes() {
        assert!(matches!(
            parse("branch create a --from b --at -5m --ttl 2h"),
            Ok(Command::Branch { json: false, action: Action::Create { name, from, at, ttl }, .. })
                if name == "a" && from.as_deref() == Some("b") && at.as_deref() == Some("-5m")
                    && ttl == Some(Duration::from_secs(7200))
        ));
        assert!(matches!(
            parse("--listen 127.0.0.1:5433 --retention-hours 2 --tls-cert c --tls-key k"),
            Ok(Command::Serve(o)) if o.listen.port() == 5433
                && !o.no_password
                && o.tls.is_some()
                && o.retention == Some(Duration::from_secs(7200))
        ));
        assert!(matches!(
            parse("branch merge a --into b --strategy source --json"),
            Ok(Command::Branch { json: true, action: Action::Merge { into, strategy, .. }, .. })
                if into.as_deref() == Some("b") && strategy == OnConflict::Source
        ));
        // Everything after `--` belongs to the command.
        assert!(matches!(
            parse("branch exec a --ephemeral -- psql --json -- x"),
            Ok(Command::Branch { json: false, action: Action::Exec(o), .. })
                if o.ephemeral && o.program == "psql" && o.args == ["--json", "--", "x"]
        ));
        for bad in [
            "branch",
            "branch create",
            "brnach list",
            "--password x",
            "--listen",
            "branch delete a --from b",
            "branch list --no-password",
            "branch list --retention-hours 5",
            "--retention-hours -1",
            "--tls-cert c",
            "--ttl 1h",
            "--json",
            "--url http://x",
            "branch create a --ttl 0m",
            "branch create a --ttl 5",
            "branch create a --ttl -5m",
            "branch create a --ttl 99999999999999999999d",
            "branch create a --ttl 9999999999999999999d",
            "branch create a --ttl é",
            "branch create a --ephemeral",
            "branch create a -- ls",
            "branch exec a",
            "branch exec a --",
            "branch exec a ls",
            "branch merge a --strategy ours",
            "branch list --url http://x --data-dir d",
            "branch list --api-key k",
            "mcp --json",
            "mcp x",
        ] {
            assert!(parse(bad).is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn options_win_over_the_environment() {
        let vars = [
            ("KVIST_URL", "http://env"),
            ("KVIST_API_KEY", "env-key"),
            ("KVIST_PROJECT", "env-project"),
        ];
        let target = |s: &str| match parse_with(s, &vars) {
            Ok(Command::Branch { target, .. } | Command::Mcp(target)) => target,
            other => panic!("{s}: {other:?}"),
        };
        assert!(matches!(
            target("mcp"),
            Target::Remote { url, api_key, project } if url == "http://env"
                && api_key.as_deref() == Some("env-key")
                && project.as_deref() == Some("env-project")
        ));
        assert!(matches!(
            target("branch list --url http://x --api-key k --project p"),
            Target::Remote { url, api_key, project } if url == "http://x"
                && api_key.as_deref() == Some("k")
                && project.as_deref() == Some("p")
        ));
        assert!(matches!(
            target("branch list --data-dir d"),
            Target::Local { data_dir } if data_dir.as_os_str() == "d"
        ));
        // The variables are for clients. They must not affect starting a server.
        assert!(matches!(parse_with("", &vars), Ok(Command::Serve(_))));
    }
}
