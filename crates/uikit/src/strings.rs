//! UI strings: one table per language. Only English ships for now; to add
//! a language, give the `strings!` macro a second column and a second
//! static, add the variant to [`Lang`] and map it in [`strings`].

/// UI language. The interface is English-only for now (there is no
/// language setting); the type stays so that languages can be added back
/// without changing a frontend's constructor. Content in any script the fonts
/// cover (Latin, Cyrillic) is displayed regardless.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Lang {
    /// English.
    #[default]
    En,
}

macro_rules! strings {
    ($( $(#[$doc:meta])* $name:ident: $en:expr; )*) => {
        /// All translatable strings.
        #[derive(Debug)]
        pub struct Strings {
            $( $(#[$doc])* pub $name: &'static str, )*
        }
        /// English.
        pub static EN: Strings = Strings { $( $name: $en, )* };

        impl Strings {
            /// Every string with its key (for tests).
            pub fn all(&self) -> impl Iterator<Item = (&'static str, &'static str)> + '_ {
                [ $( (stringify!($name), self.$name), )* ].into_iter()
            }
        }
    };
}

strings! {
    // Generic
    back: "Back";
    cancel: "Cancel";
    retry: "Retry";
    ok: "OK";
    refresh: "Refresh";
    yes: "Yes";
    settings: "Settings";
    now: "now";
    unit_min: "min";
    unit_hour: "h";
    unit_day: "d";
    pull_to_refresh: "Pull to refresh";
    release_to_refresh: "Release to refresh";
    err_offline: "No network connection";
    err_timeout: "The server is not responding";
    err_unauthorized: "Please sign in again";
    err_server: "Server error";
    // Boot
    app_name: "MicroStation";
    app_tagline: "for Grok";
    boot_starting: "Starting…";
    // WiFi
    wifi: "Wi‑Fi";
    wifi_scanning: "Scanning…";
    wifi_none: "No networks found";
    wifi_none_hint: "Check the router and refresh";
    wifi_other: "Other network";
    wifi_saved: "Saved";
    wifi_connected: "Connected";
    wifi_open: "Open";
    wifi_forget: "Forget";
    wifi_saved_q: "This network is saved. Connect to it?";
    wifi_connecting: "Connecting…";
    wifi_failed: "Could not connect";
    wifi_retrying: "Reconnecting…";
    wifi_retry_now: "Retry now";
    wifi_rejected: "The saved password was not accepted";
    wifi_try_again: "Try again";
    wifi_enter_password: "Enter password";
    wifi_fail_password: "Wrong password";
    wifi_fail_not_found: "Network not found";
    wifi_fail_timeout: "The network does not respond";
    wifi_fail_no_ip: "No IP address received";
    wifi_fail_other: "Connection error";
    sonic_howto: "Scan the code, type the password and hold the phone close to the station";
    sonic_preparing: "Preparing…";
    sonic_waiting: "Listening…";
    sonic_hearing: "Signal found";
    sonic_receiving: "Receiving";
    sonic_failed: "Receive error";
    sonic_done: "Password received";
    // Sign-in
    signin_title: "Grok sign-in";
    signin_preparing: "Preparing…";
    signin_code: "Code";
    signin_howto: "Open the link on your phone and check the code";
    signin_waiting: "Waiting for you";
    signin_show_qr: "QR";
    signin_done: "Signed in";
    signin_fail_expired: "This code expired";
    signin_fail_network: "Cannot reach the server";
    signin_fail_denied: "Sign-in was rejected";
    signin_fail_other: "Sign-in failed";
    signin_new_code: "Get a new code";
    // Skill
    skill_title: "Bot skill";
    skill_q: "Add a skill for working with this station?";
    skill_q_short: "Add a skill for this station?";
    skill_what: "It tells your bots what this device can do and what its limits are.";
    skill_later: "Not now";
    skill_skip: "Skip";
    skill_installing: "Adding the skill…";
    skill_removing: "Removing the skill…";
    skill_done: "Skill added";
    skill_done_hint: "Your bots know what this station can do";
    skill_update_hint: "A skill update is available";
    skill_failed: "Could not add the skill";
    skill_update: "Update";
    skill_remove: "Remove";
    skill_on: "Installed";
    skill_off: "Not installed";
    skill_outdated: "Update";
    // Home
    home_chats: "Chats";
    home_bot: "Bot";
    home_unread: "New messages:";
    weekdays: "Monday|Tuesday|Wednesday|Thursday|Friday|Saturday|Sunday";
    months: "January|February|March|April|May|June|July|August|September|October|November|December";
    // Lists
    bots_title: "Chats";
    bots_empty: "No bots yet";
    bots_empty_hint: "Create a bot in the Grok app";
    bot_typing: "Typing…";
    sessions_empty: "No chats yet";
    sessions_title: "Threads";
    session_main: "Main chat";
    session_direct: "Direct message";
    session_group: "Group chat";
    session_external: "External chat";
    session_slack_dm: "Slack DM";
    session_slack_thread: "Slack thread";
    session_teams_dm: "Teams chat";
    session_teams_thread: "Teams thread";
    session_teams_group: "Teams group chat";
    session_in_dm: "in a direct message";
    session_in_slack: "in a Slack channel";
    session_in_teams: "in Microsoft Teams";
    loading: "Loading…";
    // Chat
    chat_empty: "Say something to the bot";
    chat_status_running: "Putting it together";
    chat_status_tool: "Jotting it down";
    chat_status_typing: "Typing…";
    chat_new_one: "new message";
    chat_new_many: "new messages";
    chat_dictate: "Dictate";
    chat_call: "Call";
    dict_speak: "Speak…";
    dict_release: "Release when done";
    dict_recognising: "Recognising…";
    dict_send: "Send";
    dict_redo: "Redo";
    dict_stop: "Done";
    dict_fail_nospeech: "Did not catch that. Try again";
    dict_fail_network: "Recognition is unavailable";
    dict_fail_other: "Recognition failed";
    // Call
    call_connecting: "Calling…";
    call_listening: "Listening";
    call_listening_hint: "Your turn";
    call_muted: "Microphone is off";
    call_thinking: "Thinking…";
    call_speaking: "Bot is speaking";
    call_speaking_short: "Bot speaks";
    call_interrupt: "Tap to interrupt";
    call_live: "On the call";
    call_ended: "Call ended";
    call_end_bot: "The bot ended the call";
    call_end_refused: "Calls are unavailable";
    call_end_lost: "Connection lost";
    call_end_limit: "Limit reached";
    call_mute: "Mute";
    call_unmute: "Unmute";
    call_hangup: "Hang up";
    call_you: "You";
    // Remote activity and permissions
    remote_exec: "Bot runs:";
    remote_read: "Bot reads:";
    remote_upload: "Bot uploaded:";
    remote_download: "Bot downloads:";
    remote_screen: "Bot is controlling the screen";
    perm_title: "Allow the bot?";
    perm_header: "This station";
    perm_q_exec: "Allow the bot to run commands on this station?";
    perm_q_read: "Allow the bot to read files on this station?";
    perm_q_write: "Allow the bot to write files on this station?";
    perm_q_screen: "Allow the bot to see and control this station's screen?";
    perm_q_audio: "Allow the bot to use the microphone and speaker?";
    perm_exec: "Run a command";
    perm_read: "Read files";
    perm_write: "Write files";
    perm_screen: "Control the screen";
    perm_audio: "Use audio";
    perm_once: "Allow once";
    perm_always: "Always allow";
    perm_deny: "Deny";
    // Settings
    set_account: "Account";
    set_volume: "Volume";
    set_brightness: "Brightness";
    set_permissions: "Bot access";
    set_perm_ask: "Ask";
    set_perm_always: "Allow";
    set_perm_never: "Deny";
    set_perm_q: "How should the station answer the bot's requests?";
    set_home: "Home screen";
    set_home_clock: "Clock";
    set_home_q: "The home screen shows an app. Switch back to the built-in clock?";
    set_home_keep: "Keep app";
    set_home_use_clock: "Use clock";
    set_about: "About";
    set_reboot: "Reboot";
    set_reboot_q: "Reboot the station?";
    set_reboot_yes: "Reboot";
    set_not_connected: "Not connected";
    set_signed_out: "Not signed in";
    set_signed_in_as: "Signed in as";
    set_sign_out: "Sign out";
    set_sign_in: "Sign in";
    set_sign_out_q: "Sign out?";
    set_sign_out_text: "The station will disconnect from your bots.";
    set_timezone: "Time zone";
    set_tz_hour: "1 hour";
    set_tz_quarter: "15 min";
    set_wake: "Hey Grok";
    set_wake_q: "Listen for \"Hey Grok\"?";
    set_wake_text: "When the station hears it, the last seconds of sound go to the speech service to check. Then your main bot is called, or gets what you said as a message.";
    set_wake_yes: "Turn on";
    set_on: "On";
    set_off: "Off";
    set_wake_sens: "Sensitivity";
    set_wake_sens_q: "How easily it wakes up.";
    set_wake_relaxed: "Relaxed";
    set_wake_default: "Default";
    set_wake_strict: "Strict";
    set_wake_act: "Hey Grok action";
    set_wake_msg: "Message";
    set_app: "App";
    set_updates: "Firmware updates";
    set_upd_q: "Install new versions:";
    set_upd_auto: "Automatic";
    // Wake word
    wake_calling: "Calling";
    wake_keep: "Keep talking";
    wake_listening: "Listening…";
    wake_msg_for: "Message for";
    wake_go: "Go ahead";
    wake_cancel_touch: "Tap to cancel";
    // Self-update
    upd_title: "Update";
    upd_check: "Check now";
    upd_checking: "Checking…";
    upd_current: "Up to date";
    upd_downloading: "Downloading";
    upd_ready: "Ready: restart to update";
    upd_verifying: "Verifying new firmware";
    upd_reinstall: "Re-install";
    upd_candidates: "Release candidates";
    upd_restart_q: "Restart to update to";
    upd_restart: "Restart";
    upd_later: "Later";
    upd_install_q: "Install firmware";
    upd_from_bot: "from the bot?";
    upd_running: "running";
    upd_older: "older than the running version";
    upd_install: "Install";
    // Foreground app
    app_menu_text: "Hidden apps keep running.";
    app_menu_hidden: "Running in the background.";
    app_hide: "Hide";
    app_open: "Open";
    app_stop: "Stop app";
    about_version: "Version";
    about_ip: "IP address";
    about_ram: "Free RAM";
    about_psram: "Free PSRAM";
    about_storage: "Storage";
    unit_kb: "KB";
}

/// The table for a language.
pub fn strings(lang: Lang) -> &'static Strings {
    match lang {
        Lang::En => &EN,
    }
}

/// The `i`-th item of a `|`-separated list string.
pub fn nth(list: &'static str, i: usize) -> &'static str {
    list.split('|').nth(i).unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::font::{BODY, SMALL};

    #[test]
    fn every_string_is_renderable() {
        for table in [&EN] {
            for (key, s) in table.all() {
                assert!(!s.is_empty(), "{key}");
                for ch in s.chars() {
                    assert!(
                        BODY.lookup(ch).is_some() && SMALL.lookup(ch).is_some(),
                        "{key}: {ch:?}"
                    );
                }
            }
        }
        assert_eq!(nth(EN.weekdays, 2), "Wednesday");
        assert_eq!(nth(EN.months, 11), "December");
    }
}
