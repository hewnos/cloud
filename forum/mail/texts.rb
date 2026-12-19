# The words of the forum's account messages. Run inside the container; see ../README.md.
TEXTS = {
  "user_notifications.signup.subject_template" => "Confirm your address for the Hewn OS forum",
  "user_notifications.signup.text_body_template" => <<~T,
    ## Welcome to the Hewn OS forum

    Confirm your email address to finish signing up.

    [Confirm my address](%{base_url}/u/activate-account/%{email_token})

    If the button does not work, copy this address into your browser:

    `%{base_url}/u/activate-account/%{email_token}`

    If you did not sign up, ignore this message and nothing happens.
  T
  "user_notifications.forgot_password.subject_template" => "Choose a new password for the Hewn OS forum",
  "user_notifications.forgot_password.text_body_template" => <<~T,
    ## Choose a new password

    We received a request to reset your Hewn OS forum password.

    [Choose a new password](%{base_url}/u/password-reset/%{email_token})

    If the button does not work, copy this address into your browser:

    `%{base_url}/u/password-reset/%{email_token}`

    If you didn’t request a reset, you can ignore this email. Your password will stay the same.
  T
  "user_notifications.set_password.subject_template" => "Set a password for the Hewn OS forum",
  "user_notifications.set_password.text_body_template" => <<~T,
    ## Set a password

    Someone asked to add a password to your account on the Hewn OS forum.

    [Choose a password](%{base_url}/u/password-reset/%{email_token})

    If the button does not work, copy this address into your browser:

    `%{base_url}/u/password-reset/%{email_token}`

    If it was not you, ignore this message.
  T
  "user_notifications.admin_login.subject_template" => "Your sign-in link for the Hewn OS forum",
  "user_notifications.admin_login.text_body_template" => <<~T,
    ## Sign in

    Someone asked to sign in to your account on the Hewn OS forum with a link.

    [Sign in](%{base_url}/session/email-login/%{email_token})

    If the button does not work, copy this address into your browser:

    `%{base_url}/session/email-login/%{email_token}`

    If it was not you, ignore this message.
  T
  "user_notifications.confirm_new_email.subject_template" => "Confirm your new address for the Hewn OS forum",
  "user_notifications.confirm_new_email.text_body_template" => <<~T,
    ## Confirm your new address

    You asked to use this email address for your account on the Hewn OS forum.

    [Confirm this address](%{base_url}/u/confirm-new-email/%{email_token})

    If the button does not work, copy this address into your browser:

    `%{base_url}/u/confirm-new-email/%{email_token}`

    If you did not ask for this change, tell the [forum team](%{base_url}/about).
  T
  "system_messages.welcome_user.subject_template" => "Welcome to the Hewn OS forum",
  "system_messages.welcome_user.text_body_template" => <<~T,
    Thanks for joining, and welcome.

    A few places to start:

    - **[Help](%{base_url}/c/help)** for questions about using Hewn.
    - **[Hardware](%{base_url}/c/hardware)** to say what works on your computer and what does not.
    - **[Ideas](%{base_url}/c/ideas)** to suggest something and vote on what others suggested.

    %{new_user_tips}

    The forum has a few [simple rules](%{base_url}/guidelines). In short: be kind, and stay on the subject.
  T
}
TEXTS.each { |key, text| TranslationOverride.upsert!("en", key, text.strip) }
puts "#{TEXTS.size} texts set"
