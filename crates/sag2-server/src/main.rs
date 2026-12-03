//! `sag2-server`: serve the read-only local search API over one index.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;

use sag2_server::{Server, ServerConfig};

/// The usage line for the binary.
const USAGE: &str = "sag2-server --index <path> [--addr <ip:port>] \
[--source-dir <dir>] [--dict-dir <dir>]\n\n\
This binary is fast-only: it installs no judge, so every `deep` request answers \
409 decision_not_configured and GET /v1/status reports decision_configured \
false.  `deep` is reachable only from a library embedding that builds \
sag2_server::Server with a Judge through Server::with_judge.  `fast` needs no \
judge and works here unchanged.";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut index: Option<PathBuf> = None;
    let mut addr: Option<SocketAddr> = None;
    let mut source_dir: Option<PathBuf> = None;
    let mut dictionary_dir: Option<PathBuf> = None;
    let mut args = std::env::args().skip(1);
    while let Some(flag) = args.next() {
        let mut value = || {
            args.next()
                .ok_or_else(|| format!("{flag} needs a value\n{USAGE}"))
        };
        match flag.as_str() {
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            "--index" => index = Some(PathBuf::from(value()?)),
            "--addr" => {
                let text = value()?;
                addr = Some(
                    text.parse()
                        .map_err(|_| format!("--addr: {text:?} is not an ip:port address"))?,
                );
            }
            "--source-dir" => source_dir = Some(PathBuf::from(value()?)),
            "--dict-dir" => dictionary_dir = Some(PathBuf::from(value()?)),
            other => return Err(format!("unknown argument {other}\n{USAGE}")),
        }
    }
    let index = index.ok_or_else(|| format!("--index is required\n{USAGE}"))?;
    let addr: SocketAddr = match addr {
        Some(addr) => addr,
        None => "127.0.0.1:8731"
            .parse()
            .expect("the default address is a literal"),
    };
    let mut config = ServerConfig::new(index.clone());
    if let Some(source_dir) = source_dir {
        config = config.with_source_dir(source_dir);
    }
    if let Some(dictionary_dir) = dictionary_dir {
        config = config.with_dictionary_dir(dictionary_dir);
    }
    let server =
        Server::bind(config, addr).map_err(|error| format!("cannot start the server: {error}"))?;
    let local = server
        .local_addr()
        .map_err(|error| format!("cannot read the bound address: {error}"))?;
    eprintln!(
        "sag2-server: serving {} on http://{local} (fast only; deep needs a configured judge)",
        index.display()
    );
    server
        .run()
        .map_err(|error| format!("server failed: {error}"))
}
