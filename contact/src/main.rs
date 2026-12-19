//! hewn-contact-server: takes the website's contact form and hands it to Postal.
//!
//! Settings come from the environment:
//!   HEWN_CONTACT_POSTAL_URL   the Postal server, such as https://postal.example.org (needed)
//!   HEWN_CONTACT_POSTAL_KEY   a key of one of its mail servers, for X-Server-API-Key (needed)
//!   HEWN_CONTACT_FROM         the address the mail is sent from (needed)
//!   HEWN_CONTACT_TO           the mailbox that receives it (needed)
//!   HEWN_CONTACT_SITE         the website people are sent back to (https://hewnos.com)
//!   HEWN_CONTACT_LISTEN       address to listen on (127.0.0.1:8788)
//!   HEWN_CONTACT_PER_MINUTE   messages in a minute, from everyone together (5)
//!   HEWN_CONTACT_PER_DAY      messages in a day (200)

use std::env;
use std::process::ExitCode;
use std::sync::Arc;
use std::thread;

use hewn_contact_server::{Limit, Postal, Service};

fn needed(name: &str) -> Result<String, String> {
    env::var(name).ok().filter(|v| !v.trim().is_empty()).ok_or(format!("{name} is not set"))
}

fn number(name: &str, default: u32) -> Result<u32, String> {
    match env::var(name) {
        Ok(v) => v.parse().map_err(|_| format!("{name} is not understood: {v}")),
        Err(_) => Ok(default),
    }
}

fn run() -> Result<(), String> {
    if let Some(arg) = env::args().nth(1) {
        if arg == "--version" {
            println!("hewn-contact-server {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        return Err(format!("unknown option: {arg}. Settings come from the environment; see the README."));
    }
    let postal = Postal {
        url: needed("HEWN_CONTACT_POSTAL_URL")?,
        key: needed("HEWN_CONTACT_POSTAL_KEY")?,
        from: needed("HEWN_CONTACT_FROM")?,
        to: needed("HEWN_CONTACT_TO")?,
    };
    let site = env::var("HEWN_CONTACT_SITE").unwrap_or("https://hewnos.com".into()).trim_end_matches('/').to_owned();
    let listen = env::var("HEWN_CONTACT_LISTEN").unwrap_or("127.0.0.1:8788".into());
    let limit = Limit::new(number("HEWN_CONTACT_PER_MINUTE", 5)?, number("HEWN_CONTACT_PER_DAY", 200)?);

    let server = Arc::new(tiny_http::Server::http(&listen).map_err(|e| format!("cannot listen on {listen}: {e}"))?);
    eprintln!("hewn-contact-server: listening on {listen}, handing mail to {}", postal.url);
    let service = Arc::new(Service::new(postal, limit, site));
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
            eprintln!("hewn-contact-server: {e}");
            ExitCode::FAILURE
        }
    }
}
