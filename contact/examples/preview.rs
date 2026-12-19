//! Prints the HTML form of a sample message, to look at in a browser.
use hewn_contact_server::form::{Message, TOPICS};
fn main() {
    let m = Message {
        name: "Sam Rivers".into(),
        email: "sam@example.org".into(),
        topic: TOPICS[2],
        text: "Hello,\n\nI have a ThinkPad T14 from 2022 and would like to help test Hewn on it.\nWhat do you need from me, and when will the test stick be ready?\n\nThank you,\nSam".into(),
    };
    println!("{}", hewn_contact_server::mail::html(&m));
}
