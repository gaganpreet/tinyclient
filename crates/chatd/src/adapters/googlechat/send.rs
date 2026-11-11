//! What the user sends: a new message and read marks now; replies, edits, deletes, reactions and
//! typing later.
//!
//! Both calls are written as the web client wrote them in our capture (live findings V3, V13b,
//! V16): a positional JSON array body built by `schema` (the one place the request header is
//! made), with a random trace id on these writes, and `x-goog-chat-space-id` naming the
//! conversation.
//!
//! A new message gets an id we choose: 11 characters of `[A-Za-z0-9_-]` in `create_topic` field
//! 7. The server keeps it as the message id, the thread id and message field 14, in the reply and
//! on the live channel (V16). So our own message comes back on the channel, possibly before the
//! reply; `is_echo` tells the socket thread to drop it, since the reply already gives the row.

use super::arrays;
use super::convert;
use super::http::{Api, CallError};
use super::ids;
use super::schema::{self, ArrayView, ConversationRef, Source};
use protocol::{AccountKey, Message};
use std::collections::VecDeque;
use std::sync::Mutex;

/// The length of the id we choose for a new message (V16).
pub const ID_LEN: usize = 11;

/// Ids of our recent sends, newest last, so their echo on the channel is dropped. Bounded: a
/// send's echo comes within seconds, and older ids only cost a comparison.
static RECENT: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());
const RECENT_LIMIT: usize = 64;

/// Sends a new top-level message and answers with it as the server stored it. The caller tells
/// the shell (`ctx.sent`) with its own client id.
pub fn create_topic(api: &Api, account: &AccountKey, conversation_id: &str, text: &str) -> Result<Message, CallError> {
    let conversation = conversation(conversation_id)?;
    let id = schema::new_message_id();
    let body = schema::create_topic(&api.locale(), &conversation, &id, text);
    remember(&id);
    let reply = api.rpc(schema::CREATE_TOPIC, Some(conversation.id()), body).and_then(|text| read_reply(&text));
    match reply {
        Ok(reply) => Ok(sent_message(account, &ArrayView(&reply), &id, text)),
        Err(err) => {
            // The server may still have kept it; if so its echo must show.
            forget(&id);
            Err(err)
        }
    }
}

/// Marks the conversation read up to `micros`, the time of the newest message read
/// (`mark_group_readstate`, live findings V13b).
pub fn mark_read(api: &Api, conversation_id: &str, micros: i64) -> Result<(), CallError> {
    let conversation = conversation(conversation_id)?;
    let body = schema::mark_group_readstate(&api.locale(), &conversation, micros);
    let text = api.rpc(schema::MARK_GROUP_READSTATE, Some(conversation.id()), body)?;
    schema::ReadMarked::decode(&text).map(drop).map_err(CallError::from)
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

fn conversation(conversation_id: &str) -> Result<ConversationRef, CallError> {
    ids::conversation_ref(conversation_id)
        .ok_or_else(|| CallError::Refused(0, "That is not a Google Chat conversation.".to_owned()))
}

/// The `create_topic` reply's message. `arrays::reply` already takes it out of its outer array.
fn read_reply(text: &str) -> Result<serde_json::Value, CallError> {
    arrays::reply(text).map_err(|fault| {
        let status = fault.status.and_then(|status| u16::try_from(status).ok()).unwrap_or(0);
        CallError::Refused(status, "Google Chat did not accept the message.".to_owned())
    })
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

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::Network;
    use serde_json::{json, Value};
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

    #[test]
    fn our_echo_is_known_by_its_id_until_forgotten() {
        let id = schema::new_message_id();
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
        let first = schema::new_message_id();
        remember(&first);
        for _ in 0..RECENT_LIMIT {
            remember(&schema::new_message_id());
        }
        assert!(!is_echo(&first));
        assert!(recent().len() <= RECENT_LIMIT);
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
