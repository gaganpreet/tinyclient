//! Google Messages account sign-in using an isolated installed Chromium browser (`google.rs`).
//!
//! Follow https://docs.mau.fi/bridges/go/gmessages/authentication.html: stop at config,
//! disable device-bound sessions, and never reuse the browser profile after extraction.

use super::google::{Keep, Target};
#[cfg(test)]
use serde_json::{Map, Value};

const START: &str =
    "https://accounts.google.com/AccountChooser?continue=https://messages.google.com/web/config";
const REQUIRED: [&str; 6] = ["SID", "HSID", "SSID", "OSID", "APISID", "SAPISID"];
/// `REQUIRED` and the one optional cookie, `__Secure-1PSIDTS`.
const KEPT: [&str; 7] = ["SID", "HSID", "SSID", "OSID", "APISID", "SAPISID", "__Secure-1PSIDTS"];

pub(super) const TARGET: Target = Target {
    start: START,
    done: is_config,
    send_to: "https://messages.google.com/web/config",
    required: &REQUIRED,
    keep: Keep::Named(&KEPT),
    name: "Google Messages",
    prefix: "tinyclient-messages-",
};

pub(super) fn run() -> ! {
    super::google::run(&TARGET)
}

fn is_config(url: &str) -> bool {
    url.split(['?', '#']).next() == Some("https://messages.google.com/web/config")
}

#[cfg(test)]
fn session_cookies(cookies: &Value) -> Option<Map<String, Value>> {
    super::google::cookies(&TARGET, cookies)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn config_must_be_exact_google_https_destination() {
        assert!(is_config("https://messages.google.com/web/config"));
        assert!(is_config("https://messages.google.com/web/config?x=1"));
        for url in [
            "http://messages.google.com/web/config",
            "https://messages.google.com.evil/web/config",
            "https://messages.google.com/web/config/other",
        ] {
            assert!(!is_config(url));
        }
    }

    #[test]
    fn requires_all_cookies_and_ignores_other_domains_and_names() {
        let mut cookies: Vec<_> = REQUIRED
            .iter()
            .map(|name| json!({"name":name,"value":"secret","domain":".google.com"}))
            .collect();
        assert!(session_cookies(&json!(cookies)).is_some());
        cookies.pop();
        cookies.push(json!({"name":"SAPISID","value":"wrong","domain":"evil.google.com"}));
        assert!(session_cookies(&json!(cookies)).is_none());
        cookies.push(json!({"name":"SAPISID","value":"right","domain":".google.com"}));
        cookies.push(json!({"name":"unrelated","value":"private","domain":".google.com"}));
        cookies.push(json!({"name":"__Secure-1PSIDTS","value":"optional","domain":".google.com"}));
        let result = session_cookies(&json!(cookies)).unwrap();
        assert_eq!(result.len(), 7);
        assert_eq!(result["SAPISID"], "right");
        assert_eq!(result["__Secure-1PSIDTS"], "optional");
    }

    #[test]
    fn empty_required_cookie_is_not_a_session() {
        let cookies: Vec<_> = REQUIRED.iter().map(|name| json!({"name":name,"value":if *name == "SID" { "" } else { "secret" },"domain":".google.com"})).collect();
        assert!(session_cookies(&json!(cookies)).is_none());
    }
}
