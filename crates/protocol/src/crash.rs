//! What a panic leaves behind. Each process installs [`install_panic_hook`] first thing: a panic
//! is written, redacted, to stderr and to `crash.log` in the support directory, so "it closed on
//! its own" can be read afterwards. A panic on a thread other than `main` still ends only that
//! thread; chatd answers each connection on its own thread for that reason.

use std::io::Write;
use std::ops::Range;

/// Under [`crate::support_dir`]. Every process appends to it; it is cut back to nothing once it
/// passes [`CRASH_LOG_LIMIT`].
pub const CRASH_LOG: &str = "crash.log";
pub const CRASH_LOG_LIMIT: u64 = 256 * 1024;

/// Takes anything that could be a credential out of text that is about to be logged. A websocket
/// address can carry a token, and a library prints the address when it cannot connect.
///
/// What goes: Slack tokens (`xoxc-`, `xoxd-`, `xoxp-`, `xoxb-`, `xoxe-` and the like), Discord
/// tokens (three base64url parts joined by dots, no prefix) and JWTs, the values of the
/// `Authorization`, `X-Skypetoken` and `Authentication` headers and of `Bearer`, the values of
/// signed or credential URL parameters (`token=`, `hm=`, `tempauth=`, `sig=`,
/// `X-Amz-Signature=`, ...) and of JSON fields such as `"token"` and `"skypetoken"`. For Signal:
/// the account password in a socket address (`password=`) and as Basic credentials, the key in
/// a device-link address (`pub_key=`), and the key to the account's state (`"vault"`). For
/// Google Chat: the whole value of `Cookie` and `Set-Cookie`, the values of Google's session
/// cookies (`SID=`, `SAPISID=`, `COMPASS=`, every `__Secure-` and `__Host-` name, ...), also
/// in JSON (`"SID":"…"`, `{"name":"SID","value":"…"}`), the `x-framework-xsrf-token` header,
/// the page's `"SMqcke"`, `"WZsZ1e"` and `"FdrFJe"` values, `SAPISIDHASH` values, the
/// channel's `csessionid=`, `gsessionid=` and `f.sid=`, and `key=` on Google hosts. A JSON field
/// is also found escaped inside another JSON string (`\"SMqcke\":\"…\"`).
pub fn redact(text: &str) -> String {
    let text = strip_google_keys(&strip_userinfo(&strip_pem(text)));
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < text.len() {
        let boundary = text[..at].chars().next_back().is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_' && c != '-' && c != '.');
        if boundary {
            if let Some((keep, skip)) = secret_at(&text[at..]) {
                out.push_str(&text[at..at + keep]);
                out.push_str(REDACTED);
                at += skip;
                continue;
            }
        }
        let c = text[at..].chars().next().unwrap_or(' ');
        out.push(c);
        at += c.len_utf8();
    }
    out
}

const REDACTED: &str = "[redacted]";

/// Prefixes that are the start of a credential: the whole word goes.
const PREFIXED: [&str; 11] = ["xoxc-", "xoxd-", "xoxs-", "xoxp-", "xoxb-", "xoxe-", "xoxe.", "xoxa-", "xoxr-", "xapp-", "mfa."];
/// Headers whose value is a credential: the name stays, the value (scheme included) goes.
const HEADERS: [&str; 6] = ["authorization:", "proxy-authorization:", "x-skypetoken:", "authentication:", "x-ms-skypetoken:", "x-framework-xsrf-token:"];
/// Headers that carry many cookies at once: everything to the end of the line goes, since a
/// cookie we do not name can still be a credential.
const COOKIE_HEADERS: [&str; 2] = ["set-cookie:", "cookie:"];
/// Google's session cookies, as `name=` (cookie names are case-sensitive): the name stays.
const COOKIES: [&str; 11] = ["SID=", "HSID=", "SSID=", "OSID=", "APISID=", "SAPISID=", "COMPASS=", "NID=", "SIDCC=", "AEC=", "SOCS="];
/// Cookie name prefixes the browser keeps for secure cookies. Every cookie so named is a
/// credential or close enough to one (`__Secure-1PSID`, `__Secure-3PSIDTS`, `__Host-GAPS`).
const COOKIE_PREFIXES: [&str; 2] = ["__Secure-", "__Host-"];
/// Schemes of Google's hashed-cookie authorization, as they appear before the value.
const COOKIE_HASHES: [&str; 3] = ["sapisidhash ", "sapisid1phash ", "sapisid3phash "];
/// URL or form parameters whose value is a credential or a signature: the name stays.
const PARAMS: [&str; 20] = [
    "token=", "access_token=", "refresh_token=", "id_token=", "skypetoken=", "hm=", "tempauth=", "sig=",
    "x-amz-signature=", "x-amz-credential=", "x-amz-security-token=", "signature=", "code=", "password=", "pub_key=",
    "a=ice-pwd:", "a=fingerprint:", "csessionid=", "f.sid=",
    "gsessionid=",
];
/// JSON fields whose string value is a credential. `SMqcke`, `WZsZ1e` and `FdrFJe` are values
/// in the Google Chat page's JSON that the client sends back as session identifiers.
const FIELDS: [&str; 14] = [
    "token", "access_token", "refresh_token", "id_token", "skypetoken", "authorization", "password", "vault", "cookie",
    "set-cookie", "x-framework-xsrf-token", "smqcke", "wzsz1e", "fdrfje",
];
/// Hosts whose `key=` URL parameter is an API key we were given, not an ordinary word.
const GOOGLE_HOSTS: [&str; 2] = ["google.com", "googleapis.com"];

fn starts_with_ignore_case(text: &str, prefix: &str) -> bool {
    text.len() >= prefix.len() && text.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

/// Where a value ends: at white space, or at a character that closes a parameter, a quote or
/// a bracket.
fn value_end(text: &str, from: usize) -> usize {
    text[from..].find(|c: char| c.is_whitespace() || matches!(c, '&' | '"' | '\'' | ')' | ',' | ';' | '<' | '>' | ']' | '}')).map_or(text.len(), |end| from + end)
}

fn base64url(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'-'
}

/// A credential starting at the front of `text`, at a word boundary: how many bytes to keep as
/// they are (a header's or a parameter's name), and how many it takes in all.
fn secret_at(text: &str) -> Option<(usize, usize)> {
    if let Some(prefix) = PREFIXED.iter().find(|prefix| text.starts_with(**prefix)) {
        let end = value_end(text, prefix.len());
        return (end > prefix.len()).then_some((0, end));
    }
    if let Some(header) = COOKIE_HEADERS.iter().find(|header| starts_with_ignore_case(text, header)) {
        let keep = header.len() + text[header.len()..].len() - text[header.len()..].trim_start_matches([' ', '\t']).len();
        let end = text[keep..].find(['\r', '\n', '"']).map_or(text.len(), |end| keep + end);
        return (end > keep).then_some((keep, end));
    }
    if let Some(cookie) = COOKIES.iter().find(|cookie| text.starts_with(**cookie)) {
        let end = value_end(text, cookie.len());
        return (end > cookie.len()).then_some((cookie.len(), end));
    }
    if let Some(prefix) = COOKIE_PREFIXES.iter().find(|prefix| text.starts_with(**prefix)) {
        let name = text[prefix.len()..].find(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-').map_or(text.len(), |end| prefix.len() + end);
        if name > prefix.len() && text[name..].starts_with('=') {
            let end = value_end(text, name + 1);
            return (end > name + 1).then_some((name + 1, end));
        }
    }
    if let Some(scheme) = COOKIE_HASHES.iter().find(|scheme| starts_with_ignore_case(text, scheme)) {
        let end = value_end(text, scheme.len());
        return (end > scheme.len()).then_some((scheme.len(), end));
    }
    if let Some(header) = HEADERS.iter().find(|header| starts_with_ignore_case(text, header)) {
        let keep = header.len() + text[header.len()..].len() - text[header.len()..].trim_start_matches([' ', '\t']).len();
        let mut from = keep;
        // The scheme goes with the value: `Bearer abc`, `Basic abc`, `skypetoken=abc`.
        let word = value_end(text, from);
        if word < text.len() && text[word..].starts_with(' ') && text[from..word].chars().all(|c| c.is_ascii_alphabetic()) {
            from = word + 1;
        }
        let end = value_end(text, from);
        return (end > keep).then_some((keep, end));
    }
    if starts_with_ignore_case(text, "bearer ") {
        let end = value_end(text, "bearer ".len());
        return (end > "bearer ".len()).then_some((0, end));
    }
    if let Some(param) = PARAMS.iter().find(|param| starts_with_ignore_case(text, param)) {
        let end = value_end(text, param.len());
        return (end > param.len()).then_some((param.len(), end));
    }
    // JSON as it is (`"token":"…"`), or escaped inside another JSON string (`\"token\":\"…\"`),
    // as a page's inline data is.
    let quote = if text.starts_with("\\\"") { "\\\"" } else { "\"" };
    if let Some((key, value)) = json_pair(text, quote) {
        let name = &text[key];
        // A cookie as an object, as browsers and cookie files write one: `{"name":"SID",
        // "value":"…"}`. The value is taken whichever of the two comes first.
        let found = if name == "name" && cookie_name(&text[value.clone()]) {
            json_key_in_object(text, value.end, quote, "value")
        } else if name == "value" && json_key_in_object(text, value.end, quote, "name").is_some_and(|other| cookie_name(&text[other])) {
            Some(value)
        } else if FIELDS.iter().any(|field| field.eq_ignore_ascii_case(name)) || cookie_name(name) {
            Some(value)
        } else {
            None
        };
        if let Some(value) = found {
            return (!value.is_empty()).then_some((value.start, value.end));
        }
    }
    if text.starts_with("eyJ") {
        if let Some(end) = jwt_at(text) {
            return Some((0, end));
        }
    }
    dotted_token(text).map(|end| (0, end))
}

/// Whether a name, standing alone as a JSON key or value, is one of Google's session cookies.
fn cookie_name(name: &str) -> bool {
    COOKIES.iter().any(|cookie| cookie.strip_suffix('=') == Some(name))
        || COOKIE_PREFIXES.iter().any(|prefix| name.len() > prefix.len() && name.starts_with(prefix))
}

/// A JSON string at the front of `text`, quoted with `quote` (`"`, or `\"` when it is escaped
/// inside another string): where what is inside it starts and ends.
fn json_string(text: &str, quote: &str) -> Option<Range<usize>> {
    let inside = text.strip_prefix(quote)?;
    let mut escaped = false;
    let close = if quote == "\"" {
        inside.find(|c: char| {
            let close = c == '"' && !escaped;
            escaped = c == '\\' && !escaped;
            close
        })?
    } else {
        inside.find(quote)?
    };
    Some(quote.len()..quote.len() + close)
}

/// A JSON key and its string value at the front of `text`: where each one's text is.
fn json_pair(text: &str, quote: &str) -> Option<(Range<usize>, Range<usize>)> {
    let key = json_string(text, quote)?;
    let value_at = text[key.end + quote.len()..].trim_start().strip_prefix(':')?.trim_start();
    let offset = text.len() - value_at.len();
    let value = json_string(value_at, quote)?;
    Some((key, offset + value.start..offset + value.end))
}

/// Where the string value of `key` is in `text`, looking from `from` to the end of the JSON
/// object, which for a cookie is a few hundred bytes.
fn json_key_in_object(text: &str, from: usize, quote: &str, key: &str) -> Option<Range<usize>> {
    let object = from..text[from..].find('}').map_or(text.len(), |end| from + end);
    let needle = format!("{quote}{key}{quote}");
    let mut at = object.start;
    while let Some(found) = text[at..object.end].find(&needle) {
        at += found;
        if let Some((_, value)) = json_pair(&text[at..], quote) {
            return Some(at + value.start..at + value.end);
        }
        at += needle.len();
    }
    None
}

fn jwt_at(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut at = 0;
    let mut parts = [0usize; 3];
    for (ix, part) in parts.iter_mut().enumerate() {
        let start = at;
        while at < bytes.len() && base64url(bytes[at]) {
            at += 1;
        }
        *part = at - start;
        if ix < 2 {
            if bytes.get(at) != Some(&b'.') {
                return None;
            }
            at += 1;
        }
    }
    let ends_clean = bytes.get(at).is_none_or(|c| !base64url(*c) && *c != b'.');
    (parts[0] >= 10 && parts[1] >= 4 && parts[2] >= 4 && ends_clean).then_some(at)
}

fn strip_pem(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("-----BEGIN ") {
        out.push_str(&rest[..start]);
        let after = &rest[start..];
        if let Some(end_at) = after.find("-----END ") {
            let tail = &after[end_at + "-----END ".len()..];
            if let Some(close) = tail.find("-----") {
                out.push_str(REDACTED);
                rest = &tail[close + 5..];
                continue;
            }
        }
        out.push_str("-----BEGIN ");
        rest = &after["-----BEGIN ".len()..];
    }
    out.push_str(rest);
    out
}

fn strip_userinfo(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while let Some(rel) = text[at..].find("://") {
        let scheme_end = at + rel;
        out.push_str(&text[at..scheme_end + 3]);
        let auth = scheme_end + 3;
        let rest = &text[auth..];
        if let Some(at_sign) = rest.find('@') {
            let userinfo = &rest[..at_sign];
            if userinfo.contains(':') && !userinfo.contains('/') && !userinfo.contains(char::is_whitespace) {
                out.push_str(REDACTED);
                out.push('@');
                at = auth + at_sign + 1;
                continue;
            }
        }
        at = auth;
    }
    out.push_str(&text[at..]);
    out
}

/// Takes the value of `key=` out of every address on a Google host. Elsewhere `key=` is too
/// common a name to take on sight.
fn strip_google_keys(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while let Some(rel) = text[at..].find("://") {
        let start = at + rel + 3;
        let end = text[start..].find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>')).map_or(text.len(), |end| start + end);
        let address = &text[start..end];
        let authority = &address[..address.find(['/', '?', '#']).unwrap_or(address.len())];
        let host = authority.rsplit('@').next().unwrap_or("").split(':').next().unwrap_or("").to_ascii_lowercase();
        let google = GOOGLE_HOSTS.iter().any(|domain| host == *domain || host.strip_suffix(domain).is_some_and(|sub| sub.ends_with('.')));
        out.push_str(&text[at..start]);
        if google {
            out.push_str(&without_key(address));
        } else {
            out.push_str(address);
        }
        at = end;
    }
    out.push_str(&text[at..]);
    out
}

fn without_key(address: &str) -> String {
    let mut out = String::with_capacity(address.len());
    let mut rest = address;
    while let Some(found) = [rest.find("?key="), rest.find("&key=")].into_iter().flatten().min() {
        let from = found + "?key=".len();
        let end = rest[from..].find(['&', '#']).map_or(rest.len(), |end| from + end);
        out.push_str(&rest[..from]);
        if end > from {
            out.push_str(REDACTED);
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// A Discord token or a JWT: three base64url parts joined by dots, long enough that no version
/// number, address or file name is one. Answers where it ends.
fn dotted_token(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut at = 0;
    let mut parts = [0usize; 3];
    for (ix, part) in parts.iter_mut().enumerate() {
        let start = at;
        while at < bytes.len() && base64url(bytes[at]) {
            at += 1;
        }
        *part = at - start;
        if ix < 2 {
            if bytes.get(at) != Some(&b'.') {
                return None;
            }
            at += 1;
        }
    }
    let ends_clean = bytes.get(at).is_none_or(|c| !base64url(*c) && *c != b'.');
    (parts[0] >= 18 && parts[1] >= 5 && parts[2] >= 20 && ends_clean).then_some(at)
}

/// Replaces the default panic message with one entry, redacted, naming the process and thread,
/// on stderr and appended to `crash.log`.
pub fn install_panic_hook(process: &'static str) {
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let backtrace = std::backtrace::Backtrace::force_capture();
        let entry = redact(&format!(
            "{process} panicked at unix {at} on thread {}: {info}\n{backtrace}\n",
            thread.name().unwrap_or("unnamed"),
        ));
        let _ = std::io::stderr().write_all(entry.as_bytes());
        record(&crate::support_dir().join(CRASH_LOG), &entry);
    }));
}

/// Adds `entry` to the crash log at `path`. A log that has grown past [`CRASH_LOG_LIMIT`] is
/// started over first. The file is owner-only (on Unix), since a panic's text can name paths and
/// what the program was doing.
fn record(path: &std::path::Path, entry: &str) {
    if std::fs::metadata(path).is_ok_and(|meta| meta.len() > CRASH_LOG_LIMIT) {
        let _ = std::fs::remove_file(path);
    }
    if let Ok(mut log) = crate::private::append(path) {
        let _ = log.write_all(entry.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::redact;

    #[test]
    fn a_logged_address_or_header_loses_its_credential() {
        let logged = redact("Unable to connect to wss://wss-primary.slack.com/?token=xoxc-12-ab_C&batch=1 (timed out)");
        assert_eq!(logged, "Unable to connect to wss://wss-primary.slack.com/?token=[redacted]&batch=1 (timed out)");
        assert_eq!(redact("cookie d=xoxd-abc%2Fdef rejected"), "cookie d=[redacted] rejected");
        assert_eq!(redact("authorization: Bearer eyJabc.def rejected"), "authorization: [redacted] rejected");
        assert_eq!(redact("410 Gone"), "410 Gone");
        assert_eq!(redact("a=ice-pwd:secret"), "a=ice-pwd:[redacted]");
        assert!(!redact("-----BEGIN PRIVATE KEY-----\nabc\n-----END PRIVATE KEY-----").contains("BEGIN"));
        assert!(!redact("https://user:pass@host/").contains("user:pass"));
    }

    #[test]
    fn every_kind_of_credential_goes_and_ordinary_text_stays() {
        // Slack, every prefix.
        for token in ["xoxe-1-abc", "xoxe.xoxp-1-abc", "xoxp-12-34-ab", "xoxb-12-34-ab"] {
            assert_eq!(redact(&format!("sent {token} here")), "sent [redacted] here", "{token}");
        }
        // Discord: three base64url parts, no prefix, wherever they sit.
        let discord = "aaaaaaaaaaaaaaaaaa.bbbbb.cccccccccccccccccccc";
        assert_eq!(redact(&format!("Authorization header was {discord}")), "Authorization header was [redacted]");
        assert_eq!(redact(&format!("{{\"t\":\"{discord}\"}}")), "{\"t\":\"[redacted]\"}");
        // Headers keep their name.
        assert_eq!(redact("X-Skypetoken: eyJhbGciOi.abc.def next"), "X-Skypetoken: [redacted] next");
        assert_eq!(redact("Authorization: skypetoken=abc123 sent"), "Authorization: [redacted] sent");
        assert_eq!(redact("AUTHORIZATION:Basic dXNlcjpwYXNz"), "AUTHORIZATION:[redacted]");
        assert_eq!(redact("with bearer abc.def"), "with [redacted]");
        // Signed addresses keep the parameter's name, lose its value.
        assert_eq!(
            redact("https://cdn.discordapp.com/a.png?ex=1&is=2&hm=0f9e8d7c&size=64"),
            "https://cdn.discordapp.com/a.png?ex=1&is=2&hm=[redacted]&size=64"
        );
        assert_eq!(redact("https://x.sharepoint.com/f?tempauth=v1.eyJ0eXAi&x=1"), "https://x.sharepoint.com/f?tempauth=[redacted]&x=1");
        assert_eq!(redact("https://a.blob.core.windows.net/b?sv=2020&sig=Zm9v%2B"), "https://a.blob.core.windows.net/b?sv=2020&sig=[redacted]");
        assert_eq!(
            redact("https://s3.amazonaws.com/k?X-Amz-Date=1&X-Amz-Signature=abcdef0123"),
            "https://s3.amazonaws.com/k?X-Amz-Date=1&X-Amz-Signature=[redacted]"
        );
        // JSON fields.
        assert_eq!(redact(r#"{"skypetoken": "abc\"def", "ok": true}"#), r#"{"skypetoken": "[redacted]", "ok": true}"#);
        // Signal: the account password on a socket address, a device link's key, the state's key.
        assert_eq!(
            redact("wss://chat.signal.org/v1/websocket/?login=1b2c&password=s3cr3tPassw0rd closed"),
            "wss://chat.signal.org/v1/websocket/?login=1b2c&password=[redacted] closed"
        );
        assert_eq!(redact("sgnl://linkdevice?uuid=Ab12&pub_key=BQx%2Fy9"), "sgnl://linkdevice?uuid=Ab12&pub_key=[redacted]");
        assert_eq!(redact(r#"{"aci":"1b2c","vault":"00ff00ff"}"#), r#"{"aci":"1b2c","vault":"[redacted]"}"#);
        // Nothing ordinary is taken: versions, hosts, words ending like a key.
        for plain in [
            "chatd 0.4.0 on macos 15.1.2",
            "wss-primary.slack.com closed",
            "algorithm=sha256 design=flat",
            "the file name.tar.gz",
            "Slack: rate limited for 30 s",
        ] {
            assert_eq!(redact(plain), plain);
        }
    }

    #[test]
    fn a_cookie_or_set_cookie_header_loses_its_whole_value() {
        assert_eq!(redact("Cookie: SID=abc; theme=dark\r\nHost: chat.google.com"), "Cookie: [redacted]\r\nHost: chat.google.com");
        assert_eq!(
            redact("set-cookie: __Secure-1PSIDTS=sidts-xyz; Path=/; Secure\nnext line"),
            "set-cookie: [redacted]\nnext line"
        );
        assert_eq!(redact(r#"{"cookie": "SID=abc; HSID=def", "host": "chat.google.com"}"#), r#"{"cookie": "[redacted]", "host": "chat.google.com"}"#);
    }

    #[test]
    fn every_google_session_cookie_loses_its_value_and_keeps_its_name() {
        for name in ["SID", "HSID", "SSID", "OSID", "APISID", "SAPISID", "COMPASS", "NID", "SIDCC", "AEC", "SOCS"] {
            assert_eq!(redact(&format!("sent {name}=g.a0_Xy-z9=; next=1")), format!("sent {name}=[redacted]; next=1"), "{name}");
            assert_eq!(redact(&format!("a=1;{name}=v2 tail")), format!("a=1;{name}=[redacted] tail"), "{name}");
        }
        assert_eq!(redact("COMPASS=dynamite-ui=CgAQ_x; x"), "COMPASS=[redacted]; x");
        // A name that only ends like one is not taken.
        assert_eq!(redact("PSID=1 NIDX=2"), "PSID=1 NIDX=2");
    }

    #[test]
    fn every_secure_or_host_cookie_loses_its_value() {
        for name in ["__Secure-1PSID", "__Secure-3PSIDTS", "__Secure-1PAPISID", "__Secure-ENID", "__Host-GAPS"] {
            assert_eq!(redact(&format!("{name}=abc.def-1; Path=/")), format!("{name}=[redacted]; Path=/"), "{name}");
        }
        assert_eq!(redact("the __Secure- prefix"), "the __Secure- prefix");
    }

    #[test]
    fn the_xsrf_token_header_loses_its_value() {
        assert_eq!(redact("x-framework-xsrf-token: AKwhgQp_1:1700000000000 sent"), "x-framework-xsrf-token: [redacted] sent");
        assert_eq!(redact(r#"{"X-Framework-Xsrf-Token":"AKwhg:17","ok":1}"#), r#"{"X-Framework-Xsrf-Token":"[redacted]","ok":1}"#);
    }

    #[test]
    fn the_page_session_values_lose_their_value() {
        for field in ["SMqcke", "WZsZ1e", "FdrFJe"] {
            assert_eq!(
                redact(&format!(r#"window.WIZ_global_data = {{"{field}":"AKwhg-123_x","qwAQke":"Dynamite"}};"#)),
                format!(r#"window.WIZ_global_data = {{"{field}":"[redacted]","qwAQke":"Dynamite"}};"#),
                "{field}"
            );
        }
    }

    #[test]
    fn the_channel_session_ids_lose_their_value() {
        assert_eq!(
            redact("https://chat.google.com/webchannel/events?VER=8&SID=AbC12-x&RID=rpc&AID=5&TYPE=xmlhttp"),
            "https://chat.google.com/webchannel/events?VER=8&SID=[redacted]&RID=rpc&AID=5&TYPE=xmlhttp"
        );
        assert_eq!(redact("register?csessionid=abc123&t=1"), "register?csessionid=[redacted]&t=1");
        assert_eq!(redact("batchexecute?f.sid=-1234567890&bl=boq"), "batchexecute?f.sid=[redacted]&bl=boq");
    }

    #[test]
    fn a_key_on_a_google_host_loses_its_value_and_one_elsewhere_stays() {
        assert_eq!(
            redact("POST https://chat.google.com/api/list_topics?alt=protojson&key=AIzaSyAbc_123 failed"),
            "POST https://chat.google.com/api/list_topics?alt=protojson&key=[redacted] failed"
        );
        assert_eq!(redact("https://people-pa.googleapis.com/v2?key=AIza1#x"), "https://people-pa.googleapis.com/v2?key=[redacted]#x");
        assert_eq!(redact("https://google.com/?key=k&q=1"), "https://google.com/?key=[redacted]&q=1");
        // Not a Google host, or one only named like it: the key stays.
        assert_eq!(redact("https://example.com/sort?key=name"), "https://example.com/sort?key=name");
        assert_eq!(redact("https://notgoogle.com/?key=name"), "https://notgoogle.com/?key=name");
    }

    #[test]
    fn a_sapisidhash_value_goes_and_its_scheme_stays() {
        assert_eq!(redact("sent SAPISIDHASH 1700000000_0a1b2c3d next"), "sent SAPISIDHASH [redacted] next");
        assert_eq!(
            redact("SAPISIDHASH 17_aa SAPISID1PHASH 17_bb SAPISID3PHASH 17_cc"),
            "SAPISIDHASH [redacted] SAPISID1PHASH [redacted] SAPISID3PHASH [redacted]"
        );
        assert_eq!(redact("authorization: SAPISIDHASH 17_aa sent"), "authorization: [redacted] sent");
    }

    #[test]
    fn cookies_written_as_json_lose_their_values() {
        assert_eq!(
            redact(r#"{"cookies":{"SID":"g.a0_X","__Secure-1PSIDTS":"sidts-Y","__Host-GAPS":"1:Z","theme":"dark"}}"#),
            r#"{"cookies":{"SID":"[redacted]","__Secure-1PSIDTS":"[redacted]","__Host-GAPS":"[redacted]","theme":"dark"}}"#
        );
        assert_eq!(
            redact(r#"[{"name":"SID","value":"g.a0_X","domain":".google.com"},{"name":"theme","value":"dark"}]"#),
            r#"[{"name":"SID","value":"[redacted]","domain":".google.com"},{"name":"theme","value":"dark"}]"#
        );
        // The value first, and with spaces, as a pretty printer writes it.
        assert_eq!(
            redact(r#"{"value": "sidts-Y", "name": "__Secure-3PSIDTS"} {"value": "1", "name": "lang"}"#),
            r#"{"value": "[redacted]", "name": "__Secure-3PSIDTS"} {"value": "1", "name": "lang"}"#
        );
        // A name alone, a cookie's name as an ordinary value, or a prefix with nothing after it.
        for plain in [r#"{"name":"SID"}"#, r#"{"user":"SID","value":"x"}"#, r#"{"__Secure-":"x"}"#, r#"{"sid":"x"}"#] {
            assert_eq!(redact(plain), plain);
        }
    }

    #[test]
    fn a_json_field_escaped_inside_a_string_loses_its_value() {
        assert_eq!(
            redact(r#"data: "{\"SMqcke\":\"AKwhg-1\",\"qwAQke\":\"Dynamite\"}""#),
            r#"data: "{\"SMqcke\":\"[redacted]\",\"qwAQke\":\"Dynamite\"}""#
        );
        assert_eq!(redact(r#"\"token\": \"abc\" \"SID\":\"g.a0\""#), r#"\"token\": \"[redacted]\" \"SID\":\"[redacted]\""#);
        assert_eq!(redact(r#"\"name\":\"SID\",\"value\":\"g.a0\""#), r#"\"name\":\"SID\",\"value\":\"[redacted]\""#);
    }

    #[test]
    fn the_realtime_channel_session_id_loses_its_value() {
        assert_eq!(
            redact("GET https://chat.google.com/punctual/prod-04-us/multi-watch/channel?VER=8&gsessionid=Ab_c-1&SID=Xy9&RID=rpc&AID=3 failed"),
            "GET https://chat.google.com/punctual/prod-04-us/multi-watch/channel?VER=8&gsessionid=[redacted]&SID=[redacted]&RID=rpc&AID=3 failed"
        );
    }

    #[test]
    fn the_crash_log_collects_entries_starts_over_when_large_and_is_for_its_owner() {
        let dir = std::env::temp_dir().join(format!("protocol-crash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(super::CRASH_LOG);
        super::record(&path, "one\n");
        super::record(&path, "two\n");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&path), 0o600);
            // A log an older build made wide is narrowed by the next entry.
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            super::record(&path, "three\n");
            assert_eq!(mode(&path), 0o600);
        }
        std::fs::write(&path, vec![b'x'; super::CRASH_LOG_LIMIT as usize + 1]).unwrap();
        super::record(&path, "fresh\n");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "fresh\n");
        let _ = std::fs::remove_dir_all(dir);
    }
}
