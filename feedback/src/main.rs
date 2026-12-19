//! hewn-feedback-server: receives reports from Hewn Feedback.
//!
//! Settings come from the environment:
//!   HEWN_FEEDBACK_LISTEN      address to listen on (127.0.0.1:8787)
//!   HEWN_FEEDBACK_DIR         where reports are kept (/var/lib/hewn-feedback)
//!   HEWN_FEEDBACK_PER_MINUTE  reports taken in a minute, from everyone together (30)
//!   HEWN_FEEDBACK_PER_DAY     reports kept in a day (2000)
//!   HEWN_FEEDBACK_ASKS_PER_MINUTE      questions about reports and deletions in a minute (120)
//!   HEWN_FEEDBACK_PICTURES_PER_MINUTE  reports with pictures or text files taken in a minute (6)
//!   HEWN_FEEDBACK_PICTURES_PER_DAY     reports with pictures or text files taken in a day (200)
//!   HEWN_FEEDBACK_TEAM_KEY    the key of the team's page, 32 characters or more (none: no team addresses)

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::thread;

use hewn_feedback_server::store::Store;
use hewn_feedback_server::{Limit, PictureLimits, Service};

fn setting<T: std::str::FromStr>(name: &str, default: T) -> Result<T, String> {
    match env::var(name) {
        Ok(v) => v.parse().map_err(|_| format!("{name} is not understood: {v}")),
        Err(_) => Ok(default),
    }
}

fn run() -> Result<(), String> {
    if let Some(arg) = env::args().nth(1) {
        if arg == "--version" {
            println!("hewn-feedback-server {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        return Err(format!("unknown option: {arg}. Settings come from the environment; see the README."));
    }
    let listen = setting("HEWN_FEEDBACK_LISTEN", "127.0.0.1:8787".to_owned())?;
    let dir: PathBuf = setting("HEWN_FEEDBACK_DIR", PathBuf::from("/var/lib/hewn-feedback"))?;
    let per_minute = setting("HEWN_FEEDBACK_PER_MINUTE", 30u32)?;
    let per_day = setting("HEWN_FEEDBACK_PER_DAY", 2000usize)?;
    let ask_per_minute = setting("HEWN_FEEDBACK_ASKS_PER_MINUTE", 120u32)?;
    let pictures_per_minute = setting("HEWN_FEEDBACK_PICTURES_PER_MINUTE", 6u32)?;
    let pictures_per_day = setting("HEWN_FEEDBACK_PICTURES_PER_DAY", 200u32)?;

    let team_key = env::var("HEWN_FEEDBACK_TEAM_KEY").ok().filter(|k| !k.is_empty());
    if team_key.as_ref().is_some_and(|k| k.len() < 32) {
        return Err("HEWN_FEEDBACK_TEAM_KEY is shorter than 32 characters".into());
    }
    let store = Store::open(&dir, per_day).map_err(|e| format!("cannot use {}: {e}", dir.display()))?;
    let server = tiny_http::Server::http(&listen).map_err(|e| format!("cannot listen on {listen}: {e}"))?;
    let server = Arc::new(server);
    let service = Arc::new(Service { store: Mutex::new(store), limit: Mutex::new(Limit::new(per_minute)), ask_limit: Mutex::new(Limit::new(ask_per_minute)), picture_limit: Mutex::new(PictureLimits::new(pictures_per_minute, pictures_per_day)), team_key });
    eprintln!("hewn-feedback-server: listening on {listen}, keeping reports in {}", dir.display());

    let workers: Vec<_> = (0..4)
        .map(|_| {
            let (server, service) = (server.clone(), service.clone());
            thread::spawn(move || service.serve(&server))
        })
        .collect();
    // Once at the start and then every hour: pictures and text files of
    // reports handled long enough ago are removed.
    let keeper = service.clone();
    thread::spawn(move || {
        loop {
            match keeper.store.lock().unwrap().prune(hewn_feedback_server::store::now()) {
                Ok(0) => {}
                Ok(n) => eprintln!("hewn-feedback-server: removed the pictures and text files of {n} handled reports"),
                Err(e) => eprintln!("hewn-feedback-server: could not remove old pictures and text files: {e}"),
            }
            thread::sleep(std::time::Duration::from_secs(3600));
        }
    });
    for w in workers {
        let _ = w.join();
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("hewn-feedback-server: {e}");
            ExitCode::FAILURE
        }
    }
}
