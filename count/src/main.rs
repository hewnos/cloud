//! hewn-count-server: counts page views of Hewn's website on the server.
//!
//! Settings come from the environment:
//!   HEWN_COUNT_LISTEN   where the web server's request lines arrive, UDP (127.0.0.1:8790)
//!   HEWN_COUNT_HOST     the site that is counted (hewnos.com)
//!   HEWN_COUNT_SERVICE  the analytics service's address (none: nothing is passed on)
//!   HEWN_COUNT_SITE     the site's number at the analytics service
//!   HEWN_COUNT_TOKEN    the analytics service's access token (none: no places are passed on)
//!   HEWN_COUNT_PLACES   the list of places, DB-IP's free city list (none: no places are looked up)

use std::env;
use std::net::UdpSocket;
use std::process::ExitCode;
use std::sync::mpsc;
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use hewn_count_server::places::Places;
use hewn_count_server::{Salt, send, view};

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn run() -> Result<(), String> {
    if let Some(arg) = env::args().nth(1) {
        if arg == "--version" {
            println!("hewn-count-server {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        return Err(format!("unknown option: {arg}. Settings come from the environment; see the README."));
    }
    let listen = env::var("HEWN_COUNT_LISTEN").unwrap_or("127.0.0.1:8790".into());
    let host = env::var("HEWN_COUNT_HOST").unwrap_or("hewnos.com".into());
    let service = env::var("HEWN_COUNT_SERVICE").ok().filter(|s| !s.is_empty());
    let site: u32 = match env::var("HEWN_COUNT_SITE") {
        Ok(s) => s.parse().map_err(|_| format!("HEWN_COUNT_SITE is not a number: {s}"))?,
        Err(_) => 0,
    };
    if service.as_ref().is_some_and(|s| !s.starts_with("https://")) {
        return Err("HEWN_COUNT_SERVICE must start with https://".into());
    }
    if service.is_some() && site == 0 {
        return Err("HEWN_COUNT_SITE is missing".into());
    }
    let token = env::var("HEWN_COUNT_TOKEN").ok().filter(|t| !t.is_empty());
    let places = match env::var("HEWN_COUNT_PLACES").ok().filter(|p| !p.is_empty()) {
        Some(path) => Places::open(std::path::Path::new(&path))?,
        None => Places::none(),
    };
    eprintln!("hewn-count-server: {}", if token.is_some() { "places are passed on when the list knows them" } else { "no token, so no places are passed on" });
    let socket = UdpSocket::bind(&listen).map_err(|e| format!("cannot listen on {listen}: {e}"))?;
    eprintln!("hewn-count-server: listening on {listen}, counting {host}, {}", if service.is_some() { "passing views on" } else { "passing nothing on (no service set)" });

    // Views wait in a short line; when the service is slow, new ones are dropped, never the website.
    let (line, waiting) = mpsc::sync_channel(500);
    thread::spawn(move || {
        let mut failed = 0u64;
        let mut first = true;
        for v in waiting {
            let Some(service) = &service else { continue };
            let sent = send(service, site, token.as_deref(), &v);
            if sent.is_ok() && first {
                first = false;
                eprintln!("hewn-count-server: the first view since the start was passed on");
            }
            if let Err(e) = sent {
                failed += 1;
                // One line now and then, and never the view itself.
                if failed.is_power_of_two() {
                    eprintln!("hewn-count-server: {e} ({failed} views not passed on so far)");
                }
            }
        }
    });

    let mut salt = Salt::new(now());
    let mut buffer = vec![0u8; 65_536];
    loop {
        let Ok(n) = socket.recv(&mut buffer) else { continue };
        let Ok(text) = std::str::from_utf8(&buffer[..n]) else { continue };
        for l in text.lines() {
            if let Some(v) = view(l, &host, &mut salt, &places, now()) {
                let _ = line.try_send(v);
            }
        }
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("hewn-count-server: {e}");
            ExitCode::FAILURE
        }
    }
}
