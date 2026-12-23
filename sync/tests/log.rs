// SPDX-License-Identifier: GPL-3.0-or-later
//! What a program's own log holds when it listens to everything.
use std::io::{Read, Write};
use std::sync::Mutex;
use hewn_sync::*;

struct All;
static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());
impl log::Log for All {
    fn enabled(&self, _: &log::Metadata) -> bool { true }
    fn log(&self, r: &log::Record) { LINES.lock().unwrap().push(format!("{} {} {}", r.level(), r.target(), r.args())); }
    fn flush(&self) {}
}

fn run(level: log::LevelFilter) -> Vec<String> {
    log::set_max_level(level);
    LINES.lock().unwrap().clear();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || for mut s in listener.incoming().flatten() {
        let mut b = [0; 4096]; let _ = s.read(&mut b);
        let _ = s.write_all(b"HTTP/1.1 401 X\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
    });
    let options = Options { allow_plain_http_to_this_computer: true, ..Options::default() };
    let result = Client::new(&address, "anna", &Secret::new("top-secret"), options).unwrap().collections();
    assert_eq!(result, Err(if level == log::LevelFilter::Trace { Error::PasswordInLog } else { Error::SignInRefused }));
    LINES.lock().unwrap().clone()
}

#[test]
fn r5_the_password_in_the_programs_log() {
    log::set_logger(&All).unwrap();
    for level in [log::LevelFilter::Debug, log::LevelFilter::Trace] {
        let lines = run(level);
        // "Basic YW5uYTp0b3Atc2VjcmV0", in rows of sixteen.
        let all: String = lines.iter().filter(|l| l.contains("ureq_proto")).filter_map(|l| l.rsplit_once("  ").map(|x| x.1.to_owned()).or(Some(l.clone()))).collect();
        assert!(!all.to_lowercase().contains("authorizat") && !all.contains("YW5uYTp0"), "{level}: the password is in the log");
    }
}
