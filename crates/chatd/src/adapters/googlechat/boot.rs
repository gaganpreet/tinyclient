//! The bootstrap page, `GET https://chat.google.com/` (live findings V1). Its `WIZ_global_data`
//! gives the XSRF token (`SMqcke`), the app (`qwAQke`), our numeric account id (`S06Grb`) and the
//! build (`cfb2h`). Its `AF_initDataCallback` block `ds:0` holds the first conversation listing
//! (`dfe.w.pw`) and the realtime registration (`dfe.cr.rr`, V5), so connecting costs no listing
//! call and no register call.
//!
//! The page is JavaScript, not JSON: the parser finds each key and reads the JSON value after it
//! with `arrays::parse`. Only the text of the listing is kept, and only until the first listing
//! is written.
//!
//! Where in `ds:0` each record sits was not pinned down beyond "holds the tagged results" (V1), so
//! the records are found by their tags, at any depth up to a small bound, not by position.

use super::arrays;
use serde_json::Value;

/// What a Chat page gives.
#[derive(Debug, Clone, Default)]
pub struct Boot {
    /// `SMqcke`, sent as `X-Framework-Xsrf-Token` on every `/api` call.
    pub xsrf: String,
    /// `S06Grb`, the numeric account id. Empty when the page did not have it (then the glue asks
    /// `get_self_user_status`, per V1).
    pub account_id: String,
    /// `cfb2h`, kept only for logs.
    pub build: String,
    /// The text of the `dfe.w.pw` array in `ds:0`, if the page had it: the reply message itself,
    /// `["dfe.w.pw", f1, f2, …]`, with no `)]}'` and no outer array, so `arrays::field(&v, 4)` of
    /// what `arrays::parse` makes of it is the item list.
    pub world: Option<String>,
    /// The `dfe.cr.rr` record in `ds:0`, if the page had it.
    pub registration: Option<Registration>,
}

/// The realtime registration, its fields in the order `dfe.cr.rr` holds them (V5).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Registration {
    /// A UUID.
    pub id: String,
    /// `/punctual/prod-dynamite-<region>/user-targeted-changes`.
    pub path: String,
    pub topics: Vec<String>,
    /// When it was made: seconds and nanoseconds.
    pub created: (i64, i32),
    /// How long it lives, in seconds (3600 in the capture).
    pub ttl_s: i64,
    /// 32 hex characters, named in chooseServer and in the events watch.
    pub handle: String,
    /// Assumed to be the punctual `key=` (design §8 L1).
    pub key: String,
}

/// What the page turned out to be.
#[derive(Debug, Clone)]
pub enum Page {
    /// Google Chat, signed in.
    Chat(Boot),
    /// Google's sign-in page (`qwAQke == AccountsSignInUi`): the cookies no longer sign in.
    SignIn,
    /// Anything else, such as a verify-it's-you page: the user must act in a browser.
    Challenge,
}

/// The app name of the Chat web client (`qwAQke`, V1).
const CHAT_APP: &str = "DynamiteWebUi";
/// The app name of Google's sign-in pages (spec §2.3).
const SIGN_IN_APP: &str = "AccountsSignInUi";
/// The whole page is read only up to this size. capture1's was about 340 KB.
pub const MOST_PAGE: usize = 4 << 20;
/// How deep the search for a tagged record goes inside `ds:0`.
const DEEPEST: usize = 6;
/// The XSRF token and ids are short; anything longer is not what we look for.
const LONGEST_TOKEN: usize = 512;

/// Reads the page. An error is a Chat page missing what it must have, such as the XSRF token.
pub fn parse(html: &str) -> Result<Page, String> {
    let Some(wiz) = wiz_global_data(html) else {
        return Ok(Page::Challenge);
    };
    let text = |key: &str| wiz.get(key).and_then(Value::as_str).unwrap_or("");
    match text("qwAQke") {
        CHAT_APP => {}
        SIGN_IN_APP => return Ok(Page::SignIn),
        _ => return Ok(Page::Challenge),
    }
    let xsrf = text("SMqcke");
    if xsrf.is_empty() || xsrf.len() > LONGEST_TOKEN || !xsrf.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("the Google Chat page had no XSRF token".to_owned());
    }
    let account_id = Some(text("S06Grb")).filter(|id| super::session::is_account_id(id)).unwrap_or("");
    let build: String = text("cfb2h").chars().filter(|c| !c.is_control()).take(120).collect();
    let mut boot = Boot {
        xsrf: xsrf.to_owned(),
        account_id: account_id.to_owned(),
        build,
        world: None,
        registration: None,
    };
    if let Some(data) = init_data(html, "ds:0") {
        boot.world = tagged(&data, "dfe.w.pw", 0).map(Value::to_string);
        boot.registration = tagged(&data, "dfe.cr.rr", 0).and_then(registration);
    }
    Ok(Page::Chat(boot))
}

/// The object assigned to `WIZ_global_data`, if the page has one.
fn wiz_global_data(html: &str) -> Option<serde_json::Map<String, Value>> {
    let html = &html[..floor(html, MOST_PAGE)];
    let mut rest = html;
    while let Some(at) = rest.find("WIZ_global_data") {
        rest = &rest[at + "WIZ_global_data".len()..];
        let after = rest.trim_start();
        let Some(after) = after.strip_prefix('=') else { continue };
        let after = after.trim_start();
        if !after.starts_with('{') {
            continue;
        }
        let mut values = serde_json::Deserializer::from_str(after).into_iter::<Value>();
        if let Some(Ok(Value::Object(map))) = values.next() {
            return Some(map);
        }
    }
    None
}

/// The largest index no greater than `at` that is a character boundary.
fn floor(text: &str, at: usize) -> usize {
    let mut at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// The `data:` array of the `AF_initDataCallback({key: '<key>', …, data: [...]})` call for `key`.
fn init_data(html: &str, key: &str) -> Option<Value> {
    let html = &html[..floor(html, MOST_PAGE)];
    const CALL: &str = "AF_initDataCallback(";
    let mut rest = html;
    while let Some(at) = rest.find(CALL) {
        rest = &rest[at + CALL.len()..];
        // The call's own text runs to the next call (or the end); the key is near its start.
        let end = rest.find(CALL).unwrap_or(rest.len());
        let call = &rest[..end];
        let head = &call[..floor(call, 200)];
        let Some(key_at) = head.find("key") else { continue };
        let named = head[key_at + 3..].trim_start().strip_prefix(':').map(str::trim_start);
        let Some(named) = named else { continue };
        let quoted = [b'\'', b'"'].iter().any(|&q| {
            let q = q as char;
            named.strip_prefix(q).and_then(|s| s.strip_prefix(key)).is_some_and(|s| s.starts_with(q))
        });
        if !quoted {
            continue;
        }
        let data_at = call.find("data:")?;
        let data = &call[data_at + "data:".len()..];
        let open = data.find('[')?;
        return arrays::parse(&data[open..], arrays::REPLY);
    }
    None
}

/// The registration record anywhere in a reply: `paginated_world` with field 9 = 1 carries a
/// fresh `dfe.cr.rr` at its field 10 (live findings 2, V11), as the page's own copy does.
pub fn registration_in(reply: &Value) -> Option<Registration> {
    tagged(reply, "dfe.cr.rr", 0).and_then(registration)
}

/// The first array at or under `v` whose element 0 is the tag, searched depth first.
fn tagged<'a>(v: &'a Value, tag: &str, depth: usize) -> Option<&'a Value> {
    let items = v.as_array()?;
    if items.first().and_then(Value::as_str) == Some(tag) {
        return Some(v);
    }
    if depth >= DEEPEST {
        return None;
    }
    items.iter().find_map(|item| tagged(item, tag, depth + 1))
}

/// The registration record, read field by field (live findings 3, E1):
/// `["dfe.cr.rr", [uuid], [null, [null, path, [topics]], [s, ns], [ttl], handle, key], 1]`.
/// Field 1 is the id; field 2 is the registration itself: 2.2 its config (path at 2.2.2, topics
/// at 2.2.3), 2.3 created, 2.4 TTL, 2.5 the handle and 2.6 the key. `None` when any part the
/// channel needs is missing or of the wrong shape.
fn registration(record: &Value) -> Option<Registration> {
    let id = first_string(arrays::field(record, 1)?, 0)?;
    let body = arrays::field(record, 2)?;
    let config = arrays::field(body, 2)?;
    let path = first_string(arrays::field(config, 2)?, 0)?;
    if !path.starts_with("/punctual/") {
        return None;
    }
    let mut topics = Vec::new();
    if let Some(listed) = arrays::field(config, 3) {
        all_strings(listed, 0, &mut topics);
    }
    let created = arrays::field(body, 3)?;
    let seconds = number(arrays::field(created, 1)?)?;
    let nanos = arrays::field(created, 2).and_then(number).unwrap_or(0);
    let ttl = arrays::field(body, 4)?;
    let ttl_s = number(ttl).or_else(|| number(arrays::field(ttl, 1)?))?;
    let handle = first_string(arrays::field(body, 5)?, 0)?;
    let key = first_string(arrays::field(body, 6)?, 0)?;
    let tidy = |s: &str| !s.is_empty() && s.len() <= LONGEST_TOKEN && s.bytes().all(|b| b.is_ascii_graphic());
    let hex = handle.len() == 32 && handle.bytes().all(|b| b.is_ascii_hexdigit());
    if !tidy(&id) || !tidy(&path) || !tidy(&key) || !hex || ttl_s <= 0 {
        return None;
    }
    Some(Registration {
        id,
        path,
        topics: topics.into_iter().filter(|s| s.len() <= LONGEST_TOKEN).take(16).collect(),
        created: (seconds, i32::try_from(nanos).ok()?),
        ttl_s,
        handle,
        key,
    })
}

/// A JSON number, or a decimal string (64-bit values arrive as strings, V4).
fn number(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

/// The value itself if it is a string, else the first string inside it.
fn first_string(v: &Value, depth: usize) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Array(items) if depth < DEEPEST => items.iter().find_map(|item| first_string(item, depth + 1)),
        _ => None,
    }
}

/// Every string at or under `v`, in order, at most 32.
fn all_strings(v: &Value, depth: usize, out: &mut Vec<String>) {
    match v {
        Value::String(s) if out.len() < 32 => out.push(s.clone()),
        Value::Array(items) if depth < DEEPEST => items.iter().for_each(|item| all_strings(item, depth + 1, out)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // An invented page in the shape of live findings V1 and V5: one `WIZ_global_data` script and
    // the `ds:0` call, trimmed. Every id, token and name here is made up.
    const HANDLE: &str = "0123456789abcdef0123456789abcdef";

    fn page(app: &str, xsrf: &str, ds0: &str) -> String {
        format!(
            "<!doctype html><html><head><script nonce=\"n\">window.WIZ_global_data = {{\"cfb2h\":\"boq_example_20260101.00_p0\",\
             \"qwAQke\":\"{app}\",\"S06Grb\":\"100000000000000000001\",\"SMqcke\":\"{xsrf}\",\"WZsZ1e\":\"x\"}};</script>\
             <script>AF_initDataCallback({{key: 'ds:3', hash: '2', data:[\"ignored\"], sideChannel: {{}}}});</script>\
             <script>AF_initDataCallback({{key: 'ds:0', hash: '1', data:{ds0}, sideChannel: {{}}}});</script></head></html>"
        )
    }

    /// `ds:0` as live findings 3 (E2) found it: element 3 holds the page's own listing request
    /// and its `dfe.w.pw` reply, whose field 10 is the registration; the settings are at element 7.
    fn ds0() -> String {
        format!(
            "[null,null,[[[0,3,1,\"en\"]],[\"dfe.w.pw\",[[\"dfe.w.ws\",30]],\"AAAAfake012\",[\"1762800000000000\"],[[[[\"AAAAfake01\"]],\"Fernhill Collective\"]],\
             null,null,null,null,null,\
             [\"dfe.cr.rr\",[\"00000000-0000-4000-8000-000000000001\"],\
             [null,[null,\"/punctual/prod-dynamite-prod-04-us/user-targeted-changes\",[\"\",\"user-state-changes\",\"group-state-changes\"]],\
             [1762800000,123456789],[3600],\"{HANDLE}\",\"fakekey01\"],1]]],null,null,null,[null,[\"dfe.uset.gus\",,1]]]"
        )
    }

    fn chat(html: &str) -> Boot {
        match parse(html) {
            Ok(Page::Chat(boot)) => boot,
            other => panic!("not a Chat page: {other:?}"),
        }
    }

    #[test]
    fn a_chat_page_gives_the_token_the_account_the_listing_and_the_registration() {
        let boot = chat(&page("DynamiteWebUi", "fakexsrf01", &ds0()));
        assert_eq!(boot.xsrf, "fakexsrf01");
        assert_eq!(boot.account_id, "100000000000000000001");
        assert_eq!(boot.build, "boq_example_20260101.00_p0");
        let world = arrays::parse(boot.world.as_deref().unwrap(), arrays::REPLY).unwrap();
        assert_eq!(world.get(0).and_then(Value::as_str), Some("dfe.w.pw"));
        assert_eq!(arrays::field(&world, 2), Some(&Value::from("AAAAfake012")));
        assert!(arrays::field(&world, 4).is_some());
        let registration = boot.registration.unwrap();
        assert_eq!(
            registration,
            Registration {
                id: "00000000-0000-4000-8000-000000000001".into(),
                path: "/punctual/prod-dynamite-prod-04-us/user-targeted-changes".into(),
                topics: vec!["".into(), "user-state-changes".into(), "group-state-changes".into()],
                created: (1_762_800_000, 123_456_789),
                ttl_s: 3600,
                handle: HANDLE.into(),
                key: "fakekey01".into(),
            }
        );
    }

    #[test]
    fn the_inline_data_may_be_quoted_either_way_and_elided() {
        let html = page("DynamiteWebUi", "fakexsrf02", &ds0()).replace("key: 'ds:0'", "key:\"ds:0\"");
        let boot = chat(&html);
        assert!(boot.world.is_some());
        assert!(boot.registration.is_some());
    }

    #[test]
    fn a_chat_page_without_inline_data_still_connects() {
        let html = page("DynamiteWebUi", "fakexsrf03", "[]").replace("'ds:0'", "'ds:9'");
        let boot = chat(&html);
        assert_eq!(boot.xsrf, "fakexsrf03");
        assert_eq!(boot.world, None);
        assert_eq!(boot.registration, None);
    }

    #[test]
    fn a_registration_of_the_wrong_shape_is_not_used() {
        // The handle is not 32 hex characters.
        let html = page("DynamiteWebUi", "fakexsrf04", &ds0().replace(HANDLE, "not-hex"));
        let boot = chat(&html);
        assert_eq!(boot.registration, None);
        assert!(boot.world.is_some());
        // No path.
        let html = page("DynamiteWebUi", "fakexsrf04", &ds0().replace("/punctual/", "/elsewhere/"));
        assert_eq!(chat(&html).registration, None);
    }

    #[test]
    fn a_strange_account_id_is_left_empty() {
        let html = page("DynamiteWebUi", "fakexsrf05", "[]").replace("100000000000000000001", "../x");
        assert_eq!(chat(&html).account_id, "");
    }

    #[test]
    fn a_chat_page_without_a_token_is_an_error() {
        assert!(parse(&page("DynamiteWebUi", "", &ds0())).is_err());
        assert!(parse(&page("DynamiteWebUi", "bad token", &ds0())).is_err());
    }

    #[test]
    fn the_sign_in_page_says_sign_in_again() {
        assert!(matches!(parse(&page("AccountsSignInUi", "", "[]")), Ok(Page::SignIn)));
    }

    #[test]
    fn any_other_page_needs_the_user() {
        assert!(matches!(parse(&page("IdentityVerifyUi", "x", "[]")), Ok(Page::Challenge)));
        assert!(matches!(parse("<html><body>Verify it's you</body></html>"), Ok(Page::Challenge)));
        assert!(matches!(parse("WIZ_global_data = not json"), Ok(Page::Challenge)));
        assert!(matches!(parse(""), Ok(Page::Challenge)));
    }
}
