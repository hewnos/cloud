# First content for the Hewn forum, written and signed by the team.
# Announcements carry the real dates of the news they repeat. Nothing here
# pretends to come from a member. Safe to run again.

sys = Discourse.system_user
sys.update!(name: "Hewn team") if sys.name != "Hewn team"
cat = ->(slug) { Category.find_by(slug: slug) }

def post(title, raw, category, at: nil, tags: [])
  return if Topic.find_by(title: title)
  opts = { title: title, raw: raw, category: category.id, skip_validations: true, skip_jobs: true, tags: tags }
  opts[:created_at] = at if at
  p = PostCreator.create!(Discourse.system_user, **opts)
  p.topic.update_columns(bumped_at: at, last_posted_at: at) if at
  puts "made: #{title}"
end

site = "https://hewnos.com"

# --- Announcements, with the dates they were published on the website ------
post("Where Hewn is today", <<~MD, cat.("announcements"), at: Time.utc(2026, 12, 6, 12))
  Hewn is in development and version 1.0 is not released yet.

  What exists and is being tested:

  - The desktop, with Hewn's own window system, sign-in and lock screens.
  - Settings, Files, Text, Terminal, Task Manager, Feedback and Help.
  - The firewall, On from the first start.
  - The system image, with updates as a whole and going back.
  - The installer, with Try Hewn on the same stick.
  - Documentation for every feature, on the website and inside Hewn.

  What is being worked on now: the first runs on real computers, touch and pen, Secure Boot, remote access, translations, and the rest of the built-in apps.

  The full picture is on the [Roadmap](#{site}/roadmap/). First published on [What's new](#{site}/whats-new/).
MD

post("Working with files on the desktop", <<~MD, cat.("announcements"), at: Time.utc(2026, 12, 9, 12), tags: %w[desktop files])
  In the current development build, the desktop shows the contents of your Desktop folder. You can drag a document from Files onto the desktop, select several items and move them into a folder together. Cut, Copy and Paste work between Files and the desktop in either direction.

  Right-click an item and choose **Properties** to see its details, or **Show in Files** to open its folder with the item selected. To arrange open windows, drag a window toward the top of the screen and choose a place in one of eight layouts.

  See the [desktop screenshots](#{site}/screenshots/#desktop-menu) or the [desktop guide](#{site}/guide/the-desktop/). First published on [What's new](#{site}/whats-new/).
MD

post("Security notice: has encryption been broken? What we know, and what Hewn does", <<~MD, cat.("announcements"), at: Time.utc(2026, 12, 10, 9), tags: %w[encryption])
  **In short: no encryption that Hewn uses is known to be broken. We are acting anyway, and we are watching.**

  The full notice, with what is confirmed, what is only reported, where Hewn stands and the sources, is on the website:

  [Has encryption been broken? What we know, and what Hewn does](#{site}/security/2026-12-10-encryption/)

  Questions about it are welcome in this topic. To report a weakness in Hewn itself, please use the private way described on the [Security](#{site}/security/) page, not the forum.
MD

# --- Common questions, answered by the team --------------------------------
help = cat.("help")
faq = "\n\n*A common question, answered by the Hewn team. Replies and follow-up questions are welcome.*"

post("Can I download Hewn yet?", <<~MD + faq, help, tags: %w[install])
  Not yet. Hewn is in development, version 1.0 is not released, and there is nothing to download.

  When that changes it will be said in Announcements here, on [What's new](#{site}/whats-new/) and in its [feed](#{site}/feed.xml), which you can follow without an account. [Release status](#{site}/download/) says what the download will be.
MD

post("Which computers will Hewn run on?", <<~MD + faq, cat.("hardware"))
  Hewn is built for ordinary PCs with 64-bit Intel and AMD processors. It does not run on Macs with Apple's own processors.

  Which exact computers are confirmed to work is not known yet: that list is being built by testing on real hardware, and it will be published as it grows. The plan for the hardware test stick is on the [Hardware](#{site}/hardware/) page.

  You will be able to check your own computer before changing anything on it: the install stick starts Hewn from the stick itself and writes nothing to your disk until you choose Install.
MD

post("Will my Windows or Mac programs run on Hewn?", <<~MD + faq, cat.("software"), tags: %w[debian-software])
  Programs made only for Windows or only for macOS do not run on Hewn as they are, because Hewn is Linux.

  What does work:

  - **Anything in a web browser.** Hewn comes with one.
  - **Hewn's own apps**: Settings, Files, Text, Terminal, Task Manager and more.
  - **Debian's software.** Tens of thousands of free programs, such as LibreOffice, GIMP and VLC, install into a separate Debian environment. See the [Debian software guide](#{site}/guide/debian-software/).

  Games and special hardware have not been tested yet. We will say what works when we know.
MD

post("What happens if an update goes wrong?", <<~MD + faq, cat.("installing"), tags: %w[updates recovery])
  The computer starts the version you had before, by itself.

  A system update is a complete new version of Hewn, written beside the one you are running. Nothing changes in the running system. At the next restart the computer tries the new version; if it does not start properly after three tries, it goes back to the old one. Your files and settings are on a separate part of the disk and are not touched either way.

  Hewn's apps are updated separately, between system versions and without a restart.

  The plain-words version is on [How it works](#{site}/how-it-works/), the technical one on [Under the hood](#{site}/under-the-hood/), and the steps are in the [updates guide](#{site}/guide/updates/).
MD

post("Does Hewn send any data, and is there an AI assistant?", <<~MD + faq, cat.("desktop"), tags: %w[settings])
  Nothing is sent unless you switch it On.

  - You sign in with a local account. No Hewn account exists.
  - Usage reports are Off unless you turn them On.
  - The Feedback app shows you every line of a report before you send it, and a report carries no serial numbers, hardware addresses or network names.
  - Hewn has no AI assistant. You can add one and choose what it may do.

  More on the [Privacy](#{site}/privacy/) page and in the guide's [Privacy and AI](#{site}/guide/privacy-and-ai/).
MD

post("Is the source code public, and when can I send a change?", <<~MD + faq, cat.("development"))
  Hewn is free and open source, and its own code is under the GPL, version 3 or later. The repositories are not public yet, and there is no date to give today.

  When they open, it will be announced here and on the website's [Source code](#{site}/source/) page, together with how to build Hewn and how to send a change. Until then, the best ways to take part are on [Contribute](#{site}/contribute/).
MD

# --- Questions from the team to you ----------------------------------------
ask = "\n\n*Asked by the Hewn team. There are no wrong answers.*"

post("Which computer would you most like to see tested with Hewn?", <<~MD + ask, cat.("hardware"))
  We are building the list of computers that Hewn is confirmed to work on, and we can only test what we can reach.

  Tell us the maker and model of the computer you would run Hewn on. If many people name the same one, it moves up our list.
MD

post("Which apps should the app directory start with?", <<~MD + ask, cat.("ideas"))
  Hewn's own app directory is planned to start with Hewn's apps, and to add community apps after review. See [Apps](#{site}/apps/).

  Which apps would you look for on the first day? Name the app and what you use it for.
MD

post("Which language should Hewn speak after English and Russian?", <<~MD + ask, cat.("translations"))
  English and Russian are the first two languages of Hewn's interface.

  Which language do you need next, and would you help translate it? Say so here, and we will know where to start.
MD
