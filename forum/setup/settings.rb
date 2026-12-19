# The Hewn forum's settings: open to read and to search engines, private
# by default in the ways Hewn promises. Safe to run again.
#
#   bundle exec rails runner /shared/tmp/settings.rb

want = {
  # Who can read and join.
  login_required: false,
  allow_index_in_robots_txt: true,
  must_approve_users: false,
  # Words that search engines and shared links show.
  title: "Hewn OS forum",
  site_description: "The community forum for Hewn OS, the private Linux desktop made as one piece. Get help, share what works on your computer, suggest ideas and take part.",
  short_site_description: "Help, hardware results, ideas and development for Hewn OS",
  contact_url: "https://hewnos.com/contact/",
  # Browsing: categories first, with the newest topics beside them.
  desktop_category_page_style: "categories_and_latest_topics",
  top_menu: "categories|latest|new|top",
  allow_uncategorized_topics: false,
  navigation_menu: "sidebar",
  default_navigation_menu_tags: "works|works-partly|does-not-work",
  suggested_topics: 5,
  # Answers and votes.
  fixed_category_positions: true,
  solved_enabled: true,
  allow_solved_on_all_topics: false,
  # Nothing is fetched from other companies about the people here.
  automatically_download_gravatars: false,
  external_system_avatars_enabled: false,
  # Fonts and look.
  base_font: "inter",
  heading_font: "inter",
  # Less noise for new people.
  disable_digest_emails: false,
  default_email_digest_frequency: 10080,
  # Hewn adds no AI assistant unless a person chooses one; the same goes here.
  discourse_ai_enabled: false,
  # One place to talk for now.
  chat_enabled: false,
  # Ideas can be voted on.
  topic_voting_enabled: true,
}
want.each do |k, v|
  if SiteSetting.respond_to?("#{k}=")
    begin
      SiteSetting.public_send("#{k}=", v)
      puts "set #{k}"
    rescue => e
      puts "NOT set #{k}: #{e.message[0, 120]}"
    end
  else
    puts "no such setting: #{k}"
  end
end

by_slug = ->(slug, parent = nil) { Category.find_by(slug: slug, parent_category_id: parent) }
help = by_slug.("help")
menu = %w[announcements help hardware ideas development show].filter_map { |s| by_slug.(s)&.id }
SiteSetting.default_navigation_menu_categories = menu.join("|")

# Questions in Help and its parts can have an answer marked.
if SiteSetting.respond_to?(:solved_enabled)
  ([help] + Category.where(parent_category_id: help.id).to_a).each do |c|
    c.custom_fields["enable_accepted_answers"] = "true"
    c.save_custom_fields
  end
end

# Ideas can be voted on.
ideas = by_slug.("ideas")
if ideas && defined?(DiscourseTopicVoting::CategorySetting)
  DiscourseTopicVoting::CategorySetting.find_or_create_by!(category_id: ideas.id)
  puts "voting on in Ideas"
end

# The picture that shared links show.
share = "/shared/tmp/share.jpg"
if File.exist?(share) && SiteSetting.opengraph_image.blank?
  File.open(share) do |f|
    u = UploadCreator.new(f, "hewn-share.jpg", type: "site_setting", for_site_setting: true).create_for(Discourse.system_user.id)
    SiteSetting.opengraph_image = u if u.errors.empty?
  end
end

puts "plugins: " + Discourse.plugins.map(&:name).grep(/solved|voting|assign|docs|sitemap|chat|ai\b/).join(", ")
puts [SiteSetting.login_required, SiteSetting.invite_only, SiteSetting.allow_index_in_robots_txt, SiteSetting.opengraph_image&.url].inspect
