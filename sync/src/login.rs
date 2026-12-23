// SPDX-License-Identifier: GPL-3.0-or-later
//! Nextcloud's sign-in in the web browser (Login Flow v2). The person signs
//! in on the server's own page, with any second step it asks for, and the
//! program gets a password of its own that can be taken back in Nextcloud's
//! settings. It never sees the person's real password.

use url::Url;

use crate::address;
use crate::error::{Error, Result};
use crate::http::{Answer, Call, Http, Options, Secret, check};

/// A sign-in under way.
pub struct BrowserSignIn {
    http: Http,
    page: Url,
    poll: Url,
    token: Secret,
}

/// What to keep: the server and the name in the settings, the password in
/// the keyring.
#[derive(Debug, Clone)]
pub struct SignedIn {
    /// Give this to [`Client::new`](crate::Client::new) as the address.
    pub address: String,
    pub user: String,
    pub app_password: Secret,
}

impl BrowserSignIn {
    /// `NotFound` or `BadAnswer`: this server is not Nextcloud, ask for a
    /// name and password instead.
    pub fn start(address: &str, options: Options) -> Result<Self> {
        let home = address::typed(address, options.allow_plain_http_to_this_computer)?;
        let http = Http::new(home, None, options);
        let start = http.home().join("index.php/login/v2").map_err(|_| Error::Address("it is not a web address"))?;
        let answer = http.send(&start, &Call { method: "POST", ..Call::default() })?;
        check(answer.status)?;
        let json = json(&answer)?;
        let text = |v: &serde_json::Value| v.as_str().map(str::to_owned).ok_or(Error::BadAnswer("no sign-in offered"));
        let page = http.resolve(&answer.url, &text(&json["login"])?)?;
        let poll = http.resolve(&answer.url, &text(&json["poll"]["endpoint"])?)?;
        let token = Secret::new(text(&json["poll"]["token"])?);
        Ok(Self { http, page, poll, token })
    }

    /// The page to open in the web browser. It is on the server the person
    /// typed. Treat it as private: whoever opens it can finish the sign-in.
    pub fn page(&self) -> &str {
        self.page.as_str()
    }

    /// Asks whether the person has finished; `None`: not yet, or they closed
    /// the page: Nextcloud does not tell the two apart, so offer a way to
    /// stop waiting. Ask every few seconds; the server gives up after twenty minutes. The answer comes
    /// only once, so store it at once.
    pub fn finished(&self) -> Result<Option<SignedIn>> {
        // The token is made of letters and digits; anything else is encoded.
        let body: String = url::form_urlencoded::Serializer::new(String::new()).append_pair("token", self.token.reveal()).finish();
        let headers = vec![("Content-Type", "application/x-www-form-urlencoded".to_owned())];
        let answer = self.http.send(&self.poll, &Call { method: "POST", headers, body: body.into_bytes() })?;
        if answer.status == 404 {
            return Ok(None);
        }
        check(answer.status)?;
        let json = json(&answer)?;
        let text = |name: &str| json[name].as_str().filter(|t| !t.is_empty()).ok_or(Error::BadAnswer("an incomplete sign-in"));
        // This answer comes only once, so it must not be lost over the name
        // the server has for itself: some are set up with an old one. The
        // address the sign-in went through works.
        let named = json["server"].as_str().and_then(|s| self.http.resolve(&answer.url, s).ok());
        let address = named.unwrap_or_else(|| self.http.home().clone());
        Ok(Some(SignedIn { address: address.into(), user: text("loginName")?.to_owned(), app_password: Secret::new(text("appPassword")?) }))
    }
}

fn json(answer: &Answer) -> Result<serde_json::Value> {
    serde_json::from_slice(&answer.body).map_err(|_| Error::BadAnswer("not a sign-in"))
}
