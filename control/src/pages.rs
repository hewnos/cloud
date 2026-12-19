//! The pages, as plain HTML. No scripts; the one style sheet is below.

use crate::Check;
use crate::Who;
use crate::people::{Level, People};
use crate::reports::{Mark, Report, STATES};

/// Text made safe to put into a page.
pub fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

const MARK: &str = include_str!("mark.svg");

/// A small line drawing, drawn here so that the page loads nothing from elsewhere.
/// It is decoration: the words next to it carry the meaning.
fn icon(name: &str) -> String {
    let path = match name {
        "overview" => "M4 4h7v7H4z M13 4h7v7h-7z M4 13h7v7H4z M13 13h7v7h-7z",
        "reports" => "M4 13l2.5-8h11L20 13v6H4z M4 13h5l1 2.5h4l1-2.5h5",
        "people" => "M9 11a3.5 3.5 0 1 0 0-7 3.5 3.5 0 0 0 0 7z M2.5 20c0-3.6 2.9-6 6.5-6s6.5 2.4 6.5 6 M16 4.3a3.5 3.5 0 0 1 0 6.4 M18 14.4c2.1.8 3.5 2.7 3.5 5.6",
        "person" => "M12 11a3.5 3.5 0 1 0 0-7 3.5 3.5 0 0 0 0 7z M5 20c0-3.6 3.1-6 7-6s7 2.4 7 6",
        "activity" => "M12 21a9 9 0 1 0 0-18 9 9 0 0 0 0 18z M12 7v5l3.5 2",
        "out" => "M10 4H5v16h5 M15 8l4 4-4 4 M19 12H9",
        "in" => "M14 4h5v16h-5 M9 8l4 4-4 4 M13 12H3",
        "check" => "M12 21a9 9 0 1 0 0-18 9 9 0 0 0 0 18z M8 12.5l2.7 2.7L16 9.5",
        "alert" => "M12 4L2.5 20h19z M12 10v4.5 M12 17.3v.2",
        "new" => "M3 6h18v12H3z M3 7l9 6.5L21 7",
        "open" => "M2 12s3.6-6.5 10-6.5S22 12 22 12s-3.6 6.5-10 6.5S2 12 2 12z M12 15a3 3 0 1 0 0-6 3 3 0 0 0 0 6z",
        "trash" => "M4 7h16 M9 7V4h6v3 M6 7l1 13h10l1-13 M10 11v5 M14 11v5",
        "plus" => "M12 5v14 M5 12h14",
        "back" => "M15 5l-7 7 7 7",
        "services" => "M4 4h16v6H4z M4 14h16v6H4z M7.5 7v.2 M7.5 17v.2",
        "level" => "M12 3l7.5 3v6c0 4.5-3.2 7.8-7.5 9-4.3-1.2-7.5-4.5-7.5-9V6z",
        "note" => "M5 4h14v12H10l-5 4z",
        "reply" => "M9 7L4 12l5 5 M4 12h10a6 6 0 0 1 6 6v1",
        "picture" => "M4 5h16v14H4z M4 16l4.5-4.5 3.5 3.5 3-3 5 5 M9 9.5h.01",
        "attached" => "M8 3h6l5 5v13H5V3z M14 3v5h5",
        _ => "M12 12v.2",
    };
    format!("<svg class=\"ic\" viewBox=\"0 0 24 24\" aria-hidden=\"true\"><path d=\"{path}\"/></svg>")
}

/// The drawing that goes with a state word.
fn state_icon(state: &str) -> String {
    icon(match state {
        "well" | "done" => "check",
        "bad" => "alert",
        "open" => "open",
        _ => "new",
    })
}

fn layout(title: &str, who: Option<&Who>, here: &str, body: &str) -> String {
    let mut nav = String::new();
    let mut side = String::new();
    if let Some(w) = who {
        if let Some(level) = w.level {
            let mut links = vec![("/", "Overview", "overview")];
            if level >= Level::Support {
                links.push(("/reports", "Reports", "reports"));
            }
            if level >= Level::Owner {
                links.push(("/people", "People", "people"));
                links.push(("/activity", "Activity", "activity"));
            }
            for (to, name, pic) in links {
                let current = if to == here { " aria-current=\"page\"" } else { "" };
                nav.push_str(&format!("<a href=\"{to}\"{current}>{}{name}</a>", icon(pic)));
            }
        }
        side = format!(
            "<form method=\"post\" action=\"/sign-out\" class=\"who\"><span>{}{}{}</span><input type=\"hidden\" name=\"form\" value=\"{}\"><button class=\"quiet\">{}Sign out</button></form>",
            icon("person"),
            esc(&w.name),
            w.level.map(|l| format!(" <small>{}</small>", l.name())).unwrap_or_default(),
            esc(&w.form),
            icon("out")
        );
    }
    format!(
        "<!doctype html>\n<html lang=\"en-US\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
<meta name=\"robots\" content=\"noindex, nofollow\"><title>{} · Hewn Mission Control</title><link rel=\"stylesheet\" href=\"/style.css\"></head>\
<body><header class=\"top\"><a class=\"brand\" href=\"/\">{MARK}<span>Mission Control</span></a><nav>{nav}</nav>{side}</header>\
<main>{body}</main></body></html>\n",
        esc(title)
    )
}

fn hidden(who: &Who) -> String {
    format!("<input type=\"hidden\" name=\"form\" value=\"{}\">", esc(&who.form))
}

pub fn problem(who: Option<&Who>, said: &str) -> String {
    layout("A problem", who, "", &format!("<section class=\"narrow\"><h1>That did not work</h1><p>{}</p><p><a class=\"button\" href=\"/\">Back to the start</a></p></section>", esc(said)))
}

pub fn welcome() -> String {
    layout(
        "Sign in",
        None,
        "",
        &format!(
            "<section class=\"narrow center\"><h1>Hewn Mission Control</h1>\
<p>The Hewn project's own page for feedback reports and the state of its services.</p>\
<p><a class=\"button primary\" href=\"/sign-in\">{}Sign in with GitHub</a></p>\
<p class=\"muted\">Signing in tells this page your GitHub account name and nothing else. Only accounts an owner has let in can see anything; others can ask to be.</p></section>",
            icon("in")
        ),
    )
}

/// Signed in, but not in the list.
pub fn outside(who: &Who, asked: bool) -> String {
    let body = if asked {
        "<h1>Your request is waiting</h1><p>An owner will look at it. Nothing more is needed from you; sign in again later to see whether you were let in.</p>".to_owned()
    } else {
        format!(
            "<h1>You are not in the list yet</h1><p>Mission Control is open to people the project has let in. You can ask, and an owner decides.</p>\
<form method=\"post\" action=\"/ask\" class=\"stack\">{}<label for=\"note\">What would you like to help with? (optional)</label>\
<textarea id=\"note\" name=\"note\" rows=\"3\" maxlength=\"300\"></textarea><div><button class=\"primary\">Ask to be let in</button></div></form>",
            hidden(who)
        )
    };
    layout("Not in the list", Some(who), "", &format!("<section class=\"narrow\">{body}</section>"))
}

pub fn overview(who: &Who, level: Level, checks: &[Check], counts: Option<Result<[usize; 3], String>>, waiting: usize) -> String {
    let mut body = String::from("<h1>Overview</h1>");
    if waiting > 0 {
        body.push_str(&format!(
            "<p class=\"notice\">{}<strong>{waiting}</strong> {} to be let in. <a href=\"/people\">Decide</a></p>",
            icon("people"),
            if waiting == 1 { "person is asking" } else { "people are asking" }
        ));
    }
    match counts {
        Some(Ok([new, open, done])) => body.push_str(&format!(
            "<h2>{}Feedback reports</h2><div class=\"tiles\">\
<a class=\"tile new\" href=\"/reports?show=new\">{}<b>{new}</b><span>New</span></a>\
<a class=\"tile open\" href=\"/reports?show=open\">{}<b>{open}</b><span>Being looked at</span></a>\
<a class=\"tile done\" href=\"/reports?show=done\">{}<b>{done}</b><span>Handled</span></a></div>",
            icon("reports"),
            icon("new"),
            icon("open"),
            icon("check")
        )),
        Some(Err(e)) => body.push_str(&format!("<h2>{}Feedback reports</h2><p class=\"notice bad\">{}{}.</p>", icon("reports"), icon("alert"), esc(&e))),
        None => {}
    }
    let down = checks.iter().filter(|c| !c.well).count();
    body.push_str(&format!(
        "<h2>{}Services</h2><p class=\"muted\">{}</p><table><thead><tr><th>Service</th><th>State</th><th>Answer</th><th class=\"num\">Time</th></tr></thead><tbody>",
        icon("services"),
        match down {
            0 => "All services answer.".to_owned(),
            1 => "One service does not answer as it should.".to_owned(),
            n => format!("{n} services do not answer as they should."),
        }
    ));
    for c in checks {
        body.push_str(&format!(
            "<tr><th scope=\"row\">{}<small>{}</small></th><td><span class=\"state {}\">{}{}</span></td><td>{}</td><td class=\"num\">{} ms</td></tr>",
            esc(&c.name),
            esc(&c.address),
            if c.well { "well" } else { "bad" },
            state_icon(if c.well { "well" } else { "bad" }),
            if c.well { "Running" } else { "Problem" },
            esc(&c.said),
            c.millis
        ));
    }
    body.push_str("</tbody></table><p class=\"muted\">Each service is asked from this server when the page opens, at most twice a minute.</p>");
    body.push_str(&format!("<h2>{}Your level: {}</h2><ul class=\"levels\">", icon("level"), level.name()));
    for l in Level::ALL {
        body.push_str(&format!("<li class=\"{}\"><b>{}</b> {}</li>", if l <= level { "has" } else { "" }, l.name(), l.can()));
    }
    body.push_str("</ul>");
    layout("Overview", Some(who), "/", &body)
}

fn state_name(state: &str) -> &'static str {
    STATES.iter().find(|(s, _)| *s == state).map_or("New", |(_, n)| n)
}

fn type_name(kind: &str) -> &'static str {
    if kind == "idea" { "Idea" } else { "Problem" }
}

pub fn reports(who: &Who, _level: Level, show: &str, list: &[(String, Report)]) -> String {
    let mut body = String::from("<h1>Feedback reports</h1><nav class=\"tabs\">");
    for (key, name) in STATES.iter().copied().chain([("all", "All")]) {
        let n = list.iter().filter(|(s, _)| key == "all" || s == key).count();
        body.push_str(&format!("<a href=\"/reports?show={key}\"{}>{name} <small>{n}</small></a>", if key == show { " aria-current=\"page\"" } else { "" }));
    }
    body.push_str("</nav>");
    let shown: Vec<_> = list.iter().filter(|(s, _)| show == "all" || s == show).collect();
    if shown.is_empty() {
        body.push_str("<p class=\"empty\">No reports here.</p>");
    } else {
        body.push_str("<table><thead><tr><th>Report</th><th>Type</th><th>About</th><th>Day</th><th>State</th></tr></thead><tbody>");
        for (state, r) in shown {
            let flags = if r.flags.is_empty() { String::new() } else { format!(" <span class=\"flag\" title=\"{}\">{}check</span>", esc(&r.flags.join(", ")), icon("alert")) };
            body.push_str(&format!(
                "<tr><th scope=\"row\"><a href=\"/reports/{0}\">{1}</a><small>{0}{flags}</small></th><td>{2}</td><td>{3}</td><td>{4}</td><td><span class=\"state {5}\">{7}{6}</span></td></tr>",
                esc(&r.reference),
                esc(&r.title),
                type_name(&r.kind),
                esc(&r.about),
                esc(&r.day),
                esc(state),
                state_name(state),
                state_icon(state)
            ));
        }
        body.push_str("</tbody></table>");
    }
    body.push_str("<p class=\"muted\">A report carries no name, address or account of the person who sent it. \"check\" marks one whose text seems to hold an email address, a link or a network address.</p>");
    layout("Reports", Some(who), "/reports", &body)
}

fn block(title: &str, text: &str) -> String {
    if text.trim().is_empty() { String::new() } else { format!("<h2>{title}</h2><pre>{}</pre>", esc(text)) }
}

pub fn report(who: &Who, level: Level, r: &Report, mark: &Mark) -> String {
    let state = if mark.state.is_empty() { "new" } else { mark.state.as_str() };
    let mut body = format!(
        "<p class=\"crumb\"><a href=\"/reports?show={}\">{}Reports</a></p><h1>{}</h1>\
<p class=\"facts\"><span class=\"state {}\">{}{}</span> <span>{}</span> <span>{}</span> <span>About: {}</span> <span>Received {}</span> <span>Language: {}</span></p>",
        esc(state),
        icon("back"),
        esc(&r.title),
        esc(state),
        state_icon(state),
        state_name(state),
        esc(&r.reference),
        type_name(&r.kind),
        esc(&r.about),
        esc(&r.day),
        esc(&r.language)
    );
    if !r.flags.is_empty() {
        body.push_str(&format!(
            "<p class=\"notice\">{}The text of this report seems to hold: {}. Take care where you copy it.</p>",
            icon("alert"),
            esc(&r.flags.join(", ").replace('-', " "))
        ));
    }
    body.push_str(&block("What happened", &r.happened));
    body.push_str(&block("What was expected", &r.expected));
    for (name, text) in &r.details {
        body.push_str(&format!("<details><summary>{}Attached: {}</summary><pre>{}</pre></details>", icon("attached"), esc(&name.replace('-', " ")), esc(text)));
    }
    for (name, text) in &r.texts {
        body.push_str(&format!("<details><summary>{}Text file: {}</summary><pre>{}</pre></details>", icon("attached"), esc(name), esc(text)));
    }
    if r.removed {
        body.push_str("<p class=\"muted\">The screenshots and text files sent with this report were removed 90 days after it was marked Handled.</p>");
    }
    if r.pictures > 0 {
        body.push_str(&format!("<h2>{}Screenshots</h2><p class=\"muted\">Sent with the report. They may show private things: do not copy them outside the team.</p><div class=\"shots\">", icon("picture")));
        for n in 1..=r.pictures {
            body.push_str(&format!(
                "<a href=\"/reports/{0}/pictures/{n}\"><img src=\"/reports/{0}/pictures/{n}\" alt=\"Screenshot {n} of {1}\" loading=\"lazy\"></a>",
                esc(&r.reference),
                r.pictures
            ));
        }
        body.push_str("</div>");
    }
    body.push_str(&format!("<h2>State</h2><form method=\"post\" action=\"/reports/{}/state\" class=\"row\">{}", esc(&r.reference), hidden(who)));
    for (key, name) in STATES {
        body.push_str(&format!("<button name=\"state\" value=\"{key}\"{}>{}{name}</button>", if key == state { " class=\"primary\" aria-pressed=\"true\"" } else { "" }, state_icon(key)));
    }
    body.push_str("</form>");
    body.push_str(&format!("<h2>{}Reply to the sender</h2>", icon("reply")));
    if r.followed {
        body.push_str(&format!(
            "<p class=\"muted\">The sender can see this report's state and this reply in the Feedback app. Plain text, at most 500 characters. Write nothing private: anyone at the sender's computer can read it.</p>\
<form method=\"post\" action=\"/reports/{}/reply\" class=\"stack\">{}<label for=\"reply\">Reply</label>\
<textarea id=\"reply\" name=\"reply\" rows=\"3\" maxlength=\"500\">{}</textarea><div><button>{}Save reply</button></div></form>",
            esc(&r.reference),
            hidden(who),
            esc(&mark.reply),
            icon("check")
        ));
    } else {
        body.push_str("<p class=\"muted\">This report was sent without a way to ask about it, so its sender cannot see a state or a reply.</p>");
    }
    body.push_str("<h2>Notes</h2><p class=\"muted\">Notes stay with the team. The sender never sees them.</p>");
    if mark.notes.is_empty() {
        body.push_str("<p class=\"muted\">No notes yet.</p>");
    }
    for (by, day, text) in &mark.notes {
        body.push_str(&format!("<div class=\"note\"><small>{} · {}</small><p>{}</p></div>", esc(by), esc(day), esc(text).replace('\n', "<br>")));
    }
    body.push_str(&format!(
        "<form method=\"post\" action=\"/reports/{}/note\" class=\"stack\">{}<label for=\"text\">Add a note for the team</label>\
<textarea id=\"text\" name=\"text\" rows=\"3\" maxlength=\"2000\" required></textarea><div><button>{}Add note</button></div></form>",
        esc(&r.reference),
        hidden(who),
        icon("note")
    ));
    if level >= Level::Maintainer {
        body.push_str(&format!("<p class=\"end\"><a class=\"button danger\" href=\"/reports/{}/delete\">{}Delete this report…</a></p>", esc(&r.reference), icon("trash")));
    }
    layout(&r.title, Some(who), "/reports", &body)
}

pub fn delete(who: &Who, _level: Level, r: &Report) -> String {
    let body = format!(
        "<section class=\"narrow\"><h1>Delete this report?</h1><p><strong>{}</strong> ({}) and its notes will be deleted from the server. This cannot be undone.</p>\
<form method=\"post\" action=\"/reports/{1}/delete\" class=\"row\">{}<button class=\"danger\">{}Delete</button><a class=\"button\" href=\"/reports/{1}\">Cancel</a></form></section>",
        esc(&r.title),
        esc(&r.reference),
        hidden(who),
        icon("trash")
    );
    layout("Delete a report", Some(who), "/reports", &body)
}

fn level_choice(current: Option<Level>) -> String {
    let mut s = String::from("<select name=\"level\" aria-label=\"Level\">");
    for l in Level::ALL {
        s.push_str(&format!("<option value=\"{}\"{}>{}</option>", l.word(), if Some(l) == current { " selected" } else { "" }, l.name()));
    }
    s + "</select>"
}

pub fn people(who: &Who, p: &People) -> String {
    let mut body = String::from("<h1>People</h1>");
    if !p.asking.is_empty() {
        body.push_str(&format!("<h2>{}Asking to be let in</h2>", icon("person")));
        body.push_str("<table><thead><tr><th>GitHub account</th><th>Their words</th><th>Day</th><th>Decide</th></tr></thead><tbody>");
        for (name, a) in &p.asking {
            body.push_str(&format!(
                "<tr><th scope=\"row\"><a href=\"https://github.com/{0}\" rel=\"noreferrer\">{0}</a></th><td>{1}</td><td>{2}</td><td>\
<form method=\"post\" action=\"/people/set\" class=\"row\">{3}<input type=\"hidden\" name=\"name\" value=\"{0}\">{4}<button class=\"primary\">{5}Let in</button></form>\
<form method=\"post\" action=\"/people/remove\" class=\"row\">{3}<input type=\"hidden\" name=\"name\" value=\"{0}\"><button>Decline</button></form></td></tr>",
                esc(name),
                esc(&a.note),
                esc(&a.day),
                hidden(who),
                level_choice(Some(Level::Contributor)),
                icon("check")
            ));
        }
        body.push_str("</tbody></table>");
    }
    body.push_str(&format!("<h2>{}In the list</h2>", icon("people")));
    body.push_str("<table><thead><tr><th>GitHub account</th><th>Level</th><th>Added</th><th>Change</th></tr></thead><tbody>");
    for (name, m) in &p.members {
        let change = if p.is_first(name) {
            "<span class=\"muted\">The first owner, from the settings</span>".to_owned()
        } else {
            format!(
                "<form method=\"post\" action=\"/people/set\" class=\"row\">{0}<input type=\"hidden\" name=\"name\" value=\"{1}\">{2}<button>Save</button></form>\
<form method=\"post\" action=\"/people/remove\" class=\"row\">{0}<input type=\"hidden\" name=\"name\" value=\"{1}\"><button class=\"danger\">{3}Remove</button></form>",
                hidden(who),
                esc(name),
                level_choice(Some(m.level)),
                icon("trash")
            )
        };
        body.push_str(&format!(
            "<tr><th scope=\"row\"><a href=\"https://github.com/{0}\" rel=\"noreferrer\">{0}</a>{1}</th><td>{2}</td><td>{3}<small>by {4}</small></td><td>{change}</td></tr>",
            esc(name),
            if m.id.is_none() { "<small>Has not signed in yet</small>" } else { "" },
            m.level.name(),
            esc(&m.day),
            esc(&m.by)
        ));
    }
    body.push_str(&format!(
        "</tbody></table><h2>{}Invite someone</h2><p class=\"muted\">Put their GitHub account in the list. They get in the next time they sign in; nothing is sent to them.</p>\
<form method=\"post\" action=\"/people/set\" class=\"row\">{}<input name=\"name\" placeholder=\"GitHub account name\" aria-label=\"GitHub account name\" required maxlength=\"40\" autocomplete=\"off\">{}<button class=\"primary\">{}Add</button></form>\
<h2>{}What each level can do</h2><ul class=\"levels\">",
        icon("plus"),
        hidden(who),
        level_choice(Some(Level::Contributor)),
        icon("plus"),
        icon("level")
    ));
    for l in Level::ALL {
        body.push_str(&format!("<li class=\"has\"><b>{}</b> {}</li>", l.name(), l.can()));
    }
    body.push_str("</ul>");
    layout("People", Some(who), "/people", &body)
}

pub fn activity(who: &Who, lines: &[&str]) -> String {
    let mut body = String::from("<h1>Activity</h1><p class=\"muted\">What was done on this page, newest first. Times are UTC.</p>");
    if lines.is_empty() {
        body.push_str("<p class=\"empty\">Nothing yet.</p>");
    } else {
        body.push_str("<table><thead><tr><th>When</th><th>Who</th><th>What</th></tr></thead><tbody>");
        for l in lines {
            let mut p = l.splitn(4, ' ');
            let (day, time, name, what) = (p.next().unwrap_or(""), p.next().unwrap_or(""), p.next().unwrap_or(""), p.next().unwrap_or(""));
            body.push_str(&format!("<tr><td>{} {}</td><td>{}</td><td>{}</td></tr>", esc(day), esc(time), esc(name), esc(what)));
        }
        body.push_str("</tbody></table>");
    }
    layout("Activity", Some(who), "/activity", &body)
}

pub const STYLE: &str = include_str!("style.css");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_from_outside_cannot_become_markup() {
        assert_eq!(esc("<a href='x'>\"&"), "&lt;a href=&#39;x&#39;&gt;&quot;&amp;");
        let r = Report {
            reference: "HF-222222".into(),
            day: "2026-12-10".into(),
            flags: vec![],
            kind: "problem".into(),
            about: "files".into(),
            title: "<script>alert(1)</script>".into(),
            happened: "</pre><img src=x>".into(),
            expected: String::new(),
            language: "en".into(),
            details: vec![("versions".into(), "<b>".into())],
            followed: true,
            pictures: 0,
            texts: Vec::new(),
            removed: false,
        };
        let who = Who { name: "someone".into(), id: 1, level: Some(Level::Support), form: "f".into() };
        let page = report(&who, Level::Support, &r, &Mark::default());
        assert!(!page.contains("<script>") && !page.contains("<img") && !page.contains("<b>"));
        assert!(!page.contains("Delete this report"), "support does not delete");
        assert!(report(&who, Level::Maintainer, &r, &Mark::default()).contains("Delete this report"));
    }
}
