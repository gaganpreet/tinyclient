//! Positional JSON arrays: every `/api` request and reply, and the live channel's chunks, are a
//! message written as a JSON array in which a field's place is its number. Entries may be
//! elided, a type tag may come first, and a final JSON object keyed by field number may carry
//! fields with large numbers. The parsed value is transient; nothing keeps it, and both the text
//! and the tree it becomes are bounded.
//!
//! The rules are in spec §4 and were checked against the web client's traffic (live findings V4):
//! a reply starts with `)]}'` and a newline, a message's element 0 may be a type tag such as
//! `dfe.w.pw` (or `er` for an error), and the element at position i after the tag is field i.
//! Google may write an absent field as nothing at all (`[1,,3]`), which is not JSON, so the text
//! is repaired before it is parsed. 64-bit ints come as strings and bools sometimes as 1 or 0;
//! the readers in `schema.rs` deal with that, since only they know a field's type.

use serde_json::Value;

/// How much one parse may take: the text, and the values the parsed tree may hold. Text alone
/// does not bound the tree: `[0,0,0,…]` is two bytes a value in text and far more as a `Value`,
/// so the values are counted before anything is built.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    text: usize,
    values: usize,
}

/// One chunk of the live channel. A larger chunk is a protocol error and the channel reconnects
/// (design: bounded memory).
pub const CHUNK: Limits = Limits { text: 1 << 20, values: 64 << 10 };

/// One `/api` reply. The largest we expect, a page of the conversation listing, is a few MB.
pub const REPLY: Limits = Limits { text: 4 << 20, values: 256 << 10 };

/// Parses the text, repairing elisions and leading junk. `None` when it cannot be read or is
/// over the limits.
pub fn parse(text: &str, limits: Limits) -> Option<Value> {
    if text.len() > limits.text {
        return None;
    }
    // A message is always an array, so whatever comes before the first `[` is the anti-JSON
    // prefix `)]}'` or framing, not data.
    let text = &text[text.find('[')?..];
    let scan = walk(text, None);
    if scan.values > limits.values {
        return None;
    }
    if !scan.elided {
        return first_value(text);
    }
    let mut out = String::with_capacity(text.len() + text.len() / 8);
    walk(text, Some(&mut out));
    first_value(&out)
}

/// The first JSON value in the text. Anything after it, such as the next chunk's length, is
/// left alone.
fn first_value(text: &str) -> Option<Value> {
    serde_json::Deserializer::from_str(text).into_iter::<Value>().next()?.ok()
}

/// What one walk over the first value found.
struct Scan {
    /// An upper bound on the values the parsed tree holds, elided entries included.
    values: usize,
    /// Whether any entry was elided, so the text needs repair before it parses.
    elided: bool,
}

/// Walks the first value of the text, outside strings, counting values and finding elided
/// entries. With `out`, it also writes the repaired text there: `null` in each elided entry, so
/// `[1,,3]` becomes `[1,null,3]`, `[,2]` becomes `[null,2]` and `[1,]` becomes `[1,null]`.
/// Strings are copied as they are.
fn walk(text: &str, mut out: Option<&mut String>) -> Scan {
    let mut scan = Scan { values: 1, elided: false };
    let mut in_string = false;
    let mut escaped = false;
    let mut depth = 0usize;
    // The last character outside a string that was not white space.
    let mut previous = ' ';
    for c in text.chars() {
        if in_string {
            if let Some(out) = out.as_deref_mut() {
                out.push(c);
            }
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        if c.is_whitespace() {
            if let Some(out) = out.as_deref_mut() {
                out.push(c);
            }
            continue;
        }
        let elided = match c {
            ',' => previous == '[' || previous == ',',
            ']' => previous == ',',
            _ => false,
        };
        scan.elided |= elided;
        // Every value after a container's first is after a comma, and an opening counts for
        // the container and its first value. An object's key is a string, counted with its
        // value; that is close enough for a bound.
        match c {
            '[' | '{' => {
                scan.values += 2;
                depth += 1;
            }
            ']' | '}' => depth = depth.saturating_sub(1),
            ',' => scan.values += 1,
            '"' => in_string = true,
            _ => {}
        }
        if let Some(out) = out.as_deref_mut() {
            if elided {
                out.push_str("null");
            }
            out.push(c);
        }
        previous = c;
        if depth == 0 && matches!(c, ']' | '}') {
            break;
        }
    }
    scan
}

/// A type tag names the message and is not a field. Only the forms seen on the wire count, so a
/// message whose field 1 is a string, such as an id or a session name, is not misread.
fn is_tag(s: &str) -> bool {
    s == "er" || s.starts_with("dfe.")
}

/// Field `f`, counted from 1, looking in the final object keyed by field number when the array
/// has no entry for it.
///
/// An elided or null entry is `None`, as an absent field is.
pub fn field(v: &Value, f: u32) -> Option<&Value> {
    let items = v.as_array()?;
    let index = usize::try_from(f).ok()?.checked_sub(1)?;
    let skip = usize::from(items.first().and_then(Value::as_str).is_some_and(is_tag));
    let items = &items[skip..];
    // A final JSON object keyed by field number, used for large field numbers, is not a field.
    let (positional, extension) = match items.split_last() {
        Some((Value::Object(map), rest)) => (rest, Some(map)),
        _ => (items, None),
    };
    let found = positional.get(index).filter(|x| !x.is_null());
    found.or_else(|| extension?.get(&f.to_string()).filter(|x| !x.is_null()))
}

/// An `/api` reply whose top-level tag was `er` (live findings V4: status 403 at field 5 and a
/// code, 7, at field 9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fault {
    pub status: Option<i64>,
    pub code: Option<i64>,
}

/// Reads an `/api` reply: the `)]}'` prefix is required, the text is parsed within `REPLY`, and a
/// top-level `er` message becomes a `Fault`. A reply that cannot be read is a `Fault` with
/// neither field.
///
/// The answer is the reply's message, its type tag still in place: the text is
/// `[[ "<tag>", f1, … ]]` (V4), so the message is the outer array's one element. A body that is
/// the message itself, with no outer array, is taken as it is.
pub fn reply(text: &str) -> Result<Value, Fault> {
    let message = message(text).ok_or(Fault { status: None, code: None })?;
    match as_fault(&message) {
        Some(fault) => Err(fault),
        None => Ok(message),
    }
}

/// The `Fault` when the reply is an `er` reply as [`reply`] reads one, wrapped or not; `None`
/// for an answer and for a reply that cannot be read. It is the one test for an `er` reply, so
/// the HTTP layer and the readers never disagree. Only a reply that names `"er"` is parsed.
pub fn fault(text: &str) -> Option<Fault> {
    if !text.contains("\"er\"") {
        return None;
    }
    as_fault(&message(text)?)
}

/// The reply's message, out of its outer array. `None` when the text is not a reply.
fn message(text: &str) -> Option<Value> {
    // The prefix is what makes the body unusable as a script; a body without it is not a reply
    // from the `/api` endpoints (V4), whatever it parses as.
    if !text.trim_start().starts_with(")]}'") {
        return None;
    }
    let outer = parse(text, REPLY)?;
    let wrapped = outer.as_array().is_some_and(|items| items.len() == 1 && items[0].is_array());
    match outer {
        Value::Array(mut items) if wrapped => Some(items.swap_remove(0)),
        Value::Array(items) if !items.is_empty() => Some(Value::Array(items)),
        _ => None,
    }
}

fn as_fault(message: &Value) -> Option<Fault> {
    (tag(message) == Some("er")).then(|| Fault {
        status: field(message, 5).and_then(int),
        code: field(message, 9).and_then(int),
    })
}

/// The message's type tag (`dfe.*` or `er`), if it has one.
pub fn tag(v: &Value) -> Option<&str> {
    v.as_array()?.first()?.as_str().filter(|s| is_tag(s))
}

/// An int written as a JSON number or as a decimal string (64-bit values come as strings, V4).
pub fn int(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

/// A bool written as `true`/`false` or as `1`/`0` (V4).
pub fn flag(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => match n.as_i64()? {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        },
        _ => None,
    }
}

/// How the common header at field 100 is written: at its place in the array, after 99
/// entries of `null`, or in a final object `{"100": …}`. A reader takes both (spec §4), so the
/// choice only decides whether we look like the browser.
///
/// Not yet checked against capture1 (design §8, "checks on our own files"): the unit that wrote
/// this could not open the captures. Padded is the form a Closure protobuf array takes when its
/// message declares no extensions, which these do not seem to. Flip this one constant if the
/// redacted `list_topics` request shows the object.
const HIGH_FIELDS_IN_OBJECT: bool = false;

/// The first field written in the final object when `HIGH_FIELDS_IN_OBJECT` is set.
const OBJECT_FROM: u32 = 100;

/// No request has a field above 100, so a larger number is a bug, not data. It is ignored
/// rather than padding a body with millions of `null`s.
const MAX_FIELD: u32 = 1000;

/// Builds one request body, field by field: element n-1 is field n, and fields not set are
/// `null`. Requests carry no type tag (V4).
#[derive(Debug, Default)]
pub struct Body(Vec<Value>);

impl Body {
    pub fn new() -> Body {
        Body(Vec::new())
    }

    fn set(&mut self, field: u32, value: Value) {
        debug_assert!((1..=MAX_FIELD).contains(&field), "field {field}");
        if !(1..=MAX_FIELD).contains(&field) {
            return;
        }
        let index = field as usize - 1;
        if self.0.len() <= index {
            self.0.resize(index + 1, Value::Null);
        }
        self.0[index] = value;
    }

    /// A small int, written as a JSON number.
    pub fn int(&mut self, field: u32, value: i64) {
        self.set(field, Value::from(value));
    }

    /// A 64-bit time in µs, written as a JSON number: every time in a captured request is a
    /// number (live findings 3, A2), though replies write them as strings. Ids are strings and go
    /// through `str`.
    pub fn long(&mut self, field: u32, value: i64) {
        self.set(field, Value::from(value));
    }

    /// Written as `1` or `0`: the web client's `create_topic` carries field 8 as `1` (V16), so
    /// that is how it writes a bool.
    pub fn bool(&mut self, field: u32, value: bool) {
        self.set(field, Value::from(u8::from(value)));
    }

    pub fn str(&mut self, field: u32, value: &str) {
        self.set(field, Value::String(value.to_owned()));
    }

    /// A nested message, built by `build`.
    pub fn msg(&mut self, field: u32, build: impl FnOnce(&mut Body)) {
        let mut inner = Body::new();
        build(&mut inner);
        self.set(field, inner.into_value());
    }

    /// A repeated field.
    pub fn list(&mut self, field: u32, values: impl IntoIterator<Item = Value>) {
        self.set(field, Value::Array(values.into_iter().collect()));
    }

    /// A value written as it is, such as the capability array copied from the capture.
    pub fn raw(&mut self, field: u32, value: Value) {
        self.set(field, value);
    }

    /// The message as a JSON value, its high fields placed as `HIGH_FIELDS_IN_OBJECT` says.
    pub fn into_value(self) -> Value {
        let mut items = self.0;
        // A field set to null, last, would be an entry the browser does not write.
        while items.last().is_some_and(Value::is_null) {
            items.pop();
        }
        let from = OBJECT_FROM as usize - 1;
        if HIGH_FIELDS_IN_OBJECT && items.len() > from {
            let high: serde_json::Map<String, Value> = items
                .drain(from..)
                .enumerate()
                .filter(|(_, v)| !v.is_null())
                .map(|(i, v)| ((OBJECT_FROM as usize + i).to_string(), v))
                .collect();
            while items.last().is_some_and(Value::is_null) {
                items.pop();
            }
            items.push(Value::Object(high));
        }
        Value::Array(items)
    }

    /// The JSON text. Field 100 (the common header) is written the way the web client writes it.
    pub fn finish(self) -> String {
        self.into_value().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::super::wire;
    use super::*;
    use base64::Engine;
    use serde_json::json;

    fn read(text: &str) -> Option<Value> {
        parse(text, REPLY)
    }

    #[test]
    fn plain_json_reads_as_it_is() {
        let v = read("[1,\"two\",[3]]").unwrap();
        assert_eq!(field(&v, 1), Some(&json!(1)));
        assert_eq!(field(&v, 2), Some(&json!("two")));
        assert_eq!(field(&v, 3), Some(&json!([3])));
        assert_eq!(field(&v, 4), None);
        assert_eq!(field(&v, 0), None);
    }

    #[test]
    fn elided_entries_become_absent_fields() {
        let v = read("[1,,3]").unwrap();
        assert_eq!(v, json!([1, null, 3]));
        assert_eq!(field(&v, 1), Some(&json!(1)));
        assert_eq!(field(&v, 2), None);
        assert_eq!(field(&v, 3), Some(&json!(3)));

        assert_eq!(read("[,,2]").unwrap(), json!([null, null, 2]));
        assert_eq!(read("[1,]").unwrap(), json!([1, null]));
        assert_eq!(read("[ 1 , , [ , 4 ] ]").unwrap(), json!([1, null, [null, 4]]));
        assert_eq!(read("[[],[,]]").unwrap(), json!([[], [null, null]]));
    }

    #[test]
    fn commas_inside_strings_are_not_repaired() {
        let v = read(r#"["a,,b",,"c\",,d",]"#).unwrap();
        assert_eq!(v, json!(["a,,b", null, "c\",,d", null]));
    }

    #[test]
    fn the_anti_json_prefix_and_trailing_text_are_skipped() {
        let v = read(")]}'\n[[\"dfe.hb.hbr\"]]").unwrap();
        assert_eq!(v, json!([["dfe.hb.hbr"]]));
        // The channel's init reply carrying the session id, then a forward POST's reply, in the
        // framing and shapes of live findings V6 and V8 (the session id is invented).
        let v = read("51\n[[0,[\"c\",\"abcdefgh\",\"\",8,15,30000]]]\n8\n[1,52,7]").unwrap();
        assert_eq!(v, json!([[0, ["c", "abcdefgh", "", 8, 15, 30000]]]));
    }

    #[test]
    fn a_leading_type_tag_is_not_a_field() {
        let reply = read(")]}'\n[[\"dfe.w.pw\",[\"dfe.w.ws\",7],,\"1700000000000000\"]]").unwrap();
        let world = field(&reply, 1).unwrap();
        assert_eq!(field(world, 1), Some(&json!(["dfe.w.ws", 7])));
        assert_eq!(field(field(world, 1).unwrap(), 1), Some(&json!(7)));
        assert_eq!(field(world, 2), None);
        assert_eq!(field(world, 3), Some(&json!("1700000000000000")));
    }

    #[test]
    fn an_error_reply_is_read_after_its_tag() {
        // Live findings V4: status 403 at field 5 and code 7 at field 9, counted after the tag.
        let reply = read(")]}'\n[[\"er\",null,null,null,null,403,null,null,null,7]]").unwrap();
        let error = field(&reply, 1).unwrap();
        assert_eq!(error.get(0).and_then(Value::as_str), Some("er"));
        assert_eq!(field(error, 5), Some(&json!(403)));
        assert_eq!(field(error, 9), Some(&json!(7)));
    }

    #[test]
    fn a_string_that_is_not_a_tag_is_field_one() {
        // The channel's session reply and chooseServer's reply both start with real data. Shapes
        // from live findings V5, V6 and V8; every value is invented.
        let v = read("[\"c\",\"abcdefgh\",\"\",8,15,30000]").unwrap();
        assert_eq!(field(&v, 1), Some(&json!("c")));
        assert_eq!(field(&v, 6), Some(&json!(30000)));
        let v = read("[\"gsession\",1,null,\"1762800000000000\",\"1762800000000001\"]").unwrap();
        assert_eq!(field(&v, 1), Some(&json!("gsession")));
        assert_eq!(field(&v, 3), None);
        // A space id, nested as its own message.
        let v = read("[[\"AAAAbcdEfgh\"]]").unwrap();
        assert_eq!(field(field(&v, 1).unwrap(), 1), Some(&json!("AAAAbcdEfgh")));
    }

    #[test]
    fn a_final_object_keyed_by_number_holds_fields_too() {
        let v = read(r#"["dfe.x",1,,{"3":"three","100":[5]}]"#).unwrap();
        assert_eq!(field(&v, 1), Some(&json!(1)));
        assert_eq!(field(&v, 2), None);
        assert_eq!(field(&v, 3), Some(&json!("three")));
        assert_eq!(field(&v, 100), Some(&json!([5])));
        assert_eq!(field(&v, 4), None);
        // An object alone holds every field.
        let v = read(r#"[{"1":true}]"#).unwrap();
        assert_eq!(field(&v, 1), Some(&json!(true)));
    }

    #[test]
    fn what_is_not_an_array_has_no_fields() {
        assert_eq!(field(&json!("text"), 1), None);
        assert_eq!(field(&json!({"1": 2}), 1), None);
        assert_eq!(field(&json!([]), 1), None);
        assert_eq!(field(&json!(["dfe.only"]), 1), None);
    }

    #[test]
    fn unreadable_text_gives_none() {
        for text in ["", ")]}'", "{\"a\":1}", "[1,2", "[\"open", "[1,,{]", "[1 2]", "]["] {
            assert_eq!(read(text), None, "{text:?}");
        }
    }

    #[test]
    fn text_over_the_limit_is_refused() {
        let pad = |n| format!("[\"{}\"]", "x".repeat(n));
        assert!(parse(&pad(CHUNK.text - 4), CHUNK).is_some());
        assert_eq!(parse(&pad(CHUNK.text - 3), CHUNK), None);
        assert!(parse(&pad(CHUNK.text), REPLY).is_some());
        assert_eq!(parse(&pad(REPLY.text - 3), REPLY), None);
    }

    #[test]
    fn a_tree_of_too_many_values_is_refused_before_it_is_built() {
        // Small in text, large as a tree: two bytes a value.
        let many = |n: usize| format!("[{}0]", "0,".repeat(n - 1));
        assert!(parse(&many(CHUNK.values - 2), CHUNK).is_some());
        assert_eq!(parse(&many(CHUNK.values), CHUNK), None);
        assert!(parse(&many(CHUNK.values), REPLY).is_some());
        assert_eq!(parse(&many(REPLY.values), REPLY), None);
        // Elided entries become values too, so they are counted.
        let elided = format!("[{}]", ",".repeat(REPLY.values));
        assert!(elided.len() < REPLY.text);
        assert_eq!(parse(&elided, REPLY), None);
        // Nested arrays count each level.
        let nested = format!("[{}]", "[],".repeat(REPLY.values / 2));
        assert_eq!(parse(&nested, REPLY), None);
        // What follows the first value, such as the next chunk, is not counted.
        let followed = format!("[1]\n{}", many(CHUNK.values));
        assert_eq!(parse(&followed, CHUNK), Some(json!([1])));
    }

    #[test]
    fn deep_nesting_is_refused_not_a_stack_overflow() {
        let text = "[".repeat(100_000);
        assert_eq!(read(&text), None);
        let text = format!("{}{}", "[".repeat(10_000), "]".repeat(10_000));
        assert_eq!(read(&text), None);
    }

    #[test]
    fn a_channel_event_carries_base64_protobuf() {
        // The shape the web client receives on the user-targeted watch (live findings V8):
        // an event envelope in binary protobuf, base64 inside the array.
        let mut writer = wire::Writer::new();
        writer.int64(1, 1_762_800_000_000_000);
        writer.message(2, |inner| inner.string(1, "AAAAbcdEfgh"));
        let envelope = writer.finish();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&envelope);
        let chunk = format!(
            "[[3,[[[[\"7\",[null,[[[null,\"{b64}\",null,\"1762800000000000\"],[[[\"group\"],[\"x\"],[null,\"1\"]]],0,1]]]]]]]]]"
        );
        let v = parse(&chunk, CHUNK).unwrap();
        let data = &v[0][1][0][0][0][1];
        let event = &data[1][0][0];
        let text = field(event, 2).and_then(Value::as_str).unwrap();
        let bytes = base64::engine::general_purpose::STANDARD.decode(text).unwrap();
        assert_eq!(bytes, envelope);
        assert_eq!(wire::get(&bytes, 1), Some(wire::Value::Varint(1_762_800_000_000_000)));
        let Some(wire::Value::Bytes(group)) = wire::get(&bytes, 2) else { panic!("no field 2") };
        assert_eq!(wire::get(group, 1), Some(wire::Value::Bytes(&b"AAAAbcdEfgh"[..])));
    }

    #[test]
    fn a_reply_needs_its_prefix_and_answers_with_its_message() {
        let message = reply(")]}'\n[[\"dfe.rs.mgrs\",[null,\"1762800000000000\"],[\"1762800000000001\"]]]").unwrap();
        assert_eq!(tag(&message), Some("dfe.rs.mgrs"));
        assert_eq!(field(&message, 2), Some(&json!(["1762800000000001"])));
        // Leading white space before the prefix is allowed; no prefix is not a reply.
        assert!(reply("\n)]}'\n[[\"dfe.hb.hbr\"]]").is_ok());
        let none = Fault { status: None, code: None };
        assert_eq!(reply("[[\"dfe.hb.hbr\"]]"), Err(none.clone()));
        assert_eq!(reply(""), Err(none.clone()));
        assert_eq!(reply(")]}'\n"), Err(none.clone()));
        assert_eq!(reply(")]}'\n[]"), Err(none.clone()));
        assert_eq!(reply(")]}'\n[[1,"), Err(none));
        // A message given bare, not inside an outer array, is taken as it is.
        let bare = reply(")]}'\n[\"dfe.hb.hbr\",1]").unwrap();
        assert_eq!(field(&bare, 1), Some(&json!(1)));
    }

    #[test]
    fn an_er_reply_is_a_fault_with_its_status_and_code() {
        // Live findings V4: 403 at field 5 and 7 at field 9, here once as numbers, once as text.
        let fault = reply(")]}'\n[[\"er\",null,null,null,null,403,null,null,null,7]]").unwrap_err();
        assert_eq!(fault, Fault { status: Some(403), code: Some(7) });
        let fault = reply(")]}'\n[[\"er\",,,,,\"429\"]]").unwrap_err();
        assert_eq!(fault, Fault { status: Some(429), code: None });
        // A tag that only starts like `er` is not an error.
        assert!(reply(")]}'\n[[\"error\",1]]").is_ok());
    }

    #[test]
    fn fault_finds_every_er_reply_that_reply_finds_and_no_other() {
        let limited = Some(Fault { status: Some(429), code: None });
        let bare = Some(Fault { status: None, code: None });
        for (text, found) in [
            // Wrapped, as V4, and the message on its own, which `reply` reads too.
            (")]}'\n[[\"er\",null,null,null,null,429]]", limited.clone()),
            (")]}'\n[\"er\",null,null,null,null,429]", limited.clone()),
            (")]}'\n[[\"er\",,,,,\"429\"]]", limited.clone()),
            (")]}'\n[[\"er\"]]", bare),
            (")]}'\n[[\"dfe.hb.hbr\"]]", None),
            (")]}'\n[[\"error\",1]]", None),
            (")]}'\n[[\"dfe.t.lt\",[\"er\",1,2,3,429]]]", None),
            // Not a reply at all: no prefix, or not readable.
            ("[[\"er\",null,null,null,null,429]]", None),
            (")]}'\n[[\"er\",1,", None),
        ] {
            assert_eq!(fault(text), found, "{text:?}");
            if let Some(found) = found {
                assert_eq!(reply(text), Err(found), "{text:?}");
            }
        }
    }

    #[test]
    fn tags_are_only_the_forms_seen() {
        assert_eq!(tag(&json!(["dfe.w.ws", 1])), Some("dfe.w.ws"));
        assert_eq!(tag(&json!(["er"])), Some("er"));
        assert_eq!(tag(&json!(["c", "abcdefgh"])), None);
        assert_eq!(tag(&json!([1, "dfe.x"])), None);
        assert_eq!(tag(&json!("dfe.x")), None);
        assert_eq!(tag(&json!([])), None);
    }

    #[test]
    fn ints_come_as_numbers_or_decimal_strings() {
        assert_eq!(int(&json!(7)), Some(7));
        assert_eq!(int(&json!(-3)), Some(-3));
        assert_eq!(int(&json!("1762800000000000")), Some(1_762_800_000_000_000));
        assert_eq!(int(&json!("9223372036854775807")), Some(i64::MAX));
        // Larger than 64 bits, a fraction, or not a number at all.
        assert_eq!(int(&json!("99999999999999999999")), None);
        assert_eq!(int(&json!(1.5)), None);
        assert_eq!(int(&json!("12a")), None);
        assert_eq!(int(&json!(true)), None);
        assert_eq!(int(&json!(null)), None);
        assert_eq!(int(&json!([1])), None);
    }

    #[test]
    fn flags_come_as_bools_or_one_and_zero() {
        assert_eq!(flag(&json!(true)), Some(true));
        assert_eq!(flag(&json!(false)), Some(false));
        assert_eq!(flag(&json!(1)), Some(true));
        assert_eq!(flag(&json!(0)), Some(false));
        assert_eq!(flag(&json!(2)), None);
        assert_eq!(flag(&json!("1")), None);
        assert_eq!(flag(&json!(null)), None);
    }

    #[test]
    fn a_body_writes_each_field_at_its_place() {
        let mut body = Body::new();
        body.int(2, 40);
        body.long(4, 1_762_800_000_000_000);
        body.bool(5, true);
        body.bool(6, false);
        body.str(7, "AAAAfake01x");
        body.msg(8, |inner| inner.msg(1, |space| space.str(1, "AAAAfake01")));
        body.list(9, [json!(3), json!(1), json!(4)]);
        body.raw(10, json!([null, 2]));
        body.msg(11, |_| {});
        let text = body.finish();
        assert_eq!(
            text,
            r#"[null,40,null,1762800000000000,1,0,"AAAAfake01x",[["AAAAfake01"]],[3,1,4],[null,2],[]]"#
        );
        // What the writer makes, the reader reads back.
        let v = parse(&text, REPLY).unwrap();
        assert_eq!(field(&v, 1), None);
        assert_eq!(field(&v, 2).and_then(int), Some(40));
        assert_eq!(field(&v, 4).and_then(int), Some(1_762_800_000_000_000));
        assert_eq!(field(&v, 5).and_then(flag), Some(true));
        assert_eq!(field(&v, 6).and_then(flag), Some(false));
        assert_eq!(field(&v, 7), Some(&json!("AAAAfake01x")));
        let space = field(field(&v, 8).unwrap(), 1).unwrap();
        assert_eq!(field(space, 1), Some(&json!("AAAAfake01")));
        assert_eq!(field(&v, 11), Some(&json!([])));
        assert_eq!(field(&v, 12), None);
    }

    #[test]
    fn a_body_with_nothing_set_or_a_null_last_is_trimmed() {
        assert_eq!(Body::new().finish(), "[]");
        let mut body = Body::new();
        body.int(1, 1);
        body.raw(3, Value::Null);
        assert_eq!(body.finish(), "[1]");
        // A field set twice keeps the second value.
        let mut body = Body::new();
        body.str(1, "a");
        body.str(1, "b");
        assert_eq!(body.finish(), r#"["b"]"#);
    }

    #[test]
    fn field_100_is_written_in_the_chosen_form_and_reads_back() {
        let mut body = Body::new();
        body.int(2, 32);
        body.msg(100, |header| {
            header.int(1, 0);
            header.int(2, 3);
        });
        let text = body.finish();
        if HIGH_FIELDS_IN_OBJECT {
            assert_eq!(text, r#"[null,32,{"100":[0,3]}]"#);
        } else {
            assert!(text.starts_with("[null,32,null,null,"), "{text}");
            assert!(text.ends_with(",null,[0,3]]"), "{text}");
            assert_eq!(parse(&text, REPLY).unwrap().as_array().unwrap().len(), 100);
        }
        let v = parse(&text, REPLY).unwrap();
        assert_eq!(field(&v, 2).and_then(int), Some(32));
        assert_eq!(field(&v, 100), Some(&json!([0, 3])));
        for f in 3..100 {
            assert_eq!(field(&v, f), None, "field {f}");
        }
    }

    #[test]
    #[cfg_attr(debug_assertions, should_panic(expected = "field 0"))]
    fn a_field_number_out_of_range_is_not_written() {
        // Field numbers are our constants, never input, so one out of range is a bug: debug
        // builds stop at the assertion, and release builds leave it out rather than pad a body
        // with a million `null`s.
        let mut body = Body::new();
        body.int(0, 1);
        body.int(MAX_FIELD + 1, 1);
        assert_eq!(body.finish(), "[]");
    }

    #[test]
    fn huge_and_odd_numbers_parse_or_are_refused_never_a_panic() {
        // Past 64 bits a JSON number is a float, and an int reads it as none. A float too large
        // for f64 does not parse at all.
        let v = read("[123456789012345678901234567890,\"-9223372036854775809\",-9223372036854775808,1e2,-0]").unwrap();
        assert_eq!(field(&v, 1).and_then(int), None);
        assert_eq!(field(&v, 2).and_then(int), None);
        assert_eq!(field(&v, 3).and_then(int), Some(i64::MIN));
        assert_eq!(field(&v, 4).and_then(int), None);
        // `-0` is read as a float, so not an int; nothing sends it.
        assert_eq!(field(&v, 5).and_then(int), None);
        assert_eq!(read("[1e999]"), None);
        // 18446744073709551615 fits in u64 but not in i64.
        assert_eq!(int(&json!(u64::MAX)), None);
        assert_eq!(flag(&json!(u64::MAX)), None);
        assert_eq!(flag(&json!(-1)), None);
        // Three hundred digits are a float and no int; a million are past f64 and do not parse.
        let v = read(&format!("[{}]", "9".repeat(300))).unwrap();
        assert_eq!(field(&v, 1).and_then(int), None);
        assert_eq!(read(&format!("[{}]", "9".repeat(1 << 20))), None);
        // Signs and spaces in a decimal string: a sign is a decimal, a space is not.
        assert_eq!(int(&json!("+12")), Some(12));
        assert_eq!(int(&json!(" 12")), None);
        assert_eq!(int(&json!("")), None);
    }

    #[test]
    fn a_reply_with_hostile_shapes_is_a_fault_not_a_panic() {
        let none = Fault { status: None, code: None };
        // Wrong types where the error's status and code go are left out, not guessed.
        let fault = reply(")]}'\n[[\"er\",,,,,\"x\",,,,[9]]]").unwrap_err();
        assert_eq!(fault, none);
        // A status past 64 bits.
        let fault = reply(")]}'\n[[\"er\",,,,,\"99999999999999999999\"]]").unwrap_err();
        assert_eq!(fault, none);
        // Junk after the prefix, an object, a string and a number are not messages.
        for text in [")]}'\n{}", ")]}'\n\"er\"", ")]}'\n7", ")]}'\n]]]", ")]}'\n[[[[[[[["] {
            assert_eq!(reply(text), Err(none.clone()), "{text:?}");
        }
        // Text over the reply limit is refused before it is read.
        let big = format!(")]}}'\n[[\"dfe.x\",\"{}\"]]", "x".repeat(REPLY.text));
        assert_eq!(reply(&big), Err(none));
    }

    #[test]
    fn a_tagged_section_inside_a_tagged_reply_reads_by_field() {
        // The shape of a paginated_world reply (live findings V12): sections tagged `dfe.w.ws`
        // at field 1, a token at 2, the account revision at 3 and the flat list at 4. Invented values.
        let message = reply(concat!(
            ")]}'\n[[\"dfe.w.pw\",[[\"dfe.w.ws\",null,null,null,[1,2],null,\"tokenfake01\"]],",
            "\"ctokfake0001\",[\"1762800000000000\"],[[[[\"AAAAfake01\"]]]]]]"
        ))
        .unwrap();
        assert_eq!(tag(&message), Some("dfe.w.pw"));
        let sections = field(&message, 1).and_then(Value::as_array).unwrap();
        assert_eq!(sections.len(), 1);
        assert_eq!(tag(&sections[0]), Some("dfe.w.ws"));
        assert_eq!(field(&sections[0], 4), Some(&json!([1, 2])));
        assert_eq!(field(&sections[0], 6), Some(&json!("tokenfake01")));
        let revision = field(&message, 3).unwrap();
        assert_eq!(field(revision, 1).and_then(int), Some(1_762_800_000_000_000));
    }

    #[test]
    fn random_text_never_panics() {
        // A small xorshift generator over characters that matter to the parser and the repair.
        let alphabet: Vec<char> = "[],{}\":0123456789 nultrue\\x,é".chars().collect();
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut text = String::new();
        for _ in 0..20_000 {
            text.clear();
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let len = state % 40;
            for _ in 0..len {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                text.push(alphabet[(state % alphabet.len() as u64) as usize]);
            }
            if let Some(v) = read(&text) {
                for f in 0..6 {
                    let _ = field(&v, f);
                }
            }
        }
    }
}
