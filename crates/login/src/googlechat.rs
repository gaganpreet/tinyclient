//! Google Chat sign-in: Google's own sign-in page in an isolated installed Chromium browser
//! (`google.rs`), continuing to chat.google.com.
//!
//! What is kept is every cookie the browser would send to Chat's own calls (`/u/0/api/`, live
//! findings V3), not a list of names: the web client sends about two dozen Google cookies, some
//! of which Google rotates, and an adapter that presents the browser should present all of them
//! (design v2 §7 R1, R9). The browser's user agent and the page's language go with them, so
//! the `User-Agent`, `Accept-Language` and the language in each request agree with the browser
//! that signed in.
//!
//! "Done" is a page on `https://chat.google.com` that has finished loading, with the account's
//! sign-in cookies set. A Workspace account that lands on `mail.google.com/chat` instead is not
//! handled yet (design v2 §8 L5): the user can open chat.google.com in that window to finish.

use super::google::{Keep, Target};

/// The sign-in page, continuing to Chat. The same AccountChooser form Messages uses: in a fresh
/// profile it shows the email field.
const START: &str = "https://accounts.google.com/AccountChooser?continue=https://chat.google.com/";

/// The address Chat's calls go to (live findings V3). Cookies are kept as a request there
/// would carry them.
const SEND_TO: &str = "https://chat.google.com/u/0/api/";

/// Present on every signed-in Google account, so a missing one means sign-in is not finished.
/// Our live check (design v2 §8 L5) replays the bootstrap with fewer cookies to see which Chat
/// needs; it can only take names out of this list. It never narrows what is kept and sent.
const REQUIRED: [&str; 3] = ["SID", "HSID", "SSID"];

pub(super) const TARGET: Target = Target {
    start: START,
    done: is_chat,
    send_to: SEND_TO,
    required: &REQUIRED,
    keep: Keep::AllSentTo,
    name: "Google Chat",
    prefix: "tinyclient-googlechat-",
};

pub(super) fn run() -> ! {
    super::google::run(&TARGET)
}

/// Any page of Chat itself. Its sign-in and error pages live on accounts.google.com, not here.
fn is_chat(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://chat.google.com") else {
        return false;
    };
    rest.is_empty() || rest.starts_with(['/', '?', '#'])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn done_is_a_page_of_chat_itself_over_https() {
        for url in [
            "https://chat.google.com",
            "https://chat.google.com/",
            "https://chat.google.com/u/0/",
            "https://chat.google.com/?hl=en",
            "https://chat.google.com/#chat/home",
        ] {
            assert!(is_chat(url), "{url}");
        }
        for url in [
            "http://chat.google.com/",
            "https://chat.google.com.example.invalid/",
            "https://chat.google.comx/",
            "https://accounts.google.com/AccountChooser?continue=https://chat.google.com/",
            "https://mail.google.com/chat/u/0/",
        ] {
            assert!(!is_chat(url), "{url}");
        }
    }

    #[test]
    fn the_sign_in_starts_on_google_and_continues_to_chat() {
        assert!(START.starts_with("https://accounts.google.com/"));
        assert!(START.ends_with("continue=https://chat.google.com/"));
        assert!(!is_chat(START));
    }

    fn cookie(name: &str, domain: &str, path: &str) -> Value {
        json!({"name": name, "value": format!("fake-{name}"), "domain": domain, "path": path,
               "secure": name.starts_with("__Secure-")})
    }

    #[test]
    fn every_cookie_sent_to_chat_is_kept_and_no_other() {
        let cookies = json!([
            cookie("SID", ".google.com", "/"),
            cookie("HSID", ".google.com", "/"),
            cookie("SSID", ".google.com", "/"),
            cookie("__Secure-1PSIDTS", ".google.com", "/"),
            cookie("SIDCC", ".google.com", "/"),
            cookie("NID", ".google.com", "/"),
            cookie("OSID", "chat.google.com", "/"),
            cookie("COMPASS", "chat.google.com", "/"),
            cookie("LSID", "accounts.google.com", "/"),
            cookie("OSID", "mail.google.com", "/"),
            cookie("__Host-GAPS", "accounts.google.com", "/"),
            cookie("OTHER", ".example.invalid", "/"),
        ]);
        let kept = super::super::google::cookies(&TARGET, &cookies).unwrap();
        let mut names: Vec<_> = kept.keys().map(String::as_str).collect();
        names.sort();
        assert_eq!(
            names,
            ["COMPASS", "HSID", "NID", "OSID", "SID", "SIDCC", "SSID", "__Secure-1PSIDTS"]
        );
        assert_eq!(kept["OSID"], "fake-OSID");
    }

    #[test]
    fn without_the_account_cookies_sign_in_is_not_finished() {
        let cookies = json!([
            cookie("SID", ".google.com", "/"),
            cookie("HSID", ".google.com", "/"),
            cookie("COMPASS", "chat.google.com", "/"),
        ]);
        assert!(super::super::google::cookies(&TARGET, &cookies).is_none());
    }

    #[test]
    fn its_profile_is_its_own() {
        assert_ne!(TARGET.prefix, super::super::messages::TARGET.prefix);
        assert!(TARGET.prefix.starts_with("tinyclient-"));
    }
}
