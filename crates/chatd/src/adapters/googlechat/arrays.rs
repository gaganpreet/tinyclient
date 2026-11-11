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
pub fn reply(_text: &str) -> Result<Value, Fault> {
    todo!()
}

/// The message's type tag (`dfe.*` or `er`), if it has one.
pub fn tag(_v: &Value) -> Option<&str> {
    todo!()
}

/// An int written as a JSON number or as a decimal string (64-bit values come as strings, V4).
pub fn int(_v: &Value) -> Option<i64> {
    todo!()
}

/// A bool written as `true`/`false` or as `1`/`0` (V4).
pub fn flag(_v: &Value) -> Option<bool> {
    todo!()
}

/// Builds one request body, field by field: element n-1 is field n, and fields not set are
/// `null`. Requests carry no type tag (V4).
#[derive(Debug, Default)]
pub struct Body(Vec<Value>);

impl Body {
    pub fn new() -> Body {
        todo!()
    }

    /// A small int, written as a JSON number.
    pub fn int(&mut self, _field: u32, _value: i64) {
        todo!()
    }

    /// A 64-bit value such as a time in µs or an id, written as a decimal string, as the web
    /// client writes them.
    pub fn long(&mut self, _field: u32, _value: i64) {
        todo!()
    }

    pub fn bool(&mut self, _field: u32, _value: bool) {
        todo!()
    }

    pub fn str(&mut self, _field: u32, _value: &str) {
        todo!()
    }

    /// A nested message, built by `build`.
    pub fn msg(&mut self, _field: u32, _build: impl FnOnce(&mut Body)) {
        todo!()
    }

    /// A repeated field.
    pub fn list(&mut self, _field: u32, _values: impl IntoIterator<Item = Value>) {
        todo!()
    }

    /// A value written as it is, such as the capability array copied from the capture.
    pub fn raw(&mut self, _field: u32, _value: Value) {
        todo!()
    }

    /// The JSON text. Field 100 (the request header) is written the way the web client writes it.
    pub fn finish(self) -> String {
        todo!()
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
        let reply = read(")]}'\n[[\"er\",null,null,null,403,null,null,null,7]]").unwrap();
        let error = field(&reply, 1).unwrap();
        assert_eq!(error.get(0).and_then(Value::as_str), Some("er"));
        assert_eq!(field(error, 4), Some(&json!(403)));
        assert_eq!(field(error, 8), Some(&json!(7)));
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
