// SPDX-License-Identifier: GPL-3.0-or-later
//! Lists what an account has. Signs in through the browser (Nextcloud), or
//! with a name given as the second argument and the password on standard
//! input:
//!
//!     cargo run --example look -- cloud.example.com
//!     cargo run --example look -- cloud.example.com anna < password-file
//!
//! `HEWN_SYNC_PLAIN=1` allows plain http to this computer, for the test bed.

use std::time::Duration;

use hewn_sync::*;

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let address = args.next().expect("the server's address");
    let options = Options { allow_plain_http_to_this_computer: std::env::var_os("HEWN_SYNC_PLAIN").is_some(), program: "Hewn sync example".into(), ..Options::default() };
    let (address, user, password) = match args.next() {
        Some(user) => {
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)?;
            (address, user, Secret::new(line.trim_end_matches('\n')))
        }
        None => {
            let sign_in = BrowserSignIn::start(&address, options.clone())?;
            println!("Open this page and sign in:\n{}", sign_in.page());
            let done = loop {
                std::thread::sleep(Duration::from_secs(2));
                if let Some(done) = sign_in.finished()? {
                    break done;
                }
            };
            (done.address, done.user, done.app_password)
        }
    };
    for c in Client::new(&address, &user, &password, options)?.collections()? {
        println!("{:?}: {:?} {} events {} tasks {} read only {}", c.collection_type, c.name, c.color.unwrap_or_default(), c.events, c.tasks, c.read_only);
    }
    Ok(())
}
