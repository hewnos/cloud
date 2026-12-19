# Fills the Hewn forum with its groups, categories, tags and first topics.
# Safe to run again: it looks for each thing by name before making it.
#
#   sudo docker exec -u discourse -w /var/www/discourse -e RAILS_ENV=production app \
#     bundle exec rails runner /shared/tmp/populate.rb

sys = Discourse.system_user

# --- Groups ---------------------------------------------------------------
groups = {
  "maintainers" => ["Maintainers", "People who review and merge changes to Hewn."],
  "support" => ["Support", "People who answer questions and sort feedback reports."],
  "contributors" => ["Contributors", "People who have had a change, a translation or a test result accepted."],
  "hardware-testers" => ["Hardware testers", "People who try Hewn on real computers and post what works."],
  "translators" => ["Translators", "People who translate Hewn's interface and guide."],
}
groups.each do |name, (full, bio)|
  g = Group.find_or_initialize_by(name: name)
  g.full_name = full
  g.bio_raw = bio
  g.visibility_level = Group.visibility_levels[:public]
  g.members_visibility_level = Group.visibility_levels[:public]
  g.mentionable_level = Group::ALIAS_LEVELS[:members_mods_and_admins]
  g.messageable_level = Group::ALIAS_LEVELS[:mods_and_admins]
  g.public_admission = false
  # Asking to join can be switched on per group once it has an owner.
  g.allow_membership_requests = false
  g.title = full.sub(/s\z/, "") if %w[maintainers support].include?(name)
  g.save!
end

# --- Categories -----------------------------------------------------------
def category(name, slug:, color:, about:, parent: nil, position: nil, permissions: nil, old: nil)
  c = Category.find_by(slug: slug, parent_category_id: parent&.id) || (old && Category.find_by(name: old)) || Category.new(user: Discourse.system_user)
  c.name = name
  c.slug = slug
  c.color = color
  c.text_color = "FFFFFF"
  c.parent_category_id = parent&.id
  c.position = position if position
  c.save!
  c.set_permissions(permissions) if permissions
  c.save!
  post = c.topic&.first_post
  if post && post.raw.strip != about.strip
    post.revise(Discourse.system_user, { raw: about }, skip_validations: true, bypass_bump: true)
    c.reload.update!(description: PrettyText.cook(about.lines.first.to_s.strip)) if c.description.blank?
  end
  c
end

announce = category("Announcements", slug: "announcements", color: "0B6FD6", position: 0,
  permissions: { everyone: :create_post, staff: :full },
  about: "News from the Hewn project: releases, what changed, and security notices.\n\nOnly the team starts topics here. Everyone can reply.")

help = category("Help", slug: "help", color: "01A2FD", position: 1,
  about: "Something does not work, or you cannot find how to do it? Ask here.\n\nSay what you did, what happened and what you expected. The Feedback app's \"Versions\" text helps a lot.")
category("Installing and updating", slug: "installing", color: "01A2FD", parent: help,
  about: "The install stick, installing, disk encryption, updates, going back a version and recovery.")
category("Desktop and apps", slug: "desktop", color: "01A2FD", parent: help,
  about: "The desktop, windows, the Hewn menu, Settings, Files, Text, Terminal, Task Manager and the other built-in apps.")
category("Network and devices", slug: "devices", color: "01A2FD", parent: help,
  about: "Wi-Fi, Bluetooth, the firewall, remote access, printers, scanners, displays and sound.")
category("Other software", slug: "software", color: "01A2FD", parent: help,
  about: "Installing and running Debian's software and other programs that are not part of Hewn.")

hardware = category("Hardware", slug: "hardware", color: "253E74", position: 2,
  about: "Which computers and devices work with Hewn, and how well.\n\nPost one topic per computer, with its maker and model in the title.")

ideas = category("Ideas", slug: "ideas", color: "0E7A4B", position: 3,
  about: "What should Hewn do, or do differently? One idea per topic, so people can talk about it and vote for it.")

dev = category("Development", slug: "development", color: "7A3FD1", position: 4,
  about: "Working on Hewn itself: building it, the source code, design and review.")
category("Translations", slug: "translations", color: "7A3FD1", parent: dev,
  about: "Translating Hewn's interface and guide. English and Russian come first.")
category("Under the hood", slug: "under-the-hood", color: "7A3FD1", parent: dev,
  about: "How the system is put together: the sealed system image, updates, the window system and security design.")

show = category("Show and tell", slug: "show", color: "E5484D", position: 5,
  about: "Your desktop, your wallpapers, your setup, and things you made for or with Hewn.")

lounge = category("Lounge", slug: "lounge", color: "94A3B8", position: 6, old: "General",
  about: "Anything else that people who use Hewn want to talk about. Be kind.")

about_forum = category("About the forum", slug: "site-feedback", color: "51607A", position: 7, old: "Site Feedback",
  about: "Questions and suggestions about this forum itself: how it works and how it could be better.")

team = category("Team", slug: "team", color: "0E182E", position: 8,
  permissions: { staff: :full, maintainers: :full, support: :full, contributors: :full },
  about: "For the Hewn team: maintainers, support and contributors. Not visible to anyone else.")

# --- Tags -----------------------------------------------------------------
SiteSetting.tagging_enabled = true
tag_groups = {
  "Parts of Hewn" => %w[install updates recovery encryption firewall desktop hewn-menu taskbar settings files text terminal task-manager web feedback-app help-app remote-access debian-software],
  "Devices" => %w[wifi bluetooth graphics sound sleep touchpad touchscreen printing displays],
  "Hardware results" => %w[works works-partly does-not-work],
}
tag_groups.each do |group_name, names|
  tg = TagGroup.find_or_create_by!(name: group_name)
  names.each do |n|
    t = Tag.find_or_create_by!(name: n)
    tg.tags << t unless tg.tags.include?(t)
  end
end

# --- First topics ---------------------------------------------------------
def topic(title, raw, category, pin: false, close: false)
  t = Topic.find_by(title: title)
  unless t
    post = PostCreator.create!(Discourse.system_user, title: title, raw: raw, category: category.id, skip_validations: true, skip_jobs: true)
    t = post.topic
  end
  t.update_pinned(true, false) if pin && t.pinned_at.nil?
  t.update_status("closed", true, Discourse.system_user) if close && !t.closed
  t
end

topic("Welcome to the Hewn forum", <<~MD, announce, pin: true)
  This is the place to talk about **Hewn OS**: ask for help, share what works on your computer, suggest ideas and take part in building it.

  ## Where things go

  - **Help**: something does not work, or you cannot find how to do it.
  - **Hardware**: which computers and devices work, and how well.
  - **Ideas**: what Hewn should do, or do differently.
  - **Development**: working on Hewn itself, including translations.
  - **Show and tell**: your desktop and things you made.
  - **Lounge**: everything else.

  ## Where Hewn is today

  Hewn is in development. Version 1.0 is not released, and there is nothing to download yet. The [website](https://hewnos.com) says what is built and what is planned, and [What's new](https://hewnos.com/whats-new/) says when that changes.

  ## A few house rules

  - Be kind and assume good intent. Critique ideas, not people.
  - One subject per topic, with a title that says what it is about.
  - Do not post serial numbers, passwords, keys, or other people's personal details.
  - Found a security problem? Do not post it here. See [Security](https://hewnos.com/security/) for how to report it privately.
MD

topic("How to ask for help so you get an answer fast", <<~MD, help, pin: true)
  A good question gets a good answer quickly. Please include:

  1. **What you did**, step by step.
  2. **What happened**, in the exact words on the screen if there was a message.
  3. **What you expected** to happen.
  4. **Your version of Hewn.** Open the Feedback app, choose "Versions" and copy that text.
  5. **Your computer**: maker and model, if the question is about a device.

  A screenshot helps. Look at it before you post, and cover anything private.

  Please do not post serial numbers, network names or passwords. Nobody here needs them to help you.

  When your question is answered, mark the answer or say so, so the next person with the same question finds it.
MD

topic("How to post a hardware result", <<~MD, hardware, pin: true)
  One topic per computer, please. Put the **maker and model** in the title, for example "Lenovo ThinkPad T14 Gen 3 (AMD)".

  Copy this list into your post and fill it in:

  ```
  Computer:
  Processor:
  Graphics:
  Hewn version:

  Starts from the install stick:   yes / no
  Installs:                        yes / no
  Display and brightness:          works / partly / no
  Wi-Fi:                           works / partly / no
  Bluetooth:                       works / partly / no
  Sound and microphone:            works / partly / no
  Touchpad and gestures:           works / partly / no
  Sleep and wake:                  works / partly / no
  Camera:                          works / partly / no
  Anything else:
  ```

  Then add one of the tags **works**, **works-partly** or **does-not-work**.

  Leave out serial numbers and hardware addresses. The model name is enough.

  Hewn is built for PCs with 64-bit Intel and AMD processors. The list of computers confirmed to work is built from topics like yours.
MD

topic("How ideas are handled here", <<~MD, ideas, pin: true)
  - **One idea per topic.** Say what problem it solves and for whom, not only what to build.
  - **Search first.** If the idea is already here, vote for that topic and add your own case to it.
  - **Votes are a signal.** They show the team what people care about. They do not decide by themselves what gets built.
  - The [roadmap](https://hewnos.com/roadmap/) shows what is already planned.

  Hewn has two rules that ideas are measured against: every feature has a guided way for people who are new and a direct way for people who are not, and nothing leaves your computer unless you switch it On.
MD

topic("How to take part in building Hewn", <<~MD, dev, pin: true)
  The website's [Contribute](https://hewnos.com/contribute/) page is the place to start. It says what help is wanted now.

  Ways to take part:

  - **Test on real hardware** and post the result in Hardware.
  - **Translate** the interface and the guide. See the Translations category.
  - **Report problems** with the Feedback app, or here in Help.
  - **Work on the code.** Hewn is written in Rust. The source is not public yet; when it is, this topic will say where and how to send a change.

  Questions about how the system is put together go in Under the hood. The website's [Under the hood](https://hewnos.com/under-the-hood/) page is the overview.
MD

topic("Read this first: what goes in the Team category", <<~MD, team, pin: true)
  This category is seen only by maintainers, support and contributors.

  Use it for: sorting feedback reports that need more than one person, planning, and anything that names a person who sent a report.

  Do not use it for decisions that the community should see. Those belong in the open categories.

  Feedback reports themselves live in Mission Control, not here. Link to a report by its number (HF- and six characters); do not paste its text.
MD

# The stock welcome topics that Discourse makes are replaced by the ones above.
Topic.where(user_id: Discourse.system_user.id).where("title ILIKE ?", "Welcome to %").where.not(title: "Welcome to the Hewn forum").each do |t|
  t.update_pinned(false, false)
  t.update_status("visible", false, Discourse.system_user)
end

SiteSetting.default_categories_watching_first_post = announce.id.to_s

puts "Groups: " + Group.where(name: groups.keys).order(:name).pluck(:name).join(", ")
Category.order(:position, :id).each { |c| puts "  #{c.parent_category_id ? '   - ' : ''}#{c.name} (#{c.slug})#{c.read_restricted ? ' [private]' : ''}" }
puts "Tags: #{Tag.count}; topics by the system: #{Topic.where(user_id: Discourse.system_user.id, archetype: 'regular').count}"
