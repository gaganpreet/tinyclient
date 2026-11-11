//! Positional JSON arrays, where Google sends them instead of binary protobuf: elided entries,
//! a leading type tag, and a trailing object for high field numbers. The parsed value is
//! transient; nothing keeps it.
//!
//! The rules are in spec §4 and were checked against the web client's traffic (live findings V4):
//! a reply starts with `)]}'` and a newline, a message's element 0 may be a type tag such as
//! `dfe.w.pw` (or `er` for an error), and the element at position i after the tag is field i.
//! Google may write an absent field as nothing at all (`[1,,3]`), which is not JSON, so the text
//! is repaired before it is parsed. 64-bit ints come as strings and bools sometimes as 1 or 0;
//! the readers in `schema.rs` deal with that, since only they know a field's type.

use serde_json::Value;

/// A bound on one reply. The largest we expect, the listing at page size 999, is a few MB.
const MAX_TEXT: usize = 16 << 20;

/// Parses the text, repairing elisions and leading junk. `None` when it cannot be read.
pub fn parse(text: &str) -> Option<Value> {
    if text.len() > MAX_TEXT {
        return None;
    }
    // A message is always an array, so whatever comes before the first `[` is the anti-JSON
    // prefix `)]}'` or framing, not data.
    let text = &text[text.find('[')?..];
    first_value(text).or_else(|| first_value(&repair(text)?))
}

/// The first JSON value in the text. Anything after it, such as the next chunk's length, is
/// left alone.
fn first_value(text: &str) -> Option<Value> {
    serde_json::Deserializer::from_str(text).into_iter::<Value>().next()?.ok()
}

/// Writes `null` into each elided entry: `[1,,3]` becomes `[1,null,3]`, `[,2]` becomes
/// `[null,2]` and `[1,]` becomes `[1,null]`. Strings are copied as they are. `None` when there
/// was nothing to repair, so the caller does not parse the same text twice.
fn repair(text: &str) -> Option<String> {
    let mut out = String::with_capacity(text.len() + text.len() / 8);
    let mut in_string = false;
    let mut escaped = false;
    // The last character outside a string that was not white space.
    let mut previous = ' ';
    let mut changed = false;
    for c in text.chars() {
        if in_string {
            out.push(c);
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
            out.push(c);
            continue;
        }
        let elided = match c {
            ',' => previous == '[' || previous == ',',
            ']' => previous == ',',
            _ => false,
        };
        if elided {
            out.push_str("null");
            changed = true;
        }
        if c == '"' {
            in_string = true;
        }
        out.push(c);
        previous = c;
    }
    changed.then_some(out)
}

/// A type tag names the message and is not a field. Only the forms seen on the wire count, so a
/// message whose field 1 is a string, such as an id or a session name, is not misread.
fn is_tag(s: &str) -> bool {
    s == "er" || s.starts_with("dfe.")
}

/// Field `f`, counted from 1, looking in the trailing object when the array is too short.
///
/// An elided or null entry is `None`, as an absent field is.
pub fn field(v: &Value, f: u32) -> Option<&Value> {
    let items = v.as_array()?;
    let index = usize::try_from(f).ok()?.checked_sub(1)?;
    let skip = usize::from(items.first().and_then(Value::as_str).is_some_and(is_tag));
    let items = &items[skip..];
    // A trailing object holds fields by number, for numbers too high to write positionally.
    let (positional, extension) = match items.split_last() {
        Some((Value::Object(map), rest)) => (rest, Some(map)),
        _ => (items, None),
    };
    let found = positional.get(index).filter(|x| !x.is_null());
    found.or_else(|| extension?.get(&f.to_string()).filter(|x| !x.is_null()))
}

#[cfg(test)]
mod tests {
    use super::super::wire;
    use super::*;
    use base64::Engine;
    use serde_json::json;

    #[test]
    fn plain_json_reads_as_it_is() {
        let v = parse("[1,\"two\",[3]]").unwrap();
        assert_eq!(field(&v, 1), Some(&json!(1)));
        assert_eq!(field(&v, 2), Some(&json!("two")));
        assert_eq!(field(&v, 3), Some(&json!([3])));
        assert_eq!(field(&v, 4), None);
        assert_eq!(field(&v, 0), None);
    }

    #[test]
    fn elided_entries_become_absent_fields() {
        let v = parse("[1,,3]").unwrap();
        assert_eq!(v, json!([1, null, 3]));
        assert_eq!(field(&v, 1), Some(&json!(1)));
        assert_eq!(field(&v, 2), None);
        assert_eq!(field(&v, 3), Some(&json!(3)));

        assert_eq!(parse("[,,2]").unwrap(), json!([null, null, 2]));
        assert_eq!(parse("[1,]").unwrap(), json!([1, null]));
        assert_eq!(parse("[ 1 , , [ , 4 ] ]").unwrap(), json!([1, null, [null, 4]]));
        assert_eq!(parse("[[],[,]]").unwrap(), json!([[], [null, null]]));
    }

    #[test]
    fn commas_inside_strings_are_not_repaired() {
        let v = parse(r#"["a,,b",,"c\",,d",]"#).unwrap();
        assert_eq!(v, json!(["a,,b", null, "c\",,d", null]));
    }

    #[test]
    fn the_anti_json_prefix_and_trailing_text_are_skipped() {
        let v = parse(")]}'\n[[\"dfe.hb.hbr\"]]").unwrap();
        assert_eq!(v, json!([["dfe.hb.hbr"]]));
        let v = parse("51\n[[0,[\"c\",\"abcdefgh\",\"\",8,15,30000]]]\n8\n[1,52,7]").unwrap();
        assert_eq!(v, json!([[0, ["c", "abcdefgh", "", 8, 15, 30000]]]));
    }

    #[test]
    fn a_leading_type_tag_is_not_a_field() {
        let reply = parse(")]}'\n[[\"dfe.w.pw\",[\"dfe.w.ws\",7],,\"1700000000000000\"]]").unwrap();
        let world = field(&reply, 1).unwrap();
        assert_eq!(field(world, 1), Some(&json!(["dfe.w.ws", 7])));
        assert_eq!(field(field(world, 1).unwrap(), 1), Some(&json!(7)));
        assert_eq!(field(world, 2), None);
        assert_eq!(field(world, 3), Some(&json!("1700000000000000")));
    }

    #[test]
    fn an_error_reply_is_read_after_its_tag() {
        let reply = parse(")]}'\n[[\"er\",null,null,null,403,null,null,null,7]]").unwrap();
        let error = field(&reply, 1).unwrap();
        assert_eq!(error.get(0).and_then(Value::as_str), Some("er"));
        assert_eq!(field(error, 4), Some(&json!(403)));
        assert_eq!(field(error, 8), Some(&json!(7)));
    }

    #[test]
    fn a_string_that_is_not_a_tag_is_field_one() {
        // The channel's session reply and chooseServer's reply both start with real data.
        let v = parse("[\"c\",\"abcdefgh\",\"\",8,15,30000]").unwrap();
        assert_eq!(field(&v, 1), Some(&json!("c")));
        assert_eq!(field(&v, 6), Some(&json!(30000)));
        let v = parse("[\"gsession\",1,null,\"1762800000000000\",\"1762800000000001\"]").unwrap();
        assert_eq!(field(&v, 1), Some(&json!("gsession")));
        assert_eq!(field(&v, 3), None);
        // A space id, nested as its own message.
        let v = parse("[[\"AAAAbcdEfgh\"]]").unwrap();
        assert_eq!(field(field(&v, 1).unwrap(), 1), Some(&json!("AAAAbcdEfgh")));
    }

    #[test]
    fn a_trailing_object_holds_high_fields() {
        let v = parse(r#"["dfe.x",1,,{"3":"three","100":[5]}]"#).unwrap();
        assert_eq!(field(&v, 1), Some(&json!(1)));
        assert_eq!(field(&v, 2), None);
        assert_eq!(field(&v, 3), Some(&json!("three")));
        assert_eq!(field(&v, 100), Some(&json!([5])));
        assert_eq!(field(&v, 4), None);
        // An object alone is all extension.
        let v = parse(r#"[{"1":true}]"#).unwrap();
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
            assert_eq!(parse(text), None, "{text:?}");
        }
        assert_eq!(parse(&format!("[{}]", " ".repeat(MAX_TEXT))), None);
    }

    #[test]
    fn deep_nesting_is_refused_not_a_stack_overflow() {
        let text = "[".repeat(100_000);
        assert_eq!(parse(&text), None);
        let text = format!("{}{}", "[".repeat(10_000), "]".repeat(10_000));
        assert_eq!(parse(&text), None);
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
        let v = parse(&chunk).unwrap();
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
            if let Some(v) = parse(&text) {
                for f in 0..6 {
                    let _ = field(&v, f);
                }
            }
        }
    }
}
