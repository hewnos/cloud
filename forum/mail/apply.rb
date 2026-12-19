# The look of the forum's mail and the sender's name. Run inside the container.
dir = "/shared/tmp/mail"
SiteSetting.email_custom_template = File.read("#{dir}/template.html").sub("%LOGO%", SiteSetting.site_logo_url)
SiteSetting.email_custom_css = File.read("#{dir}/mail.css")
SiteSetting.email_custom_css_compiled = File.read("#{dir}/mail.css")
SiteSetting.email_site_title = "Hewn Forum"
SiteSetting.email_prefix = "Hewn Forum"
SiteSetting.email_link_color = "#0A62C4"
SiteSetting.email_accent_bg_color = "#0B6FD6"
SiteSetting.email_accent_fg_color = "#FFFFFF"
# The summary has its own full layout and logo; wrapping it in ours shows the logo twice.
SiteSetting.apply_custom_styles_to_digest = false
load "#{dir}/texts.rb"
u = User.find_by(username: "hewnos")
{ "signup" => UserNotifications.signup(u, email_token: "EXAMPLE-ONLY"),
  "forgot" => UserNotifications.forgot_password(u, email_token: "EXAMPLE-ONLY") }.each do |name, m|
  html = Email::Renderer.new(m).html
  File.write("#{dir}/out-#{name}.html", html)
  puts "#{name}: #{m.subject} | from #{m[:from]}"
end
