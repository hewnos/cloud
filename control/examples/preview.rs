//! Mission Control to look at, with nothing real behind it: a pretend
//! GitHub where you choose who you are, and made-up reports.
//!
//!   cargo run --example preview -- 192.0.2.10
//!
//! Then open http://THAT-ADDRESS:8790/. Nothing here reaches the real
//! GitHub or the real feedback service.

#[path = "../tests/standin/mod.rs"]
mod standin;

use std::sync::Arc;
use std::thread;

use hewn_control_server::{Service, Settings};

fn main() {
    let host = std::env::args().nth(1).unwrap_or("127.0.0.1".into());
    standin::github("0.0.0.0:8791");
    let github = format!("http://{host}:8791");
    let feedback = standin::feedback("preview", 7);
    let dir = std::env::temp_dir().join(format!("hewn-control-preview-{}", std::process::id()));
    let settings = Settings {
        public: format!("http://{host}:8790"),
        github: github.clone(),
        github_api: "http://127.0.0.1:8791".into(),
        client_id: "client".into(),
        client_secret: "secret".into(),
        feedback: feedback.clone(),
        feedback_key: standin::TEAM_KEY.into(),
        checks: vec![
            ("Website".into(), "https://hewnos.com/".into()),
            ("Feedback".into(), "https://hewnos.com/v1/health".into()),
            ("Contact form".into(), "https://hewnos.com/contact/".into()),
            ("Packages".into(), "https://packages.hewnos.com/".into()),
            ("A service that is down (made up)".into(), "http://127.0.0.1:9/".into()),
        ],
    };
    let service = Arc::new(Service::open(settings, &dir, "first-owner").unwrap());
    let server = Arc::new(tiny_http::Server::http("0.0.0.0:8790").unwrap());
    println!("Mission Control preview: http://{host}:8790/");
    let workers: Vec<_> = (0..4)
        .map(|_| {
            let (server, service) = (server.clone(), service.clone());
            thread::spawn(move || service.serve(&server))
        })
        .collect();
    for w in workers {
        let _ = w.join();
    }
}
