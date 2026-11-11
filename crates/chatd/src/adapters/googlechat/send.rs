//! What the user sends: a new message and read marks now; replies, edits, deletes, reactions and
//! typing later.
//!
//! Both calls are written as the web client wrote them in our capture (live findings V3, V13b,
//! V16): a positional JSON array body, the request header at field 100 with a random trace id
//! (the browser sets one on writes and `0` on reads), and `x-goog-chat-space-id` naming the
//! conversation.
//!
//! A new message gets an id we choose: 11 characters of `[A-Za-z0-9_-]` in `create_topic` field
//! 7. The server keeps it as the message id, the thread id and message field 14, in the reply and
//! on the live channel (V16). So our own message comes back on the channel, possibly before the
//! reply; `is_echo` tells the socket thread to drop it, since the reply already gives the row.

use super::arrays::{self, Body};
use super::convert;
use super::http::{Api, CallError};
use super::ids;
use super::schema::{ArrayView, ConversationRef, Source};
use crate::adapters::Context;
use protocol::{AccountKey, Message};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::Mutex;

/// The note that holds the browser's locale (`session::Account::locale`) until `Api` hands it
/// out. Header field 4 and `Accept-Language` must agree (V3), so it is never guessed when known.
pub const LOCALE_NOTE: &str = "locale";
/// What the capture sent when nothing else is known (V3).
const DEFAULT_LOCALE: &str = "en";

/// Header field 2: the web client (V3; not the spec's iOS value).
const CLIENT_KIND: i64 = 3;
/// Header field 3, as the web client sends it (V3; not a build number).
const HEADER_THREE: i64 = 1;
/// Header field 5: the capability levels the web client sends, value 2 (full) at each of these
/// sub-fields, 78 entries in all (V3, one distinct array in 112 calls).
const CAPABILITIES: &[u32] = &[
    5, 6, 8, 9, 10, 11, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 32, 33, 36, 37, 38, 43, 44, 45, 46,
    48, 51, 53, 54, 55, 56, 58, 60, 61, 62, 63, 64, 65, 66, 67, 68, 69, 70, 72, 73, 75, 76, 78,
];
const CAPABILITY_COUNT: usize = 78;

/// The length of the id we choose for a new message (V16).
pub const ID_LEN: usize = 11;
const ID_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// Ids of our recent sends, newest last, so their echo on the channel is dropped. Bounded: a
/// send's echo comes within seconds, and older ids only cost a comparison.
static RECENT: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());
const RECENT_LIMIT: usize = 64;

/// Sends a new top-level message and answers with it as the server stored it.
pub fn create_topic(
    api: &Api, ctx: &Context, conversation_id: &str, _client_id: &str, text: &str,
) -> Result<protocol::Message, CallError> {
    let conversation = conversation(conversation_id)?;
    let id = new_id().map_err(CallError::Dropped)?;
    let header = header(&trace_id().map_err(CallError::Dropped)?, &locale(ctx));
    let body = body(create_topic_fields(&conversation, &id, text, header));
    remember(&id);
    let reply = api.rpc("create_topic", Some(bare(&conversation)), body).and_then(|text| read_reply(&text));
    match reply {
        Ok(reply) => Ok(sent_message(&ctx.account, &ArrayView(unwrap(&reply)), &id, text)),
        Err(err) => {
            // The server may still have kept it; if so its echo must show.
            forget(&id);
            Err(err)
        }
    }
}

/// Marks the conversation read up to `micros`, the time of the newest message read
/// (`mark_group_readstate`, live findings V13b).
pub fn mark_read(api: &Api, ctx: &Context, conversation_id: &str, micros: i64) -> Result<(), CallError> {
    let conversation = conversation(conversation_id)?;
    let header = header(&trace_id().map_err(CallError::Dropped)?, &locale(ctx));
    let body = body(mark_read_fields(&conversation, micros, header));
    let text = api.rpc("mark_group_readstate", Some(bare(&conversation)), body)?;
    read_reply(&text).map(drop)
}

/// True when `id` (a message's id or its field 14) is one of our recent sends, so the copy on
/// the channel is dropped: the `create_topic` reply gives the row. Only for posted messages
/// (kind 6); an edit of our own message must still go through.
pub fn is_echo(id: &str) -> bool {
    !id.is_empty() && recent().iter().any(|sent| sent == id)
}

fn recent() -> std::sync::MutexGuard<'static, VecDeque<String>> {
    RECENT.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn remember(id: &str) {
    let mut recent = recent();
    if recent.len() >= RECENT_LIMIT {
        recent.pop_front();
    }
    recent.push_back(id.to_owned());
}

fn forget(id: &str) {
    recent().retain(|sent| sent != id);
}

/// The fields of a `create_topic` request (V16): 2 text, 5 conversation, 6 retention `[1]`
/// (permanent, sent for text too), 7 our id, 8 true, 9 options `[1]` (annotations authoritative:
/// the server does not read markup in the text), 100 header. Field 4, the spec's client id, is
/// not sent, and neither is 3: tinyclient sends plain text.
pub fn create_topic_fields(conversation: &ConversationRef, id: &str, text: &str, header: Value) -> Vec<(u32, Value)> {
    vec![
        (2, json!(text)),
        (5, conversation_ref(conversation)),
        (6, json!([1])),
        (7, json!(id)),
        (8, json!(true)),
        (9, json!([1])),
        (100, header),
    ]
}

/// The fields of a `mark_group_readstate` request (V13b): 1 conversation, 2 the time in µs as a
/// decimal string (64-bit values go as strings, V4), 100 header.
pub fn mark_read_fields(conversation: &ConversationRef, micros: i64, header: Value) -> Vec<(u32, Value)> {
    vec![(1, conversation_ref(conversation)), (2, json!(micros.to_string())), (100, header)]
}

/// The request header (V3): 1 trace id, 2 client kind 3, 3 = 1, 4 locale, 5 capability levels.
pub fn header(trace: &str, locale: &str) -> Value {
    let mut levels = vec![Value::Null; CAPABILITY_COUNT];
    for &field in CAPABILITIES {
        levels[field as usize - 1] = json!(2);
    }
    json!([trace, CLIENT_KIND, HEADER_THREE, locale, levels])
}

/// A conversation ref: a space is `[[id]]` (V16); a DM's id goes at ref field 3 (spec §6.3).
pub fn conversation_ref(conversation: &ConversationRef) -> Value {
    match conversation {
        ConversationRef::Space(id) => json!([[id]]),
        ConversationRef::Dm(id) => json!([null, null, [id]]),
    }
}

/// The bare id, for `x-goog-chat-space-id`.
fn bare(conversation: &ConversationRef) -> &str {
    match conversation {
        ConversationRef::Space(id) | ConversationRef::Dm(id) => id,
    }
}

fn conversation(conversation_id: &str) -> Result<ConversationRef, CallError> {
    ids::conversation_ref(conversation_id)
        .ok_or_else(|| CallError::Refused(0, "That is not a Google Chat conversation.".to_owned()))
}

fn locale(ctx: &Context) -> String {
    ctx.note(LOCALE_NOTE).filter(|locale| !locale.is_empty()).unwrap_or_else(|| DEFAULT_LOCALE.to_owned())
}

fn body(fields: Vec<(u32, Value)>) -> String {
    let mut body = Body::new();
    for (field, value) in fields {
        body.raw(field, value);
    }
    body.finish()
}

fn read_reply(text: &str) -> Result<Value, CallError> {
    arrays::reply(text).map_err(|fault| {
        let status = fault.status.and_then(|status| u16::try_from(status).ok()).unwrap_or(0);
        CallError::Refused(status, "Google Chat did not accept the message.".to_owned())
    })
}

/// The reply's message: `[[ "dfe.t.ct", … ]]` holds one tagged message in an outer array (V4).
fn unwrap(reply: &Value) -> &Value {
    match reply.as_array().map(Vec::as_slice) {
        Some([inner @ Value::Array(_)]) => inner,
        _ => reply,
    }
}

/// Our message as the `create_topic` reply stored it (V16: 1 thread, whose 7 holds the message).
/// A reply without it still means the message went, so the row is made from what we sent.
pub fn sent_message<'a, S: Source<'a>>(account: &AccountKey, reply: &S, id: &str, text: &str) -> Message {
    let thread = reply.msg(1);
    let stored = thread
        .as_ref()
        .and_then(|thread| thread.msgs(7).into_iter().next())
        .and_then(|message| convert::read(&message))
        .and_then(|parts| convert::to_message(account, &parts));
    let mut message = stored.unwrap_or_else(|| {
        // The thread's create time (15) or sort time (2), else now.
        let micros = thread
            .as_ref()
            .and_then(|thread| thread.int(15).or_else(|| thread.int(2)))
            .unwrap_or_else(|| crate::hub::now() * 1_000_000);
        let mut message = Message::plain(id, "", text, micros.div_euclid(1_000_000), true);
        message.sent_subsec_millis = (micros.rem_euclid(1_000_000) / 1_000) as u32;
        message
    });
    message.outgoing = true;
    message.sender.id = account.account.clone();
    message
}

/// An id for a new message: 11 characters of `[A-Za-z0-9_-]` (V16).
pub fn new_id() -> Result<String, String> {
    let mut bytes = [0u8; ID_LEN];
    getrandom::fill(&mut bytes).map_err(|_| "No randomness is available.".to_owned())?;
    // 64 symbols divide 256, so masking keeps every symbol equally likely.
    Ok(bytes.iter().map(|byte| char::from(ID_ALPHABET[usize::from(byte & 63)])).collect())
}

/// A trace id for header field 1 on a write: 19 decimal digits, as the browser's 19-20 (V3).
pub fn trace_id() -> Result<String, String> {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).map_err(|_| "No randomness is available.".to_owned())?;
    const LOW: u64 = 1_000_000_000_000_000_000;
    Ok((LOW + u64::from_le_bytes(bytes) % (9 * LOW)).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::Network;
    use std::borrow::Cow;

    /// The same positional reading as `convert`'s tests; see there.
    #[derive(Clone, Copy)]
    struct View<'a>(&'a Value);

    impl<'a> Source<'a> for View<'a> {
        fn int(&self, f: u32) -> Option<i64> {
            match arrays::field(self.0, f)? {
                Value::Number(n) => n.as_i64(),
                Value::String(s) => s.parse().ok(),
                _ => None,
            }
        }
        fn str(&self, f: u32) -> Option<Cow<'a, str>> {
            arrays::field(self.0, f)?.as_str().map(Cow::Borrowed)
        }
        fn msg(&self, f: u32) -> Option<Self> {
            arrays::field(self.0, f).filter(|v| v.is_array()).map(View)
        }
        fn msgs(&self, f: u32) -> Vec<Self> {
            let Some(Value::Array(items)) = arrays::field(self.0, f) else { return Vec::new() };
            items.iter().filter(|v| v.is_array()).map(View).collect()
        }
        fn flag(&self, f: u32) -> bool {
            matches!(arrays::field(self.0, f), Some(Value::Bool(true))) || self.int(f) == Some(1)
        }
    }

    const ME: &str = "100000000000000000001";

    fn account() -> AccountKey {
        AccountKey { network: Network::GoogleChat, account: ME.to_owned() }
    }

    fn get(fields: &[(u32, Value)], f: u32) -> Option<&Value> {
        fields.iter().find(|(field, _)| *field == f).map(|(_, value)| value)
    }

    #[test]
    fn create_topic_sends_the_captured_fields_and_no_client_id() {
        let space = ConversationRef::Space("AAAAfake01".to_owned());
        let fields = create_topic_fields(&space, "AbCdEfGhIj_", "Hello 😀", header("1234567890123456789", "en"));
        assert_eq!(get(&fields, 2), Some(&json!("Hello 😀")));
        assert_eq!(get(&fields, 5), Some(&json!([["AAAAfake01"]])));
        assert_eq!(get(&fields, 6), Some(&json!([1])));
        assert_eq!(get(&fields, 7), Some(&json!("AbCdEfGhIj_")));
        assert_eq!(get(&fields, 8), Some(&json!(true)));
        assert_eq!(get(&fields, 9), Some(&json!([1])));
        assert_eq!(get(&fields, 100).unwrap()[0], json!("1234567890123456789"));
        // No client message id, and no annotations for plain text.
        assert_eq!(get(&fields, 4), None);
        assert_eq!(get(&fields, 3), None);
        let numbers: Vec<u32> = fields.iter().map(|(f, _)| *f).collect();
        assert_eq!(numbers, [2, 5, 6, 7, 8, 9, 100]);
    }

    #[test]
    fn a_dm_is_named_at_ref_field_three() {
        let dm = ConversationRef::Dm("AAAAfakedm1".to_owned());
        assert_eq!(conversation_ref(&dm), json!([null, null, ["AAAAfakedm1"]]));
        assert_eq!(bare(&dm), "AAAAfakedm1");
        assert_eq!(bare(&ConversationRef::Space("AAAAfake01".to_owned())), "AAAAfake01");
    }

    #[test]
    fn mark_read_sends_the_time_as_a_string() {
        let space = ConversationRef::Space("AAAAfake01".to_owned());
        let fields = mark_read_fields(&space, 1_762_800_000_123_456, header("1000000000000000001", "en"));
        assert_eq!(get(&fields, 1), Some(&json!([["AAAAfake01"]])));
        assert_eq!(get(&fields, 2), Some(&json!("1762800000123456")));
        assert!(get(&fields, 100).is_some());
        assert_eq!(fields.len(), 3);
    }

    #[test]
    fn the_header_matches_the_capture() {
        let header = header("1000000000000000001", "de");
        let items = header.as_array().unwrap();
        assert_eq!(items.len(), 5);
        assert_eq!(items[0], json!("1000000000000000001"));
        assert_eq!(items[1], json!(3));
        assert_eq!(items[2], json!(1));
        assert_eq!(items[3], json!("de"));
        let levels = items[4].as_array().unwrap();
        assert_eq!(levels.len(), 78);
        let set: Vec<usize> = (0..levels.len()).filter(|&i| levels[i] == json!(2)).map(|i| i + 1).collect();
        assert_eq!(set, CAPABILITIES.iter().map(|&f| f as usize).collect::<Vec<_>>());
        assert!(levels.iter().all(|level| level.is_null() || *level == json!(2)));
        // Sub-field 1, "enable all", is not set (V3).
        assert!(levels[0].is_null());
    }

    #[test]
    fn new_ids_are_eleven_url_safe_characters_and_differ() {
        let ids: Vec<String> = (0..50).map(|_| new_id().unwrap()).collect();
        for id in &ids {
            assert_eq!(id.len(), ID_LEN);
            assert!(id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'), "{id}");
        }
        let mut unique = ids.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), ids.len());
    }

    #[test]
    fn trace_ids_have_nineteen_digits() {
        for _ in 0..50 {
            let trace = trace_id().unwrap();
            assert_eq!(trace.len(), 19, "{trace}");
            assert!(trace.bytes().all(|b| b.is_ascii_digit()));
            assert_ne!(trace.as_bytes()[0], b'0');
        }
    }

    #[test]
    fn our_echo_is_known_by_its_id_until_forgotten() {
        let id = new_id().unwrap();
        assert!(!is_echo(&id));
        remember(&id);
        assert!(is_echo(&id));
        assert!(!is_echo(""));
        assert!(!is_echo("AAAAother01"));
        forget(&id);
        assert!(!is_echo(&id));
    }

    #[test]
    fn the_echo_list_is_bounded() {
        let first = new_id().unwrap();
        remember(&first);
        for _ in 0..RECENT_LIMIT {
            remember(&new_id().unwrap());
        }
        assert!(!is_echo(&first));
        assert!(recent().len() <= RECENT_LIMIT);
    }

    #[test]
    fn the_reply_is_unwrapped_from_its_outer_array() {
        let reply = json!([["dfe.t.ct", [[null, "AAAAid00001"]]]]);
        assert_eq!(unwrap(&reply), &json!(["dfe.t.ct", [[null, "AAAAid00001"]]]));
        let bare = json!(["dfe.t.ct", 1]);
        assert_eq!(unwrap(&bare), &bare);
    }

    /// A `create_topic` reply in the shape of V16, with invented values.
    fn reply(id: &str, with_message: bool) -> Value {
        let thread_ref = json!([null, id, [["AAAAfake01"]]]);
        let message_ref = json!([[null, null, null, thread_ref.clone()], id]);
        let message = json!([
            message_ref, [[ME, 0], "Grace Example"], "1762800000654321", "1762800000654321",
            null, null, null, null, null, "Hello 😀", null, null, "1762800000654321", id
        ]);
        let messages = if with_message { json!([message]) } else { json!([]) };
        json!([
            "dfe.t.ct",
            [thread_ref, "1762800000654321", null, null, null, null, messages, null, null, null, null, null, [1], null, "1762800000654321"],
            ["1762800000654321", "1762800000000001"]
        ])
    }

    #[test]
    fn the_sent_message_comes_from_the_reply() {
        let value = reply("AbCdEfGhIj_", true);
        let message = sent_message(&account(), &View(&value), "AbCdEfGhIj_", "Hello 😀");
        assert_eq!(message.id, "AbCdEfGhIj_");
        assert_eq!(message.text, "Hello 😀");
        assert!(message.outgoing);
        assert_eq!(message.sender.id, ME);
        assert_eq!(message.sender.name, "Grace Example");
        assert_eq!(message.sent, 1_762_800_000);
        assert_eq!(message.sent_subsec_millis, 654);
    }

    #[test]
    fn a_reply_without_the_message_still_gives_a_row() {
        let value = reply("AbCdEfGhIj_", false);
        let message = sent_message(&account(), &View(&value), "AbCdEfGhIj_", "Hello");
        assert_eq!(message.id, "AbCdEfGhIj_");
        assert_eq!(message.text, "Hello");
        assert!(message.outgoing);
        assert_eq!(message.sender.id, ME);
        assert_eq!(message.sent, 1_762_800_000);
        assert_eq!(message.sent_subsec_millis, 654);

        let empty = json!(["dfe.t.ct"]);
        let message = sent_message(&account(), &View(&empty), "AbCdEfGhIj_", "Hello");
        assert_eq!(message.id, "AbCdEfGhIj_");
        assert!(message.sent > 1_700_000_000);
    }
}
