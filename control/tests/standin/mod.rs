//! Stand-ins for trying Mission Control without the real GitHub: a
//! pretend GitHub that lets you choose who you are, and a real feedback
//! service with a few made-up reports.
#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::thread;

use hewn_feedback_server::store::Store;
use tiny_http::{Header, Response, Server};

pub const TEAM_KEY: &str = "stand-in-team-key-0123456789abcdef";

/// The accounts the pretend GitHub knows: name and number.
pub const ACCOUNTS: [(&str, u64); 5] = [("first-owner", 1), ("maintainer-mia", 2), ("support-sam", 3), ("contributor-kit", 4), ("new-person", 5)];

fn question(url: &str) -> HashMap<String, String> {
    hewn_control_server::fields(url.split_once('?').map_or("", |x| x.1))
}

/// Starts the pretend GitHub on `listen` and returns its address. A sign-in code is "name:number".
pub fn github(listen: &str) -> String {
    let server = Server::http(listen).unwrap();
    let at = format!("http://{}", server.server_addr());
    thread::spawn(move || {
        for mut r in server.incoming_requests() {
            let url = r.url().to_owned();
            let path = url.split('?').next().unwrap_or("").to_owned();
            let response = match path.as_str() {
                "/login/oauth/authorize" => {
                    let q = question(&url);
                    let (back, state) = (q.get("redirect_uri").cloned().unwrap_or_default(), q.get("state").cloned().unwrap_or_default());
                    let links: String = ACCOUNTS.iter().map(|(n, id)| format!("<li><a href=\"{back}?code={n}:{id}&state={state}\">{n}</a></li>")).collect();
                    Response::from_string(format!("<!doctype html><title>Pretend GitHub</title><h1>Pretend GitHub</h1><p>Who are you signing in as?</p><ul>{links}</ul>"))
                        .with_header(Header::from_bytes("Content-Type", "text/html; charset=utf-8").unwrap())
                }
                "/login/oauth/access_token" => {
                    let mut body = String::new();
                    r.as_reader().read_to_string(&mut body).unwrap();
                    let f = hewn_control_server::fields(&body);
                    let ok = f.get("client_id").is_some_and(|x| x == "client") && f.get("client_secret").is_some_and(|x| x == "secret");
                    let code = f.get("code").cloned().unwrap_or_default();
                    Response::from_string(if ok && code.contains(':') { format!("{{\"access_token\":\"{code}\"}}") } else { "{\"error\":\"bad_verification_code\"}".into() })
                }
                "/user" => {
                    let key = r.headers().iter().find(|h| h.field.equiv("Authorization")).map(|h| h.value.to_string()).unwrap_or_default();
                    match key.strip_prefix("Bearer ").and_then(|k| k.split_once(':')) {
                        Some((name, id)) => Response::from_string(format!("{{\"login\":\"{name}\",\"id\":{id}}}")),
                        None => Response::from_string("{}").with_status_code(401),
                    }
                }
                _ => Response::from_string("").with_status_code(404),
            };
            let _ = r.respond(response);
        }
    });
    at
}

/// The secret the sender of made-up report number `i` keeps.
pub fn secret(i: usize) -> String {
    format!("{i:064x}")
}

/// Starts a real feedback service in a fresh folder, with `count` made-up reports in it.
pub fn feedback(name: &str, count: usize) -> String {
    let dir = std::env::temp_dir().join(format!("hewn-control-standin-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let server = Arc::new(Server::http("127.0.0.1:0").unwrap());
    let at = format!("http://{}", server.server_addr());
    let service = hewn_feedback_server::Service {
        store: Mutex::new(Store::open(&dir, 100).unwrap()),
        limit: Mutex::new(hewn_feedback_server::Limit::new(100)),
        ask_limit: Mutex::new(hewn_feedback_server::Limit::new(100)),
        picture_limit: Mutex::new(hewn_feedback_server::PictureLimits::new(100, 100)),
        team_key: Some(TEAM_KEY.into()),
    };
    thread::spawn(move || service.serve(&server));
    let samples = [
        ("problem", "files", "Files does not show a new folder until I reload", "I made a folder in Documents and it did not appear. After pressing F5 it was there.", "The folder appears at once."),
        ("idea", "settings", "Let me search inside the firewall rules", "There are many rules and I look for one by its port.", ""),
        ("problem", "desktop", "<b>Night light</b> stays on after sunrise", "Write to me at someone@example.org, see https://example.org/shot", "It turns off at sunrise."),
        ("problem", "terminal", "Paste with the middle mouse button does nothing", "Selecting text and pressing the wheel pastes nothing.", "The selected text is pasted."),
    ];
    for (i, (kind, about, title, happened, expected)) in samples.iter().cycle().take(count).enumerate() {
        let mut body = serde_json::json!({
            "format": 4, "status_key": hewn_feedback_server::key_of(&secret(i)), "type": kind, "about": about, "title": title, "happened": happened, "expected": expected,
            "details": [{"name": "versions", "text": "Hewn OS 1.0.0-dev\nKernel 6.12"}, {"name": "computer", "text": "4 processors, 8 GB memory"}],
            "language": "en", "attempt": format!("{i:032x}")
        });
        // The first made-up report comes with two screenshots.
        if i == 0 {
            use hewn_feedback_server::picture::{sample, to_base64};
            body["pictures"] = serde_json::json!([to_base64(&sample(320, 200)), to_base64(&sample(200, 320))]);
            body["texts"] = serde_json::json!([{"name": "user-dirs.dirs", "text": "XDG_DOCUMENTS_DIR=\"$HOME/Documents\"\n<b>not markup</b>\n"}]);
        }
        ureq::post(&format!("{at}/v1/reports")).set("Content-Type", "application/json").send_string(&body.to_string()).unwrap();
    }
    at
}
