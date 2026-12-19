//! Reading and checking the contact form.

/// A form larger than this is refused unread.
pub const MAX_BODY: usize = 16 * 1024;
const MAX_NAME: usize = 100;
const MAX_EMAIL: usize = 254;
const MIN_TEXT: usize = 10;
const MAX_TEXT: usize = 5000;

/// The choices of "What is it about?": the form's value and the words for the subject line.
pub const TOPICS: [(&str, &str); 5] = [
    ("general", "A general question"),
    ("press", "Press"),
    ("hardware", "Hardware testing"),
    ("help", "Helping with Hewn"),
    ("website", "This website"),
];

#[derive(Debug, PartialEq)]
pub struct Message {
    pub name: String,
    pub email: String,
    pub topic: (&'static str, &'static str),
    pub text: String,
}

#[derive(Debug, PartialEq)]
pub struct Submission {
    pub message: Message,
    pub challenge: String,
    pub answer: String,
}

#[derive(Debug, PartialEq)]
pub enum Problem {
    /// A needed field is missing or not usable.
    Missing,
    /// The field no person sees was filled in.
    Trap,
}

fn decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' => {
                let hex = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
                out.push(u8::from_str_radix(hex, 16).ok()?);
                i += 2;
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8(out).ok()
}

/// One line without control characters.
fn line(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect::<String>().trim().to_owned()
}

/// Enough to answer to: one @, something on both sides, a dot after it, nothing that could start a new header.
fn email(s: &str) -> bool {
    let Some((who, host)) = s.split_once('@') else { return false };
    s.len() <= MAX_EMAIL
        && !who.is_empty()
        && host.contains('.')
        && !host.starts_with('.')
        && !host.ends_with('.')
        && !host.contains('@')
        && s.chars().all(|c| c.is_ascii_graphic() && !matches!(c, '<' | '>' | ',' | ';' | '"' | '(' | ')' | '\\'))
}

pub fn read(body: &[u8]) -> Result<Submission, Problem> {
    let body = std::str::from_utf8(body).map_err(|_| Problem::Missing)?;
    let (mut name, mut mail, mut topic, mut text) = (String::new(), String::new(), String::new(), String::new());
    let mut challenge = String::new();
    let mut answer = String::new();
    for pair in body.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let v = decode(v).ok_or(Problem::Missing)?;
        match k {
            "name" => name = line(&v),
            "email" => mail = line(&v),
            "topic" => topic = v,
            "message" => text = v.replace("\r\n", "\n").chars().filter(|c| *c == '\n' || !c.is_control()).collect::<String>().trim().to_owned(),
            "company" if !v.is_empty() => return Err(Problem::Trap),
            "challenge" => challenge = v,
            "answer" => answer = v,
            _ => {}
        }
    }
    let topic = *TOPICS.iter().find(|t| t.0 == topic).ok_or(Problem::Missing)?;
    let length = text.chars().count();
    if name.chars().count() > MAX_NAME || !email(&mail) || !(MIN_TEXT..=MAX_TEXT).contains(&length) {
        return Err(Problem::Missing);
    }
    Ok(Submission { message: Message { name, email: mail, topic, text }, challenge, answer })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_good_form_is_read() {
        let m = read(b"name=Sam+Rivers&email=sam%40example.org&topic=press&message=Hello+there%2C%0D%0Asecond+line&company=").unwrap().message;
        assert_eq!(m.name, "Sam Rivers");
        assert_eq!(m.email, "sam@example.org");
        assert_eq!(m.topic.1, "Press");
        assert_eq!(m.text, "Hello there,\nsecond line");
    }

    #[test]
    fn the_name_may_be_left_out() {
        assert!(read(b"email=a%40b.org&topic=general&message=ten+letters+at+least").is_ok());
    }

    #[test]
    fn what_is_missing_is_refused() {
        for body in [
            &b"email=a%40b.org&topic=general&message=short"[..],
            b"email=nobody&topic=general&message=ten+letters+at+least",
            b"email=a%40b.org&topic=other&message=ten+letters+at+least",
            b"topic=general&message=ten+letters+at+least",
            b"email=a%40b.org&topic=general&message=%zz",
        ] {
            assert_eq!(read(body), Err(Problem::Missing));
        }
    }

    #[test]
    fn an_address_cannot_carry_a_second_header() {
        assert_eq!(read(b"email=a%40b.org%0D%0ABcc%3A+x%40y.org&topic=general&message=ten+letters+at+least"), Err(Problem::Missing));
        assert_eq!(read(b"email=a%40b.org%2Cx%40y.org&topic=general&message=ten+letters+at+least"), Err(Problem::Missing));
    }

    #[test]
    fn the_hidden_field_is_a_trap() {
        assert_eq!(read(b"email=a%40b.org&topic=general&message=ten+letters+at+least&company=Acme"), Err(Problem::Trap));
    }
}
