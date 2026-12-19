//! The message as a web page, for mail programs that show one. The same
//! words go out as plain text beside it, so nothing depends on this.
//!
//! Everything a person typed is escaped before it is put in. No pictures
//! and nothing loaded from anywhere: mail programs block those, and the
//! reader's program should not have to fetch anything to show a message.

use crate::form::Message;

/// Text made safe to put inside HTML, in content or in an attribute.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

fn row(label: &str, value: &str) -> String {
    format!(
        "<tr><td style=\"padding:6px 16px 6px 0;font:600 13px/20px Inter,Segoe UI,Helvetica,Arial,sans-serif;color:#51607A;\
         white-space:nowrap;vertical-align:top;\">{label}</td>\
         <td style=\"padding:6px 0;font:15px/20px Inter,Segoe UI,Helvetica,Arial,sans-serif;color:#0E182E;\">{value}</td></tr>"
    )
}

pub fn html(m: &Message) -> String {
    let name = if m.name.is_empty() { "<span style=\"color:#51607A;\">Not given</span>".to_owned() } else { escape(&m.name) };
    let email = escape(&m.email);
    let topic = escape(m.topic.1);
    let text = escape(&m.text).replace('\n', "<br>");
    let rows = [
        row("From", &name),
        row("Email", &format!("<a href=\"mailto:{email}\" style=\"color:#0A62C4;text-decoration:none;\">{email}</a>")),
    ]
    .concat();
    format!(
        "<!doctype html><html lang=\"en-US\"><head><meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
<meta name=\"color-scheme\" content=\"light\"><title>{topic}</title></head>\
<body style=\"margin:0;padding:0;background:#F3F6FB;\">\
<div style=\"display:none;max-height:0;overflow:hidden;\">{topic}, from the contact form on hewnos.com</div>\
<table role=\"presentation\" width=\"100%\" cellpadding=\"0\" cellspacing=\"0\" style=\"background:#F3F6FB;\"><tr><td align=\"center\" style=\"padding:28px 14px;\">\
<table role=\"presentation\" width=\"100%\" cellpadding=\"0\" cellspacing=\"0\" style=\"max-width:620px;background:#FFFFFF;border:1px solid #DCE3EE;border-radius:16px;overflow:hidden;\">\
<tr><td style=\"background:#0E182E;background-image:linear-gradient(120deg,#0E182E 0%,#253E74 70%,#0B6FD6 100%);padding:26px 32px;\">\
<div style=\"font:700 24px/28px Manrope,Inter,Segoe UI,Helvetica,Arial,sans-serif;color:#FFFFFF;letter-spacing:-0.5px;\">Hewn</div>\
<div style=\"font:14px/20px Inter,Segoe UI,Helvetica,Arial,sans-serif;color:#BEE5FF;padding-top:2px;\">A message from the contact form</div></td></tr>\
<tr><td style=\"padding:26px 32px 6px;\">\
<div style=\"font:700 20px/26px Manrope,Inter,Segoe UI,Helvetica,Arial,sans-serif;color:#0E182E;\">{topic}</div>\
<table role=\"presentation\" cellpadding=\"0\" cellspacing=\"0\" style=\"margin-top:14px;\">{rows}</table></td></tr>\
<tr><td style=\"padding:14px 32px 8px;\">\
<div style=\"border-left:3px solid #01A2FD;background:#F5F7FA;border-radius:0 10px 10px 0;padding:16px 18px;\
font:16px/25px Inter,Segoe UI,Helvetica,Arial,sans-serif;color:#0E182E;word-break:break-word;\">{text}</div></td></tr>\
<tr><td style=\"padding:16px 32px 28px;\">\
<a href=\"mailto:{email}\" style=\"display:inline-block;background:#0B6FD6;color:#FFFFFF;text-decoration:none;\
font:600 15px/20px Inter,Segoe UI,Helvetica,Arial,sans-serif;padding:11px 20px;border-radius:10px;\">Reply to {who}</a></td></tr>\
<tr><td style=\"border-top:1px solid #E6EBF2;padding:16px 32px 20px;font:12px/18px Inter,Segoe UI,Helvetica,Arial,sans-serif;color:#51607A;\">\
Sent with the contact form on hewnos.com. The website kept no copy and did not record which computer it came from. \
Reply to this email to reach the sender.</td></tr>\
</table></td></tr></table></body></html>",
        who = if m.name.is_empty() { email.clone() } else { escape(&m.name) },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::form::TOPICS;

    fn message(name: &str, text: &str) -> Message {
        Message { name: name.into(), email: "sam@example.org".into(), topic: TOPICS[1], text: text.into() }
    }

    #[test]
    fn what_a_person_typed_cannot_become_markup() {
        let page = html(&message("<b>Sam</b>", "one <script>alert(1)</script>\ntwo & \"three\""));
        assert!(!page.contains("<script"));
        assert!(!page.contains("<b>Sam"));
        assert!(page.contains("&lt;script&gt;alert(1)&lt;/script&gt;<br>two &amp; &quot;three&quot;"));
        assert!(page.contains("Reply to &lt;b&gt;Sam&lt;/b&gt;"));
    }

    #[test]
    fn it_loads_nothing_from_anywhere() {
        let page = html(&message("", "ten letters at least"));
        assert!(!page.contains("http://") && !page.contains("https://") && !page.contains("<img"));
        assert!(page.contains("Not given"));
        assert!(page.contains("Reply to sam@example.org"));
    }
}
