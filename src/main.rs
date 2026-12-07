//! Clipper: instant-replay clipping for X11.

mod audio;
mod autostart;
mod buffer;
mod config;
mod daemon;
mod display;
mod doctor;
mod encoder;
mod hotkey;
mod ipc;
mod notify;
mod paths;
mod process;
mod recorder;
mod relay;
mod save;
mod tray;

use std::process::ExitCode;

const USAGE: &str = "\
Clipper: save the last 30 seconds of your screen with a hotkey.

Usage:
  clipper [run] [--test-source]   start the replay-buffer daemon
  clipper save                    save a clip from the running daemon
  clipper status                  show the daemon's status
  clipper quit                    stop the daemon
  clipper reload                  apply config changes now (also automatic on save)
  clipper doctor                  check this machine and explain what to fix
  clipper autostart [on|off]      start Clipper at login (XDG autostart)
  clipper --help | --version

Config: ~/.config/clipper/clipper.toml";

#[derive(Debug, PartialEq, Eq)]
enum Cmd {
    Run { test_source: bool },
    Save,
    Status,
    Quit,
    Reload,
    Doctor,
    Autostart(String),
    Help,
    Version,
}

fn parse_args(args: &[String]) -> Result<Cmd, String> {
    let mut words: Vec<&str> = args.iter().map(String::as_str).collect();
    if words.iter().any(|a| matches!(*a, "-h" | "--help" | "help")) {
        return Ok(Cmd::Help);
    }
    if words.iter().any(|a| matches!(*a, "-V" | "--version")) {
        return Ok(Cmd::Version);
    }
    let test_source = if let Some(i) = words.iter().position(|a| *a == "--test-source") {
        words.remove(i);
        true
    } else {
        false
    };
    let cmd = match words.as_slice() {
        [] | ["run"] => Cmd::Run { test_source },
        ["save"] => Cmd::Save,
        ["status"] => Cmd::Status,
        ["quit"] => Cmd::Quit,
        ["reload"] => Cmd::Reload,
        ["doctor"] => Cmd::Doctor,
        ["autostart"] => Cmd::Autostart("status".into()),
        ["autostart", a @ ("on" | "off" | "status")] => Cmd::Autostart((*a).into()),
        ["autostart", other] => {
            return Err(format!(
                "`clipper autostart` takes on, off or status, not `{other}`"
            ))
        }
        [other, ..] if words.len() == 1 => return Err(format!("unknown command `{other}`")),
        _ => return Err(format!("unexpected arguments: {}", words.join(" "))),
    };
    if test_source && !matches!(cmd, Cmd::Run { .. }) {
        return Err("--test-source only works with `clipper run`".into());
    }
    Ok(cmd)
}

fn init_logging() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .format_target(false)
        .format_timestamp_secs()
        .init();
}

fn main() -> ExitCode {
    init_logging();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = match parse_args(&args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("clipper: {e}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match cmd {
        Cmd::Help => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Cmd::Version => {
            println!("clipper {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Cmd::Doctor => ExitCode::from(u8::try_from(doctor::run()).unwrap_or(1)),
        Cmd::Run { test_source } => match daemon::run(test_source) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                log::error!("{e:#}");
                ExitCode::FAILURE
            }
        },
        Cmd::Autostart(action) => match autostart::run(&action) {
            Ok(msg) => {
                println!("{msg}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("clipper: {e:#}");
                ExitCode::FAILURE
            }
        },
        Cmd::Save => client(ipc::Request::Save),
        Cmd::Reload => client(ipc::Request::Reload),
        Cmd::Status => client(ipc::Request::Status),
        Cmd::Quit => client(ipc::Request::Quit),
    }
}

/// Run a CLI command against the daemon and print its answer.
fn client(req: ipc::Request) -> ExitCode {
    match ipc::send(&paths::socket_path(), req) {
        Ok(reply) if reply.ok => {
            println!("{}", reply.message);
            ExitCode::SUCCESS
        }
        Ok(reply) => {
            eprintln!("{}", reply.message);
            ExitCode::FAILURE
        }
        Err(ipc::ClientError::NotRunning) => {
            eprintln!("Clipper is not running. Start it with `clipper` (or `clipper run`).");
            ExitCode::FAILURE
        }
        Err(ipc::ClientError::Other(e)) => {
            eprintln!("clipper: {e:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Result<Cmd, String> {
        let v: Vec<String> = s.split_whitespace().map(String::from).collect();
        parse_args(&v)
    }

    #[test]
    fn cli_parsing() {
        assert_eq!(p(""), Ok(Cmd::Run { test_source: false }));
        assert_eq!(p("run"), Ok(Cmd::Run { test_source: false }));
        assert_eq!(p("run --test-source"), Ok(Cmd::Run { test_source: true }));
        assert_eq!(p("--test-source"), Ok(Cmd::Run { test_source: true }));
        assert_eq!(p("save"), Ok(Cmd::Save));
        assert_eq!(p("doctor"), Ok(Cmd::Doctor));
        assert_eq!(p("status --help"), Ok(Cmd::Help));
        assert_eq!(p("-V"), Ok(Cmd::Version));
        assert!(p("bogus").is_err());
        assert!(p("save now").is_err());
        assert!(p("save --test-source").is_err());
        assert_eq!(p("autostart"), Ok(Cmd::Autostart("status".into())));
        assert_eq!(p("autostart on"), Ok(Cmd::Autostart("on".into())));
        assert!(p("autostart maybe").is_err());
    }
}
