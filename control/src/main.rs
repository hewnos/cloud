//! hewn-control-server: Hewn Mission Control.
//!
//! Settings come from the environment:
//!   HEWN_CONTROL_LISTEN         address to listen on (127.0.0.1:8789)
//!   HEWN_CONTROL_DIR            where the list of people, marks and the activity record are kept (/var/lib/hewn-control)
//!   HEWN_CONTROL_PUBLIC         this page's own address, such as https://control.hewnos.com (needed)
//!   HEWN_CONTROL_OWNER          the GitHub account that is always an owner (needed)
//!   HEWN_CONTROL_GITHUB_ID      the client ID of this page's GitHub OAuth app (needed)
//!   HEWN_CONTROL_GITHUB_SECRET  its client secret (needed)
//!   HEWN_CONTROL_FEEDBACK       the feedback service's address (http://127.0.0.1:8787)
//!   HEWN_CONTROL_FEEDBACK_KEY   the key of its team addresses, the same as its HEWN_FEEDBACK_TEAM_KEY (needed)
//!   HEWN_CONTROL_CHECKS         the services to watch, as Name=address;Name=address
//!   HEWN_CONTROL_GITHUB, HEWN_CONTROL_GITHUB_API  GitHub's own addresses, for trying this out against a stand-in

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::thread;

use hewn_control_server::{Service, Settings};

fn needed(name: &str) -> Result<String, String> {
    env::var(name).ok().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty()).ok_or(format!("{name} is not set"))
}

fn or(name: &str, default: &str) -> String {
    needed(name).unwrap_or(default.to_owned())
}

fn run() -> Result<(), String> {
    if let Some(arg) = env::args().nth(1) {
        if arg == "--version" {
            println!("hewn-control-server {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        return Err(format!("unknown option: {arg}. Settings come from the environment; see the README."));
    }
    let listen = or("HEWN_CONTROL_LISTEN", "127.0.0.1:8789");
    let dir = PathBuf::from(or("HEWN_CONTROL_DIR", "/var/lib/hewn-control"));
    let owner = needed("HEWN_CONTROL_OWNER")?;
    let checks = or("HEWN_CONTROL_CHECKS", "")
        .split(';')
        .filter_map(|c| c.split_once('='))
        .map(|(n, a)| (n.trim().to_owned(), a.trim().to_owned()))
        .filter(|(n, a)| !n.is_empty() && (a.starts_with("http://") || a.starts_with("https://")))
        .collect();
    let settings = Settings {
        public: needed("HEWN_CONTROL_PUBLIC")?.trim_end_matches('/').to_owned(),
        github: or("HEWN_CONTROL_GITHUB", "https://github.com").trim_end_matches('/').to_owned(),
        github_api: or("HEWN_CONTROL_GITHUB_API", "https://api.github.com").trim_end_matches('/').to_owned(),
        client_id: needed("HEWN_CONTROL_GITHUB_ID")?,
        client_secret: needed("HEWN_CONTROL_GITHUB_SECRET")?,
        feedback: or("HEWN_CONTROL_FEEDBACK", "http://127.0.0.1:8787"),
        feedback_key: needed("HEWN_CONTROL_FEEDBACK_KEY")?,
        checks,
    };
    let service = Service::open(settings, &dir, &owner).map_err(|e| format!("cannot use {}: {e}", dir.display()))?;
    let server = tiny_http::Server::http(&listen).map_err(|e| format!("cannot listen on {listen}: {e}"))?;
    let (server, service) = (Arc::new(server), Arc::new(service));
    eprintln!("hewn-control-server: listening on {listen}");
    let workers: Vec<_> = (0..4)
        .map(|_| {
            let (server, service) = (server.clone(), service.clone());
            thread::spawn(move || service.serve(&server))
        })
        .collect();
    for w in workers {
        let _ = w.join();
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("hewn-control-server: {e}");
            ExitCode::FAILURE
        }
    }
}
