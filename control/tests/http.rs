//! Mission Control end to end: a pretend GitHub, a real feedback
//! service, and a browser that keeps cookies by hand.

mod standin;

use std::sync::Arc;
use std::thread;

use hewn_control_server::{Service, Settings};

struct Running {
    at: String,
    feedback: String,
}

fn start(name: &str, reports: usize) -> Running {
    let github = standin::github("127.0.0.1:0");
    let feedback = standin::feedback(name, reports);
    let server = Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
    let at = format!("http://{}", server.server_addr());
    let dir = std::env::temp_dir().join(format!("hewn-control-http-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let settings = Settings {
        public: at.clone(),
        github: github.clone(),
        github_api: github,
        client_id: "client".into(),
        client_secret: "secret".into(),
        feedback: feedback.clone(),
        feedback_key: standin::TEAM_KEY.into(),
        checks: vec![("Feedback".into(), format!("{feedback}/v1/health")), ("Nothing there".into(), "http://127.0.0.1:9/".into())],
    };
    let service = Service::open(settings, &dir, "first-owner").unwrap();
    thread::spawn(move || service.serve(&server));
    Running { at, feedback }
}

/// A browser: remembers cookies, does not follow redirects.
#[derive(Default)]
struct Browser {
    cookies: Vec<(String, String)>,
    /// The form secret of the last page that had one.
    form: String,
}

struct Page {
    status: u16,
    location: String,
    body: String,
}

impl Browser {
    fn go(&mut self, r: &Running, method: &str, path: &str, form: &[(&str, &str)]) -> Page {
        let agent = ureq::AgentBuilder::new().redirects(0).build();
        let cookie = self.cookies.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("; ");
        let request = agent.request(method, &format!("{}{path}", r.at)).set("Cookie", &cookie);
        let mut all: Vec<(&str, &str)> = form.to_vec();
        if !form.iter().any(|(k, _)| *k == "form") {
            all.push(("form", &self.form));
        }
        let answer = match if method == "POST" { request.send_form(&all) } else { request.call() } {
            Ok(a) | Err(ureq::Error::Status(_, a)) => a,
            Err(e) => panic!("{e}"),
        };
        for c in answer.all("set-cookie") {
            let (k, v) = c.split(';').next().unwrap().split_once('=').unwrap();
            self.cookies.retain(|(name, _)| name != k);
            if !v.is_empty() {
                self.cookies.push((k.to_owned(), v.to_owned()));
            }
        }
        let status = answer.status();
        let location = answer.header("location").unwrap_or("").to_owned();
        let body = answer.into_string().unwrap();
        if let Some(i) = body.find("name=\"form\" value=\"") {
            self.form = body[i + 19..].split('"').next().unwrap().to_owned();
        }
        Page { status, location, body }
    }

    fn get(&mut self, r: &Running, path: &str) -> Page {
        self.go(r, "GET", path, &[])
    }

    fn post(&mut self, r: &Running, path: &str, form: &[(&str, &str)]) -> Page {
        self.go(r, "POST", path, form)
    }

    /// Goes to GitHub and comes back as `name`.
    fn sign_in(&mut self, r: &Running, name: &str) -> Page {
        let id = standin::ACCOUNTS.iter().find(|(n, _)| *n == name).unwrap().1;
        self.sign_in_as(r, name, id)
    }

    fn sign_in_as(&mut self, r: &Running, name: &str, id: u64) -> Page {
        let out = self.get(r, "/sign-in");
        assert_eq!(out.status, 303);
        assert!(out.location.contains("/login/oauth/authorize?client_id=client&redirect_uri=http%3A%2F%2F127.0.0.1"));
        let state = out.location.rsplit("state=").next().unwrap().to_owned();
        let back = self.get(r, &format!("/sign-in/back?code={name}:{id}&state={state}"));
        if back.status == 303 {
            assert_eq!(back.location, "/");
            return self.get(r, "/");
        }
        back
    }
}

fn first_report(page: &str) -> String {
    let i = page.find("/reports/HF-").unwrap();
    page[i + 9..i + 18].to_owned()
}

#[test]
fn nobody_gets_in_without_signing_in_and_being_in_the_list() {
    let r = start("outside", 2);
    let mut b = Browser::default();
    let page = b.get(&r, "/");
    assert!(page.status == 200 && page.body.contains("Sign in with GitHub") && !page.body.contains("HF-"));
    for path in ["/reports", "/reports?show=all", "/people", "/activity", "/reports/HF-222222"] {
        let p = b.get(&r, path);
        assert!(p.status == 303 && p.location == "/", "{path}");
    }
    assert_eq!(b.post(&r, "/people/set", &[("name", "new-person"), ("level", "owner")]).status, 303);

    // A sign-in that did not start here, or that comes back to another browser.
    assert_eq!(b.get(&r, "/sign-in/back?code=first-owner:1&state=abc").status, 400);
    let out = b.get(&r, "/sign-in");
    let state = out.location.rsplit("state=").next().unwrap().to_owned();
    assert_eq!(Browser::default().get(&r, &format!("/sign-in/back?code=first-owner:1&state={state}")).status, 400);

    // Signed in, but not in the list: sees nothing, can ask.
    let page = b.sign_in(&r, "new-person");
    assert!(page.body.contains("You are not in the list yet") && !page.body.contains("Services"));
    assert_eq!(b.get(&r, "/reports").status, 303);
    assert_eq!(b.post(&r, "/people/set", &[("name", "new-person"), ("level", "owner")]).status, 303);
    assert_eq!(b.post(&r, "/ask", &[("note", "I test <hardware>")]).status, 303);
    assert!(b.get(&r, "/").body.contains("Your request is waiting"));

    // The owner sees the request and lets them in as support.
    let mut owner = Browser::default();
    let page = owner.sign_in(&r, "first-owner");
    assert!(page.body.contains("1</strong> person is asking"));
    let people = owner.get(&r, "/people");
    assert!(people.body.contains("I test &lt;hardware&gt;") && !people.body.contains("<hardware>"));
    assert_eq!(owner.post(&r, "/people/set", &[("name", "new-person"), ("level", "support")]).location, "/people");

    // Their old session ended with the change; signing in again lets them in.
    assert!(b.get(&r, "/").body.contains("Sign in with GitHub"));
    let page = b.sign_in(&r, "new-person");
    assert!(page.body.contains("Your level: Support"));
    // The same name under another GitHub account number stays out.
    assert_eq!(Browser::default().sign_in_as(&r, "new-person", 99).status, 403);

    // Taken out again: the open page stops working at once.
    assert_eq!(owner.post(&r, "/people/remove", &[("name", "new-person")]).status, 303);
    assert_eq!(b.get(&r, "/reports").status, 303);
    // The first owner cannot be changed or removed.
    assert_eq!(owner.post(&r, "/people/remove", &[("name", "first-owner")]).status, 400);
    assert_eq!(owner.post(&r, "/people/set", &[("name", "first-owner"), ("level", "contributor")]).status, 400);
    let log = owner.get(&r, "/activity").body;
    assert!(log.contains("gave new-person the level support") && log.contains("took new-person out of the list") && log.contains("asked to be let in"));
}

#[test]
fn each_level_does_what_it_may_and_no_more() {
    let r = start("levels", 3);
    let mut owner = Browser::default();
    owner.sign_in(&r, "first-owner");
    for (name, level) in [("maintainer-mia", "maintainer"), ("support-sam", "support"), ("contributor-kit", "contributor")] {
        assert_eq!(owner.post(&r, "/people/set", &[("name", name), ("level", level)]).status, 303);
    }

    // A contributor sees the services and nothing of the reports.
    let mut kit = Browser::default();
    let page = kit.sign_in(&r, "contributor-kit");
    assert!(page.body.contains("Services") && page.body.contains("Running") && page.body.contains("Problem"));
    assert!(page.body.contains("One service does not answer") && !page.body.contains("Feedback reports") && !page.body.contains(">Reports<"));
    assert_eq!(kit.get(&r, "/reports").status, 403);
    assert_eq!(kit.get(&r, "/people").status, 403);
    assert_eq!(kit.get(&r, "/activity").status, 403);

    // Support reads, marks and notes, but does not delete.
    let mut sam = Browser::default();
    let page = sam.sign_in(&r, "support-sam");
    assert!(page.body.contains("<b>3</b><span>New</span>"));
    let list = sam.get(&r, "/reports");
    assert!(list.body.contains("&lt;b&gt;Night light&lt;/b&gt;") && !list.body.contains("<b>Night light"));
    assert!(list.body.contains("class=\"flag\""));
    let name = first_report(&list.body);
    let one = sam.get(&r, &format!("/reports/{name}"));
    assert!(one.status == 200 && one.body.contains("Hewn OS 1.0.0-dev") && !one.body.contains("Delete this report"));
    assert_eq!(sam.post(&r, &format!("/reports/{name}/state"), &[("state", "open")]).status, 303);
    assert_eq!(sam.post(&r, &format!("/reports/{name}/note"), &[("text", "Asked <them> for the model.\nSecond line")]).status, 303);
    let one = sam.get(&r, &format!("/reports/{name}"));
    assert!(one.body.contains("Asked &lt;them&gt; for the model.<br>Second line") && one.body.contains("support-sam"));
    assert!(sam.get(&r, "/reports?show=open").body.contains(&name));
    assert!(!sam.get(&r, "/reports?show=new").body.contains(&name));

    // The sender is told the state and the reply, and never the team's notes.
    assert!(one.body.contains("The sender can see this report"));
    assert_eq!(sam.post(&r, &format!("/reports/{name}/reply"), &[("reply", "Thanks. <Fixed> in the next update.")]).status, 303);
    assert_eq!(sam.post(&r, &format!("/reports/{name}/reply"), &[("reply", &"x".repeat(501))]).status, 400);
    assert!(sam.get(&r, &format!("/reports/{name}")).body.contains("Thanks. &lt;Fixed&gt; in the next update.</textarea>"));
    let secrets: Vec<String> = (0..3).map(standin::secret).collect();
    let told = ureq::post(&format!("{}/v1/reports/status", r.feedback)).set("Content-Type", "application/json").send_string(&serde_json::json!({"secrets": secrets}).to_string()).unwrap().into_string().unwrap();
    assert!(told.contains(&format!("\"reference\":\"{name}\"")) && told.contains("\"state\":\"open\"") && told.contains("Thanks. <Fixed> in the next update."), "{told}");
    assert!(!told.contains("Asked") && told.matches("\"state\":\"new\"").count() == 2, "{told}");
    // Screenshots are shown on the report they came with, to the team only.
    let names: Vec<String> = list.body.match_indices("href=\"/reports/HF-").map(|(i, _)| list.body[i + 15..i + 24].to_owned()).collect();
    let shown: Vec<&String> = names.iter().filter(|n| sam.get(&r, &format!("/reports/{n}")).body.contains("Screenshots</h2>")).collect();
    assert_eq!(shown.len(), 1, "{names:?}");
    let with = shown[0].clone();
    let page = sam.get(&r, &format!("/reports/{with}")).body;
    assert!(page.contains(&format!("<img src=\"/reports/{with}/pictures/2\" alt=\"Screenshot 2 of 2\"")) && !page.contains("pictures/3"));
    assert!(page.contains("Text file: user-dirs.dirs</summary><pre>XDG_DOCUMENTS_DIR=&quot;$HOME/Documents&quot;\n&lt;b&gt;not markup&lt;/b&gt;"), "{page}");
    let png = sam.get(&r, &format!("/reports/{with}/pictures/1"));
    assert!(png.status == 200 && png.body.contains("PNG") && png.body.contains("IHDR"));
    for path in ["pictures/3", "pictures/0", "pictures/x", "pictures/1/2"] {
        assert_eq!(sam.get(&r, &format!("/reports/{with}/{path}")).status, 404, "{path}");
    }
    assert_eq!(kit.get(&r, &format!("/reports/{with}/pictures/1")).status, 403);
    assert!(!Browser::default().get(&r, &format!("/reports/{with}/pictures/1")).body.contains("IHDR"));
    assert_eq!(sam.get(&r, &format!("/reports/{name}/delete")).status, 403);
    assert_eq!(sam.post(&r, &format!("/reports/{name}/delete"), &[]).status, 403);
    assert_eq!(sam.post(&r, "/people/set", &[("name", "support-sam"), ("level", "owner")]).status, 403);
    assert_eq!(sam.get(&r, "/reports/HF-222222").status, 404);
    assert_eq!(sam.post(&r, "/reports/HF-222222/state", &[("state", "done")]).status, 404);

    // A button pressed without the page's own secret does nothing.
    assert_eq!(sam.post(&r, &format!("/reports/{name}/state"), &[("state", "done"), ("form", "guess")]).status, 403);
    assert!(sam.get(&r, "/reports?show=open").body.contains(&name));

    // A maintainer deletes, after being asked once more.
    let mut mia = Browser::default();
    mia.sign_in(&r, "maintainer-mia");
    assert!(mia.get(&r, &format!("/reports/{name}/delete")).body.contains("This cannot be undone"));
    assert_eq!(mia.post(&r, &format!("/reports/{name}/delete"), &[]).location, "/reports?show=all");
    assert_eq!(mia.get(&r, &format!("/reports/{name}")).status, 404);
    let left: serde_json::Value = serde_json::from_str(
        &ureq::get(&format!("{}/team/reports", r.feedback)).set("Authorization", &format!("Bearer {}", standin::TEAM_KEY)).call().unwrap().into_string().unwrap(),
    )
    .unwrap();
    assert_eq!(left.as_array().unwrap().len(), 2, "the feedback service deleted it");
    assert_eq!(mia.get(&r, "/people").status, 403);

    // Signing out ends it.
    assert_eq!(mia.post(&r, "/sign-out", &[]).status, 303);
    assert_eq!(mia.get(&r, "/reports").status, 303);
    assert!(owner.get(&r, "/activity").body.contains(&format!("deleted {name}")));
}

#[test]
fn pages_carry_the_guards() {
    let r = start("guards", 0);
    let a = ureq::get(&format!("{}/", r.at)).call().unwrap();
    assert!(a.header("content-security-policy").unwrap().contains("default-src 'none'"));
    assert_eq!(a.header("cache-control"), Some("no-store"));
    assert_eq!(a.header("x-frame-options"), Some("DENY"));
    let css = ureq::get(&format!("{}/style.css", r.at)).call().unwrap();
    assert_eq!(css.header("content-type"), Some("text/css; charset=utf-8"));
    let page = ureq::get(&format!("{}/", r.at)).call().unwrap().into_string().unwrap();
    assert!(!page.contains("<script") && !page.contains(" style=") && !page.contains("http://") && !page.contains("https://"));
}

#[test]
fn what_was_marked_on_a_report_goes_when_its_sender_deletes_it() {
    use hewn_control_server::reports::Reports;
    let feedback = standin::feedback("forget", 2);
    let own = std::env::temp_dir().join(format!("hewn-control-forget-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&own);
    std::fs::create_dir_all(&own).unwrap();
    let mut reports = Reports::open(&feedback, standin::TEAM_KEY, &own).unwrap();
    let names: Vec<String> = reports.all().unwrap().into_iter().map(|r| r.reference).collect();
    for n in &names {
        assert!(reports.note(n, "support-sam", "2026-12-11", "A note about this one.").unwrap());
    }
    assert_eq!(reports.all().unwrap().len(), 2);
    assert_eq!(reports.marks.len(), 2);

    // The sender of the first made-up report takes it back.
    let gone = ureq::post(&format!("{feedback}/v1/reports/status")).set("Content-Type", "application/json").send_string(&serde_json::json!({"secrets": [standin::secret(0)]}).to_string()).unwrap().into_string().unwrap();
    let gone = names.iter().find(|n| gone.contains(n.as_str())).unwrap().clone();
    ureq::post(&format!("{feedback}/v1/reports/delete")).set("Content-Type", "application/json").send_string(&serde_json::json!({"secret": standin::secret(0)}).to_string()).unwrap();

    assert_eq!(reports.all().unwrap().len(), 1);
    assert!(reports.marks.len() == 1 && !reports.marks.contains_key(&gone));
    let kept = std::fs::read_to_string(own.join("marks.json")).unwrap();
    assert!(!kept.contains(&gone) && kept.contains("A note about this one."));
    // And it stays forgotten after a restart.
    assert_eq!(Reports::open(&feedback, standin::TEAM_KEY, &own).unwrap().marks.len(), 1);
    // When the feedback service is away, nothing is forgotten.
    let mut away = Reports::open("http://127.0.0.1:9", standin::TEAM_KEY, &own).unwrap();
    assert!(away.all().is_err() && away.marks.len() == 1);
    std::fs::remove_dir_all(own).unwrap();
}
