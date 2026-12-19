//! One attempt per challenge. Only the random ID, expiry time, and a digest
//! of the expected reply live on the server while the visitor answers.
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use ring::digest::{Context, Digest, SHA256};
use ring::rand::{SecureRandom, SystemRandom};

use crate::form::{Message, Submission};
use crate::mail::escape;

const LIFETIME: Duration = Duration::from_secs(15 * 60);
const MAX_PENDING: usize = 4096;
const DIGITS: [&str; 10] = ["zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine"];

struct Pending {
    id: String,
    expires: Instant,
    expected: Digest,
}

#[derive(Default)]
pub struct Checks {
    pending: VecDeque<Pending>,
}

pub struct Prompt {
    id: String,
    words: String,
}

fn fingerprint(message: &Message, answer: &str) -> Digest {
    let mut hash = Context::new(&SHA256);
    for field in [message.name.as_str(), &message.email, message.topic.0, &message.text, answer] {
        hash.update(&field.len().to_be_bytes());
        hash.update(field.as_bytes());
    }
    hash.finish()
}

impl Checks {
    pub fn check(&mut self, form: &Submission, now: Instant) -> Result<Option<Prompt>, ring::error::Unspecified> {
        while self.pending.front().is_some_and(|entry| entry.expires <= now) {
            self.pending.pop_front();
        }

        if !form.challenge.is_empty()
            && let Some(index) = self.pending.iter().position(|entry| entry.id == form.challenge)
        {
            // Consume the attempt before comparing, even for a wrong answer.
            let entry = self.pending.remove(index).unwrap();
            if entry.expected.as_ref() == fingerprint(&form.message, form.answer.trim()).as_ref() {
                return Ok(None);
            }
        }

        let rng = SystemRandom::new();
        let mut nonce = [0; 16];
        let mut digits = [0; 6];
        rng.fill(&mut nonce)?;
        rng.fill(&mut digits)?;
        let id = format!("{:032x}", u128::from_be_bytes(nonce));
        let answer: String = digits.iter().map(|byte| char::from(b'0' + byte % 10)).collect();
        let words = digits.map(|byte| DIGITS[(byte % 10) as usize]).join(", ");
        if self.pending.len() >= MAX_PENDING {
            self.pending.pop_front();
        }
        self.pending.push_back(Pending {
            id: id.clone(),
            expires: now + LIFETIME,
            expected: fingerprint(&form.message, &answer),
        });
        Ok(Some(Prompt { id, words }))
    }
}

impl Prompt {
    pub fn page(&self, form: &Submission) -> String {
        let message = &form.message;
        let feedback = if form.challenge.is_empty() {
            "One quick check helps keep spam out of the Hewn inbox."
        } else {
            "We couldn’t verify that answer. Your message is still here. Try the new code below."
        };
        format!(r#"<!doctype html>
<html lang="en-US">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="color-scheme" content="light dark">
<meta name="robots" content="noindex">
<title>Verify your message · Hewn OS</title>
<link rel="icon" href="/assets/img/hewn-mark.svg" type="image/svg+xml">
<link rel="stylesheet" href="/assets/site.css">
</head>
<body>
<header class="top"><div class="wrap"><a class="brand" href="/" aria-label="Hewn home"><img src="/assets/img/hewn-mark.svg" alt="" width="29" height="29">Hewn</a></div></header>
<main class="wrap page-head">
<h1>Verify your message</h1>
<p>{feedback}</p>
<form class="contact-form" method="post" action="/contact/send">
<input type="hidden" name="name" value="{name}">
<input type="hidden" name="email" value="{email}">
<input type="hidden" name="topic" value="{topic}">
<input type="hidden" name="message" value="{text}">
<input type="hidden" name="challenge" value="{id}">
<p><label for="answer">Enter these six digits in order</label>
<span id="code">{words}</span>
<input id="answer" name="answer" type="text" inputmode="numeric" pattern="[0-9]{{6}}" required maxlength="6" autocomplete="off" aria-describedby="code hint">
<span class="field-note" id="hint">Use numbers only, with no spaces. The code expires in 15 minutes.</span></p>
<p><button class="btn primary" type="submit">Send message</button></p>
</form>
</main>
</body>
</html>"#,
            name = escape(&message.name), email = escape(&message.email), topic = message.topic.0,
            text = escape(&message.text), id = self.id, words = self.words)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::form;

    #[test]
    fn expired_codes_get_a_fresh_prompt() {
        let mut checks = Checks::default();
        let mut form = form::read(b"email=sam%40example.org&topic=general&message=Hello+there").unwrap();
        let now = Instant::now();
        let prompt = checks.check(&form, now).unwrap().unwrap();
        form.challenge = prompt.id;
        form.answer = prompt.words.split(", ").map(|word| {
            let digit = DIGITS.iter().position(|d| *d == word).unwrap();
            char::from(b'0' + digit as u8)
        }).collect();
        assert!(checks.check(&form, now + LIFETIME).unwrap().is_some());
        assert_eq!(checks.pending.len(), 1);
    }
}
