//! The stored session: the signed-in accounts with their cookies, and the user agent and locale of
//! the browser they came from.
//!
//! Stored as JSON:
//!
//! ```json
//! {"accounts": [{"id": "1000000001", "name": "Ada Example", "email": "ada@example.invalid",
//!                "cookies": {"SID": "…", "__Secure-1PSIDTS": "…"},
//!                "user_agent": "Mozilla/5.0 …", "locale": "en"}]}
//! ```
//!
//! One account object on its own, without the `accounts` list, reads as a session of one account,
//! so a test or the sign-in helper's own output can be handed over as it is.
//!
//! Every cookie the browser sent to chat.google.com is kept, not a chosen few (design §7 R9): the
//! request then looks like the browser's, and the cookies Google rotates (`__Secure-1PSIDTS`,
//! `SIDCC` and their kin) are merged back from each `Set-Cookie`, deletions included, so the
//! session follows the browser's instead of going stale.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

/// At most this many cookies are kept for one account. The browser sent 24 to chat.google.com in
/// our capture; Google's whole set is well under this.
const MOST_COOKIES: usize = 100;
/// Longer names or values are not Google's session cookies, and are not kept.
const LONGEST_NAME: usize = 256;
const LONGEST_VALUE: usize = 4096;
/// Names, emails, user agents and locales are cut to this many characters.
const LONGEST_TEXT: usize = 512;

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Saved {
    pub accounts: Vec<Account>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Account {
    /// The numeric Google account id. It is the tinyclient account id too.
    pub id: String,
    pub name: String,
    pub email: String,
    pub cookies: BTreeMap<String, String>,
    pub user_agent: String,
    /// The browser's language, such as `en`. It goes in `Accept-Language` and in the request
    /// header's field 4, which must agree (live findings V3).
    pub locale: String,
}

// Written by hand so that no log line, panic or test failure ever prints a cookie's value: the
// names are enough to see what a session holds.
impl std::fmt::Debug for Account {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Account")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("email", &self.email)
            .field("cookies", &self.cookies.keys().collect::<Vec<_>>())
            .field("user_agent", &self.user_agent)
            .field("locale", &self.locale)
            .finish()
    }
}

impl std::fmt::Debug for Saved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Saved").field("accounts", &self.accounts).finish()
    }
}

/// Reads a stored session. Accounts with no usable id or no cookie are left out; a session with
/// none left is an error, in words.
pub fn parse(text: &str) -> Result<Saved, String> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|_| "the Google Chat session is not readable".to_owned())?;
    let listed = match value.get("accounts") {
        Some(list) => Vec::<serde_json::Value>::deserialize(list),
        None => Ok(vec![value]),
    };
    let listed = listed.map_err(|_| "the Google Chat session is not readable".to_owned())?;
    let mut saved = Saved::default();
    for entry in listed {
        let Ok(mut account) = Account::deserialize(entry) else { continue };
        tidy(&mut account);
        if !is_account_id(&account.id) || account.cookies.is_empty() {
            continue;
        }
        if saved.accounts.iter().any(|known| known.id == account.id) {
            continue;
        }
        saved.accounts.push(account);
    }
    if saved.accounts.is_empty() {
        return Err("the Google Chat session holds no signed-in account".to_owned());
    }
    Ok(saved)
}

/// The session as stored.
pub fn to_text(saved: &Saved) -> String {
    serde_json::to_string(saved).unwrap_or_default()
}

/// The stored session with one account replaced by `account` (matched by id), for
/// `Context::save_session` after cookies rotated. `None` when the stored text is unreadable or
/// does not hold that account, so nothing is written over a session that changed meanwhile.
pub fn replace(stored: &str, account: &Account) -> Option<String> {
    let mut saved = parse(stored).ok()?;
    let slot = saved.accounts.iter_mut().find(|known| known.id == account.id)?;
    *slot = account.clone();
    Some(to_text(&saved))
}

/// A Google account id names a directory and a store key: digits only (21 in our capture).
pub fn is_account_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 32 && id.bytes().all(|b| b.is_ascii_digit())
}

/// Drops what a session must not carry and cuts what is too long.
fn tidy(account: &mut Account) {
    for text in [&mut account.name, &mut account.email, &mut account.user_agent, &mut account.locale] {
        if text.chars().count() > LONGEST_TEXT {
            *text = text.chars().take(LONGEST_TEXT).collect();
        }
    }
    // A locale goes into a header as it is: only the characters a language tag has.
    if !account.locale.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        account.locale.clear();
    }
    if account.user_agent.chars().any(char::is_control) {
        account.user_agent.clear();
    }
    account.cookies.retain(|name, value| cookie_ok(name, value));
    while account.cookies.len() > MOST_COOKIES {
        account.cookies.pop_last();
    }
}

/// A cookie that can be sent back as it is, in a header.
fn cookie_ok(name: &str, value: &str) -> bool {
    let token = |b: u8| b.is_ascii_graphic() && !b"()<>@,;:\\\"/[]?={}".contains(&b);
    let octet = |b: u8| b.is_ascii_graphic() && !b",;\\".contains(&b);
    !name.is_empty()
        && name.len() <= LONGEST_NAME
        && value.len() <= LONGEST_VALUE
        && name.bytes().all(token)
        && value.bytes().all(octet)
}

/// The `Cookie` header for a request to Google Chat.
pub fn cookie_header(account: &Account) -> String {
    let mut header = String::new();
    for (name, value) in &account.cookies {
        if !header.is_empty() {
            header.push_str("; ");
        }
        header.push_str(name);
        header.push('=');
        header.push_str(value);
    }
    header
}

/// Takes in the cookies a response set. True when any changed, so the session is saved again. A
/// cookie set with `Max-Age=0` or an `Expires` in the past is removed, and one for a `Domain`
/// other than `chat.google.com` or `.google.com` is ignored.
pub fn merge_set_cookie(account: &mut Account, headers: &[&str]) -> bool {
    merge_at(account, headers, now())
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// [`merge_set_cookie`] at a given time, in Unix seconds, so tests do not depend on the clock.
fn merge_at(account: &mut Account, headers: &[&str], now: i64) -> bool {
    let mut changed = false;
    for header in headers {
        let Some(set) = SetCookie::read(header, now) else { continue };
        if !set.ours {
            continue;
        }
        if set.gone {
            changed |= account.cookies.remove(set.name).is_some();
            continue;
        }
        if !cookie_ok(set.name, set.value) {
            continue;
        }
        if account.cookies.get(set.name).map(String::as_str) == Some(set.value) {
            continue;
        }
        if !account.cookies.contains_key(set.name) && account.cookies.len() >= MOST_COOKIES {
            continue;
        }
        account.cookies.insert(set.name.to_owned(), set.value.to_owned());
        changed = true;
    }
    changed
}

/// What one `Set-Cookie` line says.
struct SetCookie<'a> {
    name: &'a str,
    value: &'a str,
    /// The cookie is deleted: `Max-Age` of zero or less, or an `Expires` in the past.
    gone: bool,
    /// The cookie would be sent to chat.google.com: no `Domain` (it is the answering host's), or
    /// `chat.google.com` or `google.com`.
    ours: bool,
}

impl<'a> SetCookie<'a> {
    fn read(line: &'a str, now: i64) -> Option<SetCookie<'a>> {
        let mut parts = line.split(';');
        let (name, value) = parts.next()?.split_once('=')?;
        let (name, mut value) = (name.trim(), value.trim());
        if name.is_empty() {
            return None;
        }
        if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
            value = &value[1..value.len() - 1];
        }
        let (mut max_age, mut expires, mut ours) = (None, None, true);
        for attribute in parts {
            let (key, val) = attribute.split_once('=').unwrap_or((attribute, ""));
            let (key, val) = (key.trim(), val.trim());
            if key.eq_ignore_ascii_case("max-age") {
                // RFC 6265 5.2.2: anything but an optional minus and digits is ignored.
                let digits = val.strip_prefix('-').unwrap_or(val);
                if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                    max_age = Some(if val.starts_with('-') { -1 } else { digits.parse::<i64>().unwrap_or(i64::MAX) });
                }
            } else if key.eq_ignore_ascii_case("expires") {
                expires = http_date(val);
            } else if key.eq_ignore_ascii_case("domain") {
                let domain = val.trim_start_matches('.').to_ascii_lowercase();
                ours = domain.is_empty() || domain == "chat.google.com" || domain == "google.com";
            }
        }
        // Max-Age wins over Expires (RFC 6265 5.3 step 3).
        let gone = match (max_age, expires) {
            (Some(age), _) => age <= 0,
            (None, Some(at)) => at <= now,
            (None, None) => false,
        };
        Some(SetCookie { name, value, gone, ours })
    }
}

/// A cookie date in Unix seconds: `Wed, 21 Oct 2015 07:28:00 GMT`, and the dashed form Google
/// uses to delete a cookie, `Thu, 01-Jan-1970 00:00:01 GMT`. Read by the rules of RFC 6265 5.1.1:
/// the time, the day, the month and the year are found by their shapes, in any order.
fn http_date(text: &str) -> Option<i64> {
    const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
    let (mut time, mut day, mut month, mut year) = (None, None, None, None);
    for token in text.split(|c: char| !(c.is_ascii_alphanumeric() || c == ':')).filter(|t| !t.is_empty()) {
        if time.is_none() && token.contains(':') {
            let parts: Vec<i64> = token.split(':').map(|p| p.parse().ok()).collect::<Option<_>>()?;
            if let [h, m, s] = parts[..] {
                time = Some((h, m, s));
                continue;
            }
            return None;
        }
        let digits = token.bytes().all(|b| b.is_ascii_digit());
        if day.is_none() && digits && token.len() <= 2 {
            day = token.parse::<i64>().ok();
        } else if month.is_none() && token.len() >= 3 {
            if let Some(m) = MONTHS.iter().position(|m| token[..3].eq_ignore_ascii_case(m)) {
                month = Some(m as i64 + 1);
            } else if year.is_none() && digits && token.len() == 4 {
                year = token.parse::<i64>().ok();
            }
        } else if year.is_none() && digits && (token.len() == 4 || token.len() == 2) {
            year = token.parse::<i64>().ok();
        }
    }
    let (h, m, s) = time?;
    let (day, month, mut year) = (day?, month?, year?);
    if year < 70 {
        year += 2000;
    } else if year < 100 {
        year += 1900;
    }
    if !(1..=31).contains(&day) || h > 23 || m > 59 || s > 59 || year < 1601 {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86_400 + h * 3600 + m * 60 + s)
}

/// Days since 1970-01-01 of a date in the proleptic Gregorian calendar (H. Hinnant's algorithm).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    // Invented throughout: no value here is, or looks like, a real cookie.
    fn ada() -> Account {
        let mut account = Account {
            id: "1000000001".into(),
            name: "Ada Example".into(),
            email: "ada@example.invalid".into(),
            user_agent: "Mozilla/5.0 (X11; Linux x86_64) Example/1.0".into(),
            locale: "en".into(),
            ..Account::default()
        };
        for (name, value) in [("SID", "fakesid01"), ("__Secure-1PSIDTS", "fakets01"), ("SIDCC", "fakecc01")] {
            account.cookies.insert(name.into(), value.into());
        }
        account
    }

    #[test]
    fn a_saved_session_reads_back_as_it_was_written() {
        let saved = Saved { accounts: vec![ada()] };
        let read = parse(&to_text(&saved)).unwrap();
        assert_eq!(read.accounts.len(), 1);
        let account = &read.accounts[0];
        assert_eq!(account.id, "1000000001");
        assert_eq!(account.name, "Ada Example");
        assert_eq!(account.email, "ada@example.invalid");
        assert_eq!(account.locale, "en");
        assert_eq!(account.user_agent, "Mozilla/5.0 (X11; Linux x86_64) Example/1.0");
        assert_eq!(account.cookies, ada().cookies);
    }

    #[test]
    fn one_account_alone_is_a_session_of_one() {
        let text = r#"{"id":"1000000002","cookies":{"SID":"fakesid02"},"user_agent":"Example/2","locale":"de"}"#;
        let saved = parse(text).unwrap();
        assert_eq!(saved.accounts.len(), 1);
        assert_eq!(saved.accounts[0].id, "1000000002");
        assert_eq!(saved.accounts[0].locale, "de");
        assert_eq!(saved.accounts[0].name, "");
    }

    #[test]
    fn accounts_that_cannot_sign_in_are_left_out() {
        let text = r#"{"accounts":[
            {"id":"ada@example.invalid","cookies":{"SID":"x"}},
            {"id":"1000000003","cookies":{}},
            {"id":"../1000000004","cookies":{"SID":"x"}},
            {"id":"1000000005","cookies":{"SID":"fakesid05","bad name":"x","SIDCC":"has;semicolon"}},
            {"id":"1000000005","cookies":{"SID":"duplicate"}}
        ]}"#;
        let saved = parse(text).unwrap();
        assert_eq!(saved.accounts.len(), 1);
        let account = &saved.accounts[0];
        assert_eq!(account.id, "1000000005");
        assert_eq!(account.cookies.len(), 1);
        assert_eq!(account.cookies["SID"], "fakesid05");
        assert!(parse(r#"{"accounts":[]}"#).is_err());
        assert!(parse("not json").is_err());
        assert!(parse(r#"{"accounts":"no"}"#).is_err());
    }

    #[test]
    fn a_header_carrying_a_locale_or_agent_cannot_be_split() {
        let text = r#"{"id":"1000000006","cookies":{"SID":"x"},"locale":"en\r\nX-Evil: 1","user_agent":"A\nB"}"#;
        let account = &parse(text).unwrap().accounts[0];
        assert_eq!(account.locale, "");
        assert_eq!(account.user_agent, "");
    }

    #[test]
    fn debug_output_names_cookies_but_never_shows_them() {
        let shown = format!("{:?}", Saved { accounts: vec![ada()] });
        assert!(shown.contains("__Secure-1PSIDTS"));
        assert!(!shown.contains("fakets01"));
        assert!(!shown.contains("fakesid01"));
    }

    #[test]
    fn the_cookie_header_sends_every_cookie() {
        assert_eq!(cookie_header(&ada()), "SID=fakesid01; SIDCC=fakecc01; __Secure-1PSIDTS=fakets01");
        assert_eq!(cookie_header(&Account::default()), "");
    }

    #[test]
    fn replace_rewrites_one_account_and_keeps_the_rest() {
        let mut other = ada();
        other.id = "1000000007".into();
        let stored = to_text(&Saved { accounts: vec![ada(), other] });
        let mut rotated = ada();
        rotated.cookies.insert("SIDCC".into(), "fakecc02".into());
        let saved = parse(&replace(&stored, &rotated).unwrap()).unwrap();
        assert_eq!(saved.accounts.len(), 2);
        assert_eq!(saved.accounts[0].cookies["SIDCC"], "fakecc02");
        assert_eq!(saved.accounts[1].id, "1000000007");
        let mut stranger = ada();
        stranger.id = "1000000099".into();
        assert_eq!(replace(&stored, &stranger), None);
    }

    const NOW: i64 = 1_793_000_000; // 2026-10-26

    #[test]
    fn a_rotated_cookie_replaces_the_old_one() {
        let mut account = ada();
        let changed = merge_at(
            &mut account,
            &["__Secure-1PSIDTS=fakets02; expires=Fri, 05-Nov-2027 10:00:00 GMT; path=/; domain=.google.com; Secure; HttpOnly; priority=high; SameSite=none"],
            NOW,
        );
        assert!(changed);
        assert_eq!(account.cookies["__Secure-1PSIDTS"], "fakets02");
        // The same value again is no change, so nothing is saved.
        assert!(!merge_at(&mut account, &["__Secure-1PSIDTS=fakets02; Domain=.google.com"], NOW));
    }

    #[test]
    fn a_new_cookie_for_chat_is_kept() {
        let mut account = ada();
        assert!(merge_at(&mut account, &["COMPASS=fakecompass; Path=/; Secure; HttpOnly"], NOW));
        assert!(merge_at(&mut account, &["OTZ=fakeotz; Domain=chat.google.com"], NOW));
        assert_eq!(account.cookies["COMPASS"], "fakecompass");
        assert_eq!(account.cookies["OTZ"], "fakeotz");
    }

    #[test]
    fn a_deleted_cookie_is_removed() {
        let mut account = ada();
        assert!(merge_at(&mut account, &["SIDCC=; Max-Age=0; Domain=.google.com"], NOW));
        assert!(!account.cookies.contains_key("SIDCC"));
        assert!(merge_at(&mut account, &["SID=EXPIRED; Domain=.google.com; Expires=Thu, 01-Jan-1970 00:00:01 GMT"], NOW));
        assert!(!account.cookies.contains_key("SID"));
        // Deleting what is not there changes nothing.
        assert!(!merge_at(&mut account, &["SID=; Max-Age=-1"], NOW));
        assert_eq!(account.cookies.len(), 1);
    }

    #[test]
    fn max_age_wins_over_expires() {
        let mut account = ada();
        let line = "SIDCC=fakecc03; Expires=Thu, 01 Jan 1970 00:00:01 GMT; Max-Age=3600";
        assert!(merge_at(&mut account, &[line], NOW));
        assert_eq!(account.cookies["SIDCC"], "fakecc03");
    }

    #[test]
    fn a_cookie_for_another_site_is_ignored() {
        let mut account = ada();
        assert!(!merge_at(&mut account, &["SID=elsewhere; Domain=.youtube.com"], NOW));
        assert!(!merge_at(&mut account, &["NID=x; Domain=mail.google.com"], NOW));
        assert!(!merge_at(&mut account, &["SID=x; Domain=notgoogle.com"], NOW));
        assert!(!merge_at(&mut account, &["SIDCC=; Max-Age=0; Domain=example.invalid"], NOW));
        assert_eq!(account.cookies, ada().cookies);
        assert!(!merge_at(&mut account, &["no equals sign", "=novalue", ""], NOW));
    }

    #[test]
    fn cookie_dates_read_in_both_forms() {
        assert_eq!(http_date("Thu, 01-Jan-1970 00:00:01 GMT"), Some(1));
        assert_eq!(http_date("Wed, 21 Oct 2015 07:28:00 GMT"), Some(1_445_412_480));
        assert_eq!(http_date("Sun, 29-Feb-2032 23:59:59 GMT"), Some(1_961_711_999));
        assert_eq!(http_date("Thu, 01-Jan-70 00:00:01 GMT"), Some(1));
        assert_eq!(http_date("tomorrow"), None);
        assert_eq!(http_date("Wed, 41 Oct 2015 07:28:00 GMT"), None);
    }
}
