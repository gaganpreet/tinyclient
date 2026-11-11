//! Our structs for every request and response the adapter uses, decoded through one trait so
//! each message is read once, whether it came as binary protobuf (a realtime event envelope) or
//! as a positional JSON array (an `/api` reply).
//!
//! Field numbers are the specification's (spec §6-§9), checked against our own capture where it
//! reached (live findings, "LF"). Where the two differ the capture wins: the common header is
//! `[stamp, 3, 1, locale, capabilities]` (LF V3), `list_topics` threads come oldest first (LF
//! V13a), `create_topic` carries our id in field 7 and no field 4 (LF V16), and an event
//! envelope's payloads sit in field 8 with their kind at payload field 12 (LF V22).
//!
//! Every name here is ours. Nothing keeps a parsed tree: each reply is decoded into these structs
//! in the function that parsed it.

use super::arrays::{self, Body, Fault};
use super::http::CallError;
use super::wire;
use serde_json::Value;
use std::borrow::Cow;

/// One encoded message, from either source. Field numbers are the specification's. `int` reads a
/// number or a decimal string, and `flag` a bool or 1/0, since the positional form writes them
/// either way (live findings V4).
///
/// A field reads the same through `ArrayView` and `WireView`: an int is an int, its digits are its
/// string, only 1 is a true flag, and an absent or unreadable field is `None`, empty or false.
/// Two differences come from protobuf itself, which writes a string and a message the same way:
/// `WireView::msg` of a string field gives a view of its bytes, and `WireView::str` of a message
/// field gives its bytes as text. The readers only ask each field for its own type, so neither
/// shows. Neither view panics or allocates more than its input holds, whatever the input.
pub trait Source<'a> {
    fn int(&self, f: u32) -> Option<i64>;
    fn str(&self, f: u32) -> Option<Cow<'a, str>>;
    fn msg(&self, f: u32) -> Option<Self> where Self: Sized;
    fn msgs(&self, f: u32) -> Vec<Self> where Self: Sized;
    fn flag(&self, f: u32) -> bool;
}

/// A message written as a positional JSON array (an `/api` reply), its type tag skipped.
#[derive(Debug, Clone, Copy)]
pub struct ArrayView<'a>(pub &'a Value);

impl<'a> Source<'a> for ArrayView<'a> {
    /// `true` and `false` read as 1 and 0, as a bool on the wire is a varint and reads so there.
    fn int(&self, f: u32) -> Option<i64> {
        match arrays::field(self.0, f)? {
            Value::Bool(b) => Some(i64::from(*b)),
            v => arrays::int(v),
        }
    }

    /// A number where a string is expected is read as its digits: ids are strings, but the
    /// positional form is loose about types (LF V4).
    fn str(&self, f: u32) -> Option<Cow<'a, str>> {
        match arrays::field(self.0, f)? {
            Value::String(s) => Some(Cow::Borrowed(s.as_str())),
            Value::Number(n) => Some(Cow::Owned(n.to_string())),
            _ => None,
        }
    }

    fn msg(&self, f: u32) -> Option<Self> {
        arrays::field(self.0, f).filter(|v| v.is_array()).map(ArrayView)
    }

    /// A repeated message is an array of arrays. Entries that are not messages are skipped.
    fn msgs(&self, f: u32) -> Vec<Self> {
        let Some(Value::Array(items)) = arrays::field(self.0, f) else { return Vec::new() };
        items.iter().filter(|v| v.is_array()).map(ArrayView).collect()
    }

    fn flag(&self, f: u32) -> bool {
        arrays::field(self.0, f).and_then(arrays::flag).unwrap_or(false)
    }
}

/// A message in binary protobuf (an event envelope from the live channel).
#[derive(Debug, Clone, Copy)]
pub struct WireView<'a>(pub &'a [u8]);

impl<'a> Source<'a> for WireView<'a> {
    /// Ints are varints on the wire. A fixed-width or decimal-string value is read too, so a
    /// field Google moves between forms still reads.
    fn int(&self, f: u32) -> Option<i64> {
        match wire::get(self.0, f)? {
            wire::Value::Varint(v) | wire::Value::Fixed64(v) => Some(v as i64),
            wire::Value::Fixed32(v) => Some(i64::from(v)),
            wire::Value::Bytes(b) => std::str::from_utf8(b).ok()?.parse().ok(),
        }
    }

    /// Text that is not UTF-8 is repaired with U+FFFD rather than dropped, so a message with a
    /// broken character still shows. A varint is read as its digits, as `ArrayView` reads a
    /// number, so a field reads the same from either source.
    fn str(&self, f: u32) -> Option<Cow<'a, str>> {
        match wire::get(self.0, f)? {
            wire::Value::Bytes(b) => Some(String::from_utf8_lossy(b)),
            wire::Value::Varint(v) => Some(Cow::Owned((v as i64).to_string())),
            _ => None,
        }
    }

    fn msg(&self, f: u32) -> Option<Self> {
        match wire::get(self.0, f)? {
            wire::Value::Bytes(b) => Some(WireView(b)),
            _ => None,
        }
    }

    fn msgs(&self, f: u32) -> Vec<Self> {
        wire::all(self.0, f)
            .filter_map(|v| match v {
                wire::Value::Bytes(b) => Some(WireView(b)),
                _ => None,
            })
            .collect()
    }

    /// Only 1 is true, as for `ArrayView`: a field that holds 2 is not a bool, whatever protobuf
    /// would make of it, and a flag reads the same from either source.
    fn flag(&self, f: u32) -> bool {
        matches!(wire::get(self.0, f), Some(wire::Value::Varint(1)))
    }
}

/// A string field that is present and not empty, owned.
fn text<'a>(s: &impl Source<'a>, f: u32) -> Option<String> {
    s.str(f).filter(|t| !t.is_empty()).map(Cow::into_owned)
}

/// A time field: µs since the epoch, where 0 means "not set" (spec §4).
fn time<'a>(s: &impl Source<'a>, f: u32) -> Option<i64> {
    s.int(f).filter(|&t| t > 0)
}

// ---------------------------------------------------------------------------------------------
// Identifiers (spec §6.3)

/// A space or a direct message. Ids on the wire are bare, with no kind prefix.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ConversationRef {
    Space(String),
    Dm(String),
}

impl ConversationRef {
    /// Field 1 holds a space ref and field 3 a DM ref, each with its id at field 1. A space is
    /// written `[[id]]` (LF V16); a DM `[null,null,[id]]` (spec §6.3).
    pub fn read<'a>(s: &impl Source<'a>) -> Option<ConversationRef> {
        if let Some(dm) = s.msg(3).and_then(|dm| text(&dm, 1)) {
            return Some(ConversationRef::Dm(dm));
        }
        s.msg(1).and_then(|space| text(&space, 1)).map(ConversationRef::Space)
    }

    /// The bare id, as `x-goog-chat-space-id` carries it (LF V3).
    pub fn id(&self) -> &str {
        match self {
            ConversationRef::Space(id) | ConversationRef::Dm(id) => id,
        }
    }

    /// A direct message, not a space or group.
    pub fn is_direct(&self) -> bool {
        matches!(self, ConversationRef::Dm(_))
    }

    /// Writes this ref into `body` as the message it is.
    pub fn write(&self, body: &mut Body) {
        match self {
            ConversationRef::Space(id) => body.msg(1, |space| space.str(1, id)),
            ConversationRef::Dm(id) => body.msg(3, |dm| dm.str(1, id)),
        }
    }
}

/// A thread names its conversation. A top-level message is a thread whose id is its own.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ThreadRef {
    pub conversation: ConversationRef,
    pub id: String,
}

impl ThreadRef {
    /// 2 thread id, 3 conversation.
    pub fn read<'a>(s: &impl Source<'a>) -> Option<ThreadRef> {
        Some(ThreadRef { id: text(s, 2)?, conversation: ConversationRef::read(&s.msg(3)?)? })
    }
}

/// A message's parent is always a thread.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MessageRef {
    pub thread: ThreadRef,
    pub id: String,
}

impl MessageRef {
    /// 1 parent, whose field 4 is the thread; 2 message id.
    pub fn read<'a>(s: &impl Source<'a>) -> Option<MessageRef> {
        let thread = ThreadRef::read(&s.msg(1)?.msg(4)?)?;
        Some(MessageRef { thread, id: text(s, 2)? })
    }
}

/// A person or a bot, by numeric account id.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UserRef {
    pub id: String,
    pub bot: bool,
}

impl UserRef {
    /// 1 id, 2 kind (1 is a bot).
    pub fn read<'a>(s: &impl Source<'a>) -> Option<UserRef> {
        Some(UserRef { id: text(s, 1)?, bot: s.int(2) == Some(1) })
    }
}

/// The server's position in the event stream, kept to catch up after a reconnect. The listing
/// and `list_topics` give one stamp, `[TS]`; a send's reply and each stream event give two,
/// `[TS now, TS previous]` (LF V16, live findings 2 V11).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Revision {
    /// µs.
    pub at: i64,
    /// µs; only where the reply gives two stamps.
    pub previous: Option<i64>,
}

impl Revision {
    pub fn read<'a>(s: &impl Source<'a>) -> Option<Revision> {
        Some(Revision { at: s.int(1)?, previous: s.int(2) })
    }
}

// ---------------------------------------------------------------------------------------------
// The listing (spec §6.1, §6.2; LF V12)

/// How far the user has read in one conversation, and whether it belongs in the tree (spec §6.2).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReadState {
    /// 2, µs.
    pub last_read: Option<i64>,
    /// 4.
    pub unread: i64,
    /// 5.
    pub starred: bool,
    /// 9: when the user hid (archived) it, µs.
    pub hidden_at: Option<i64>,
    /// 15.
    pub blocked: bool,
    /// 16: whether the user is in it. 2 is read as a member; absent (or 0) is taken as a member
    /// too, since the listing holds the user's own conversations. Other values: not seen in our
    /// captures, and such a conversation is left out.
    pub membership: Option<i64>,
    /// 18, µs.
    pub marked_unread_at: Option<i64>,
    /// 29: the newest top-level message, µs.
    pub last_message: Option<i64>,
}

/// Read state field 16 for a conversation the user is in.
#[allow(dead_code, reason = "sync.rs reads the listing and the glue reads pages through views, which keep quotes and reactions; these typed readers wait for catch-up (V11)")]
pub const IN_CONVERSATION: i64 = 2;

impl ReadState {
    pub fn read<'a>(s: &impl Source<'a>) -> ReadState {
        ReadState {
            last_read: time(s, 2),
            unread: s.int(4).unwrap_or(0).max(0),
            starred: s.flag(5),
            hidden_at: time(s, 9),
            blocked: s.flag(15),
            membership: s.int(16).filter(|&m| m != 0),
            marked_unread_at: time(s, 18),
            last_message: time(s, 29),
        }
    }

    /// Whether the conversation goes in the tree: not hidden, not blocked, and the user is in it
    /// (field 16 absent or [`IN_CONVERSATION`]).
    #[allow(dead_code, reason = "sync.rs reads the listing and the glue reads pages through views, which keep quotes and reactions; these typed readers wait for catch-up (V11)")]
    pub fn shown(&self) -> bool {
        self.hidden_at.is_none() && !self.blocked && self.membership.is_none_or(|m| m == IN_CONVERSATION)
    }
}

/// One row of the conversation listing (`paginated_world` field 4, spec §6.1). LF V12 saw fields
/// 1-4, 6, 7, 9-11, 14, 19, 23, 24, 26, 27, 30, 32, 37, 38 and 41, but not 5 or 20, so the
/// names are also read from field 37 (spec: name details 1 name, 2 the people of a DM, 3 the
/// people a group is named after).
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code, reason = "sync.rs reads the listing and the glue reads pages through views, which keep quotes and reactions; these typed readers wait for catch-up (V11)")]
pub struct ListingEntry {
    /// 1.
    pub conversation: ConversationRef,
    /// 2.
    pub revision: Option<Revision>,
    /// 3: the time the listing orders it by, µs.
    pub ordered_at: Option<i64>,
    /// 4.
    pub read: ReadState,
    /// 5 (spec, not captured), else 37.1: a space's name.
    pub name: Option<String>,
    /// 6.1, else 37.2.1: everyone a DM is between, the user included.
    pub direct_with: Vec<UserRef>,
    /// 20.1 (spec, not captured), else 37.3.1: the people an unnamed group is named after.
    pub naming_users: Vec<UserRef>,
    /// 20.3 (spec, not captured), else 37.3.3: the server's name for an unnamed group.
    pub generated_name: Option<String>,
}

#[allow(dead_code, reason = "sync.rs reads the listing and the glue reads pages through views, which keep quotes and reactions; these typed readers wait for catch-up (V11)")]
impl ListingEntry {
    pub fn read<'a, S: Source<'a>>(s: &S) -> Option<ListingEntry> {
        let details = s.msg(37);
        // The users of a members or naming message (field 1 of either).
        let users = |m: Option<S>| m.map(|m| m.msgs(1).iter().filter_map(UserRef::read).collect()).unwrap_or_default();
        let mut direct_with: Vec<UserRef> = users(s.msg(6));
        if direct_with.is_empty() {
            direct_with = users(details.as_ref().and_then(|d| d.msg(2)));
        }
        let naming = s.msg(20).or_else(|| details.as_ref().and_then(|d| d.msg(3)));
        Some(ListingEntry {
            conversation: ConversationRef::read(&s.msg(1)?)?,
            revision: s.msg(2).as_ref().and_then(Revision::read),
            ordered_at: time(s, 3),
            read: s.msg(4).as_ref().map(ReadState::read).unwrap_or_default(),
            name: text(s, 5).or_else(|| details.as_ref().and_then(|d| text(d, 1))),
            direct_with,
            naming_users: users(naming.as_ref().and_then(|n| n.msg(1))),
            generated_name: naming.as_ref().and_then(|n| text(n, 3)),
        })
    }
}

/// One section response of a listing (tag `dfe.w.ws`). Sections carry no items of their own
/// (LF V12); they echo their filter at field 4 and may say where their next page starts at
/// field 6.
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code, reason = "sync.rs reads the listing and the glue reads pages through views, which keep quotes and reactions; these typed readers wait for catch-up (V11)")]
pub struct Section {
    /// 4: the filter, kept as JSON so a refresh can send the browser's own filter back.
    pub filter: Option<Value>,
    /// 5.
    pub has_more: bool,
    /// 6: where the next page starts, sent back as it came.
    pub continue_from: Option<String>,
}

/// A `paginated_world` reply (tag `dfe.w.pw`), or the bootstrap's copy of one (LF V1, V12).
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code, reason = "sync.rs reads the listing and the glue reads pages through views, which keep quotes and reactions; these typed readers wait for catch-up (V11)")]
pub struct World {
    /// 1.
    pub sections: Vec<Section>,
    /// 3: the account revision.
    pub account_rev: Option<Revision>,
    /// 4: every conversation of this page, flat.
    pub entries: Vec<ListingEntry>,
}

#[allow(dead_code, reason = "sync.rs reads the listing and the glue reads pages through views, which keep quotes and reactions; these typed readers wait for catch-up (V11)")]
pub const TAG_WORLD: &str = "dfe.w.pw";

#[allow(dead_code, reason = "sync.rs reads the listing and the glue reads pages through views, which keep quotes and reactions; these typed readers wait for catch-up (V11)")]
impl World {
    /// An `/api` reply.
    pub fn decode(text: &str) -> Result<World, Bad> {
        decode(text, TAG_WORLD, |v| World::read(v.0))
    }

    /// The `dfe.w.pw` text the bootstrap page holds (`boot::Boot::world`): the array alone, with
    /// no `)]}'` before it.
    pub fn inline(text: &str) -> Result<World, Bad> {
        let message = arrays::parse(text, arrays::REPLY).ok_or(Bad::Shape(TAG_WORLD))?;
        expect_tag(&message, TAG_WORLD)?;
        World::read(&message).ok_or(Bad::Shape(TAG_WORLD))
    }

    /// The listing is only ever JSON, so the filter can be kept as it came.
    fn read(v: &Value) -> Option<World> {
        let view = ArrayView(v);
        let sections = view
            .msgs(1)
            .into_iter()
            .map(|section| Section {
                filter: arrays::field(section.0, 4).cloned(),
                has_more: section.flag(5),
                continue_from: text(&section, 6),
            })
            .collect();
        Some(World {
            sections,
            account_rev: view.msg(3).as_ref().and_then(Revision::read),
            entries: view.msgs(4).iter().filter_map(ListingEntry::read).collect(),
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Messages (spec §8.5, §9.3)

/// A mention inside a message (annotation field 5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mention {
    /// 1. Absent when the mention is not of one person.
    pub user: Option<UserRef>,
    /// 2: 3 a mention of one person. Other values come from the spec and are not yet captured.
    pub kind: Option<i64>,
    /// 4.
    pub name: Option<String>,
}

/// One annotation over the text: formatting, a mention or a link. Offsets are UTF-16 code units
/// (spec §4; LF V16 could not test them).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Annotation {
    /// 1: 1 link, 6 mention, 8 format. Other values come from the spec and are not yet captured.
    pub kind: i64,
    /// 2.
    pub start: i64,
    /// 3.
    pub length: i64,
    /// 5.
    pub mention: Option<Mention>,
    /// 7.7.3: a link's address.
    pub url: Option<String>,
    /// 8.1: 1 bold, 2 italic. Values other than 1 and 2 come from the spec and are not yet
    /// captured.
    pub format: Option<i64>,
}

pub const ANNOTATION_LINK: i64 = 1;
pub const ANNOTATION_MENTION: i64 = 6;
pub const ANNOTATION_FORMAT: i64 = 8;

impl Annotation {
    pub fn read<'a>(s: &impl Source<'a>) -> Annotation {
        Annotation {
            kind: s.int(1).unwrap_or(0),
            start: s.int(2).unwrap_or(0).max(0),
            length: s.int(3).unwrap_or(0).max(0),
            mention: s.msg(5).map(|m| Mention {
                user: m.msg(1).as_ref().and_then(UserRef::read),
                kind: m.int(2),
                name: text(&m, 4),
            }),
            url: s.msg(7).and_then(|link| link.msg(7)).and_then(|wrapper| text(&wrapper, 3)),
            format: s.msg(8).and_then(|f| f.int(1)),
        }
    }
}

/// A message as the server sends it, before it becomes a `protocol::Message`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    /// 1: its thread and conversation too.
    pub id: MessageRef,
    /// 2.1.
    pub author: Option<UserRef>,
    /// 2.2, when the server sent the profile and not only the id.
    pub author_name: Option<String>,
    /// 3, µs.
    pub created: Option<i64>,
    /// 4, µs: changes on reactions too.
    pub updated: Option<i64>,
    /// 8, µs.
    pub deleted_at: Option<i64>,
    /// 10.
    pub text: String,
    /// 11.
    pub annotations: Vec<Annotation>,
    /// 13, µs.
    pub ordered_at: Option<i64>,
    /// 14: the id the sender chose. For our own sends it equals the id (LF V16), so an echo is
    /// matched on either.
    pub client_id: Option<String>,
    /// 17, µs.
    pub edited: Option<i64>,
    /// 28 == 2: a system notice, not shown (spec §8.4).
    pub system: bool,
}

/// The most annotations read off one message. A message has a handful; this only bounds a
/// broken or hostile one.
const MAX_ANNOTATIONS: usize = 500;

impl Message {
    pub fn read<'a>(s: &impl Source<'a>) -> Option<Message> {
        let author = s.msg(2);
        Some(Message {
            id: MessageRef::read(&s.msg(1)?)?,
            author: author.as_ref().and_then(|a| a.msg(1)).as_ref().and_then(UserRef::read),
            author_name: author.as_ref().and_then(|a| text(a, 2)),
            created: time(s, 3),
            updated: time(s, 4),
            deleted_at: time(s, 8),
            text: s.str(10).map(Cow::into_owned).unwrap_or_default(),
            annotations: s.msgs(11).iter().take(MAX_ANNOTATIONS).map(Annotation::read).collect(),
            ordered_at: time(s, 13),
            client_id: text(s, 14),
            edited: time(s, 17),
            system: s.int(28) == Some(2),
        })
    }
}

/// A topic: a top-level message and its replies (spec §9.2 thread; LF V13a, V16).
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code, reason = "sync.rs reads the listing and the glue reads pages through views, which keep quotes and reactions; these typed readers wait for catch-up (V11)")]
pub struct Thread {
    /// 1. When absent, the first message's thread.
    pub thread: ThreadRef,
    /// 2, µs.
    pub ordered_at: Option<i64>,
    /// 7: the head first.
    pub messages: Vec<Message>,
    /// 12.
    pub system: bool,
    /// 15, µs.
    pub created: Option<i64>,
}

#[allow(dead_code, reason = "sync.rs reads the listing and the glue reads pages through views, which keep quotes and reactions; these typed readers wait for catch-up (V11)")]
impl Thread {
    pub fn read<'a>(s: &impl Source<'a>) -> Option<Thread> {
        let messages: Vec<Message> = s.msgs(7).iter().filter_map(Message::read).collect();
        let thread = s.msg(1).as_ref().and_then(ThreadRef::read).or_else(|| Some(messages.first()?.id.thread.clone()))?;
        Some(Thread { thread, ordered_at: time(s, 2), messages, system: s.flag(12), created: time(s, 15) })
    }
}

// ---------------------------------------------------------------------------------------------
// Replies

/// A reply that did not decode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Bad {
    /// The server answered with an `er` message, or the reply could not be read at all.
    Fault(Fault),
    /// A reply of another kind than asked for. Only the tag is kept, for the log.
    Tag(String),
    /// The reply had the right tag but not the fields it must have.
    Shape(&'static str),
}

impl From<Bad> for CallError {
    fn from(bad: Bad) -> CallError {
        match bad {
            Bad::Fault(Fault { status: Some(status), code }) => CallError::Refused(
                u16::try_from(status).unwrap_or(0),
                match code {
                    Some(code) => format!("Google Chat refused this (status {status}, code {code})."),
                    None => format!("Google Chat refused this (status {status})."),
                },
            ),
            Bad::Fault(Fault { status: None, .. }) => {
                CallError::Refused(0, "Google Chat sent a reply tinyclient can't read.".to_owned())
            }
            Bad::Tag(tag) => CallError::Refused(0, format!("Google Chat sent a different reply ({tag}) than asked for.")),
            Bad::Shape(tag) => CallError::Refused(0, format!("Google Chat sent a reply ({tag}) tinyclient can't read.")),
        }
    }
}

/// A missing tag is accepted (the reader does not need it); a different one is not.
fn expect_tag(message: &Value, expected: &str) -> Result<(), Bad> {
    match arrays::tag(message) {
        Some(tag) if tag != expected => Err(Bad::Tag(tag.to_owned())),
        _ => Ok(()),
    }
}

/// Reads an `/api` reply of the kind `expected` with `read`.
fn decode<T>(text: &str, expected: &'static str, read: impl FnOnce(ArrayView<'_>) -> Option<T>) -> Result<T, Bad> {
    let message = arrays::reply(text).map_err(Bad::Fault)?;
    expect_tag(&message, expected)?;
    read(ArrayView(&message)).ok_or(Bad::Shape(expected))
}

pub const TAG_TOPICS: &str = "dfe.t.lt";
#[allow(dead_code, reason = "sync.rs reads the listing and the glue reads pages through views, which keep quotes and reactions; these typed readers wait for catch-up (V11)")]
pub const TAG_CREATED: &str = "dfe.t.ct";
pub const TAG_READ_MARKED: &str = "dfe.rs.mgrs";

/// A `list_topics` reply (tag `dfe.t.lt`, LF V13a).
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code, reason = "sync.rs reads the listing and the glue reads pages through views, which keep quotes and reactions; these typed readers wait for catch-up (V11)")]
pub struct Topics {
    /// 1: oldest first, as the server sends them (LF V13a).
    pub threads: Vec<Thread>,
    /// 3.
    pub conversation_revision: Option<Revision>,
    /// 4: the page reaches the start of the conversation.
    pub contains_oldest: bool,
    /// 5: the page reaches the newest message.
    pub contains_newest: bool,
}

#[allow(dead_code, reason = "sync.rs reads the listing and the glue reads pages through views, which keep quotes and reactions; these typed readers wait for catch-up (V11)")]
impl Topics {
    pub fn decode(text: &str) -> Result<Topics, Bad> {
        decode(text, TAG_TOPICS, |v| {
            Some(Topics {
                threads: v.msgs(1).iter().filter_map(Thread::read).collect(),
                conversation_revision: v.msg(3).as_ref().and_then(Revision::read),
                contains_oldest: v.flag(4),
                contains_newest: v.flag(5),
            })
        })
    }
}

/// A `create_topic` reply (tag `dfe.t.ct`, LF V16): the new thread, whose id is the message id,
/// and the conversation's revision after the send (both stamps).
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code, reason = "sync.rs reads the listing and the glue reads pages through views, which keep quotes and reactions; these typed readers wait for catch-up (V11)")]
pub struct Created {
    /// 1.
    pub thread: Thread,
    /// 2: `[now, previous]`.
    pub revision: Option<Revision>,
}

#[allow(dead_code, reason = "sync.rs reads the listing and the glue reads pages through views, which keep quotes and reactions; these typed readers wait for catch-up (V11)")]
impl Created {
    pub fn decode(text: &str) -> Result<Created, Bad> {
        decode(text, TAG_CREATED, |v| {
            Some(Created { thread: Thread::read(&v.msg(1)?)?, revision: v.msg(2).as_ref().and_then(Revision::read) })
        })
    }

    /// The message we sent, as the server stored it.
    pub fn message(&self) -> Option<&Message> {
        self.thread.messages.first()
    }
}

/// A `mark_group_readstate` reply (tag `dfe.rs.mgrs`, LF V13b).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadMarked {
    /// 1.
    pub read: Option<ReadState>,
    /// 2: the account's revision after the mark.
    pub revision: Option<Revision>,
}

impl ReadMarked {
    pub fn decode(text: &str) -> Result<ReadMarked, Bad> {
        decode(text, TAG_READ_MARKED, |v| {
            Some(ReadMarked {
                read: v.msg(1).as_ref().map(ReadState::read),
                revision: v.msg(2).as_ref().and_then(Revision::read),
            })
        })
    }
}

/// The session id from a `chooseServer` reply, `["<gsessionid>", 1, null, TS, TS]` (LF V5).
pub fn chosen_server(text: &str) -> Option<String> {
    let reply = arrays::parse(text, arrays::CHUNK)?;
    self::text(&ArrayView(&reply), 1)
}

// ---------------------------------------------------------------------------------------------
// Requests (LF V3, V12, V13a, V13b, V16)

pub const PAGINATED_WORLD: &str = "paginated_world";
pub const LIST_TOPICS: &str = "list_topics";
pub const CREATE_TOPIC: &str = "create_topic";
pub const MARK_GROUP_READSTATE: &str = "mark_group_readstate";
pub const CATCH_UP_USER: &str = "catch_up_user";
pub const CATCH_UP_GROUP: &str = "catch_up_group";
/// The tag of both catch-up replies (live findings 2, V11).
pub const TAG_CAUGHT_UP: &str = "dfe.cu.cu";

/// Header field 2: the web client (LF V3; the spec's 2, iOS, is not what a browser sends).
const CLIENT_WEB: i64 = 3;

/// The capability sub-fields the web client sets, each to 2 ("full"), in the one 78-entry array
/// seen on every call of capture1 (LF V3). Sub-field 1 (enable all) is not set.
const CAPABILITIES_FULL: &[u32] = &[
    5, 6, 8, 9, 10, 11, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 32, 33, 36, 37, 38, 43, 44,
    45, 46, 48, 51, 53, 54, 55, 56, 58, 60, 61, 62, 63, 64, 65, 66, 67, 68, 69, 70, 72, 73, 75, 76, 78,
];

/// Header field 5, as the browser writes it: 78 entries, `null` where not set.
fn capabilities() -> Value {
    let mut levels = Body::new();
    for &f in CAPABILITIES_FULL {
        levels.int(f, 2);
    }
    levels.into_value()
}

/// Header field 1. The browser sends 0 on calls that only fetch, and a random 19-20 digit
/// number on calls that change something (LF V3), and so do we.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stamp {
    Zero,
    /// The number, chosen by the caller so a test can fix it.
    Random(u64),
}

/// The common header `[stamp, 3, 1, locale, capabilities]` (LF V3). Field 3 is 1, not the
/// spec's build number. `locale` is the account's (`session::Account::locale`), the same as the
/// `Accept-Language` the transport sends.
fn header(locale: &str, stamp: Stamp) -> impl FnOnce(&mut Body) + '_ {
    move |h| {
        match stamp {
            Stamp::Zero => h.int(1, 0),
            // 20 digits is above i64, so the id is written as text, not through `long`.
            Stamp::Random(id) => h.raw(1, Value::String(id.to_string())),
        }
        h.int(2, CLIENT_WEB);
        h.int(3, 1);
        h.str(4, locale);
        h.raw(5, capabilities());
    }
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    if getrandom::fill(&mut bytes).is_err() {
        // No randomness on this computer: the clock still gives ids that differ per call, which
        // is all a call stamp or a message id needs from us.
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = (nanos >> (8 * (i % 16))) as u8 ^ i as u8;
        }
    }
    bytes
}

/// A random call stamp of 19 or 20 digits, as the browser's are (LF V3).
fn random_stamp() -> u64 {
    const LOW: u64 = 1_000_000_000_000_000_000;
    LOW + u64::from_le_bytes(random_bytes()) % (u64::MAX - LOW)
}

/// A new message id: 11 characters of `[A-Za-z0-9_-]` (LF V16), sent as `create_topic` field 7.
/// The server makes it the message id and the thread id, and echoes it in message field 14.
pub fn new_message_id() -> String {
    use base64::Engine;
    let bytes: [u8; 9] = random_bytes();
    let mut id = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    id.truncate(11);
    id
}

/// `paginated_world` as the browser sends it when it refreshes the listing (live findings 3,
/// D1): the header at field 1, not 100; the four sections of its smaller refresh, each a page of
/// 30; the include flags `[4,2,5,6,7,3]` at field 4; field 9, and no field 10. The body holds
/// no account data, so it is the same for everyone. The reply's field 4 holds every conversation
/// of the account whatever the sections ask (D2).
///
/// `renew` sets field 9 to 1, as the browser does after it reconnects (live findings 2, V11; live
/// findings 3, D3): the reply then also holds a fresh registration (`dfe.cr.rr`) at field 10, so
/// a registration past its TTL is renewed without loading the page. The browser sent 9 = 1 with
/// its 33 sections; the same four sections are sent here (D3: "same section list as D1 will do").
///
/// The browser's first listing at page load sends 33 sections; the page itself carries a copy of
/// that reply (`boot::Boot::world`), so it is never asked for. This smaller form is the only other
/// one the browser was seen to send.
pub fn paginated_world(locale: &str, renew: bool) -> String {
    let mut body = Body::new();
    body.msg(1, header(locale, Stamp::Zero));
    body.list(2, refresh_sections());
    body.list(4, [4, 2, 5, 6, 7, 3].map(Value::from));
    body.int(9, i64::from(renew));
    body.finish()
}

/// The page sizes of `catch_up_user` (fields 2 and 3) and `catch_up_group` (3 and 4), as the
/// browser sends them (live findings 2, V11).
pub const CATCH_UP_USER_PAGE: i64 = 2000;
pub const CATCH_UP_GROUP_PAGE: i64 = 500;

/// `catch_up_user` (live findings 2, V11): the user's events between two account revisions. 1 =
/// `[from, to]` in µs as numbers (from = the newest account revision held, to = `paginated_world`
/// field 3), 2 and 3 = 2000, 4 = `[8]` (meaning not known, copied), 100 the header with no stamp
/// id. It names no conversation.
pub fn catch_up_user(locale: &str, from: i64, to: i64) -> String {
    let mut body = Body::new();
    body.msg(1, |range| {
        range.long(1, from);
        range.long(2, to);
    });
    body.int(2, CATCH_UP_USER_PAGE);
    body.int(3, CATCH_UP_USER_PAGE);
    body.list(4, [Value::from(8)]);
    body.msg(100, header(locale, Stamp::Zero));
    body.finish()
}

/// `catch_up_group` (live findings 2, V11): one conversation's events between two of its
/// revisions. 1 = the conversation, 2 = `[from, to]` in µs (from = the newest revision held for
/// it, to = its listing entry's field 3), 3 and 4 = 500, 5 = `[1, 78]` (copied), 100 the header.
pub fn catch_up_group(locale: &str, conversation: &ConversationRef, from: i64, to: i64) -> String {
    let mut body = Body::new();
    body.msg(1, |c| conversation.write(c));
    body.msg(2, |range| {
        range.long(1, from);
        range.long(2, to);
    });
    body.int(3, CATCH_UP_GROUP_PAGE);
    body.int(4, CATCH_UP_GROUP_PAGE);
    body.list(5, [Value::from(1), Value::from(78)]);
    body.msg(100, header(locale, Stamp::Zero));
    body.finish()
}

/// The four sections of the browser's listing refresh (live findings 3, D1, sections 29-32 of
/// its page load). Each: 1 = 30, 4 a filter, 9, 10, 11 = `[1]`, 15 = `[1]`. What the filters and
/// fields 9 and 10 mean is not known; they are copied as seen.
fn refresh_sections() -> Vec<Value> {
    let filters: [Box<dyn Fn(&mut Body)>; 4] = [
        Box::new(|f: &mut Body| {
            f.int(12, 1);
            f.list(16, [Value::Array(vec![Value::from(3)])]);
        }),
        Box::new(|f: &mut Body| {
            f.int(7, 4);
            f.int(12, 1);
            f.list(15, [Value::Array(vec![Value::from(5)])]);
            f.list(16, [Value::Array(vec![Value::from(3)])]);
        }),
        Box::new(|f: &mut Body| f.int(17, 1)),
        Box::new(|f: &mut Body| f.int(17, 1)),
    ];
    filters
        .iter()
        .enumerate()
        .map(|(n, filter)| {
            let mut section = Body::new();
            section.int(1, 30);
            section.msg(4, |f| filter(f));
            // `[null,[[1]],null,1]` on the first and third, `[1,[[1],[2]],null,1]` on the others.
            section.raw(9, if n % 2 == 1 { serde_json::json!([1, [[1], [2]], null, 1]) } else { serde_json::json!([null, [[1]], null, 1]) });
            section.raw(10, serde_json::json!([[1, 1], [1]]));
            section.list(11, [Value::from(1)]);
            section.list(15, [Value::from(1)]);
            section.into_value()
        })
        .collect()
}

/// What to ask `list_topics` for: the newest page of one conversation, or, with `before`, the
/// page older than a thread (live findings V13a, live findings 3 C1-C5).
#[derive(Debug, Clone, Copy)]
pub struct TopicsQuery<'a> {
    pub conversation: &'a ConversationRef,
    /// Field 4.5, µs, on the opening call: in every captured call it was the conversation's read
    /// time, listing entry field 4.2 (`ReadState::last_read`). `None` leaves field 4 out.
    pub anchor: Option<i64>,
    /// Field 9, µs: the newest account revision held (the listing's `World::account_rev`, or a
    /// newer one from the channel).
    pub account_rev: Option<i64>,
    /// Field 10, µs: the conversation's revision (listing entry field 2.1).
    pub conversation_revision: Option<i64>,
    /// Field 4.1, µs: a scroll-up page of the threads older than this thread ordering time. The reply
    /// is then newest first, and `anchor` is not sent.
    pub before: Option<i64>,
}

/// The page size of a scroll-up page (live findings 3, C5).
pub const OLDER_PAGE: i64 = 30;

/// `list_topics` as the browser sends it (LF V13a, live findings 3 C1-C5): page size 40 for a DM
/// and 32 for a space (30 for an older page), include flags `[3,4]` or `[3,1,4]`, 6 = 1000,
/// 7 = 20, and 11 = 2 on every call. Fields 1 and 3 are not sent. Times are JSON numbers.
pub fn list_topics(locale: &str, query: &TopicsQuery) -> String {
    let dm = query.conversation.is_direct();
    let mut body = Body::new();
    match query.before {
        Some(before) => {
            body.int(2, OLDER_PAGE);
            body.msg(4, |range| range.long(1, before));
        }
        None => {
            body.int(2, if dm { 40 } else { 32 });
            if let Some(anchor) = query.anchor {
                body.msg(4, |range| range.msg(5, |time| time.long(1, anchor)));
            }
        }
    }
    let flags: &[i64] = if dm { &[3, 4] } else { &[3, 1, 4] };
    body.list(5, flags.iter().map(|&f| Value::from(f)));
    body.int(6, 1000);
    body.int(7, 20);
    body.msg(8, |c| query.conversation.write(c));
    if let Some(at) = query.account_rev {
        body.msg(9, |r| r.long(1, at));
    }
    if let Some(at) = query.conversation_revision {
        body.msg(10, |r| r.long(1, at));
    }
    body.int(11, 2);
    body.msg(100, header(locale, Stamp::Zero));
    body.finish()
}

/// `create_topic` for a plain text message (LF V16): 2 text, 5 conversation, 6 `[1]` (kept
/// permanently), 7 our id (`new_message_id`), 8 true, 9 `[1]` (annotations authoritative), and
/// a header with a call stamp. Field 4, the old client id, is not sent: the browser does not.
pub fn create_topic(locale: &str, conversation: &ConversationRef, id: &str, text: &str) -> String {
    create_topic_stamped(locale, conversation, id, text, random_stamp())
}

fn create_topic_stamped(locale: &str, conversation: &ConversationRef, id: &str, text: &str, stamp: u64) -> String {
    let mut body = Body::new();
    body.str(2, text);
    body.msg(5, |c| conversation.write(c));
    body.msg(6, |retention| retention.int(1, 1));
    body.str(7, id);
    body.bool(8, true);
    body.msg(9, |options| options.bool(1, true));
    body.msg(100, header(locale, Stamp::Random(stamp)));
    body.finish()
}

/// `mark_group_readstate` (LF V13b): 1 conversation, 2 the time read up to in µs, and a header
/// with a call stamp.
pub fn mark_group_readstate(locale: &str, conversation: &ConversationRef, micros: i64) -> String {
    mark_group_readstate_stamped(locale, conversation, micros, random_stamp())
}

fn mark_group_readstate_stamped(locale: &str, conversation: &ConversationRef, micros: i64, stamp: u64) -> String {
    let mut body = Body::new();
    body.msg(1, |c| conversation.write(c));
    body.long(2, micros);
    body.msg(100, header(locale, Stamp::Random(stamp)));
    body.finish()
}

// ---------------------------------------------------------------------------------------------
// Events (spec §8.2-§8.4; LF V22)

/// What an event is about.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum EventKind {
    /// A kind the adapter does not use. It is skipped.
    #[default]
    Other,
    /// 3: the user read the conversation, here or on another device (payload 3).
    Opened { conversation: Option<ConversationRef>, at: Option<i64> },
    /// 6: a new message (payload 6, its message at 1).
    NewMessage(Message),
    /// 7: a message changed (payload 6). Spec only, not yet captured. Reactions also change a
    /// message; that is the converter's to tell apart.
    Edited(Message),
    /// 8: a message was deleted (payload 18, its ref at 1). Spec only, not yet captured.
    Deleted(MessageRef),
    /// 83: the conversation's read state changed (payload 65; seen in LF V22).
    ReadUpdated {
        conversation: Option<ConversationRef>,
        /// 65.2, µs.
        last_message: Option<i64>,
        /// 65.3, µs.
        last_read: Option<i64>,
        /// 65.4, µs.
        marked_unread_at: Option<i64>,
    },
}

pub const KIND_OPENED: i64 = 3;
pub const KIND_NEW_MESSAGE: i64 = 6;
/// Spec only, not yet captured.
pub const KIND_EDITED: i64 = 7;
/// Spec only, not yet captured, as is its payload at 18.
pub const KIND_DELETED: i64 = 8;
pub const KIND_READ_UPDATED: i64 = 83;

/// One event from the live channel or from a catch-up: one payload of an envelope, with the
/// envelope's shared fields.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Event {
    /// Envelope field 1, else the conversation the payload names. `None` on user-level events.
    pub conversation: Option<ConversationRef>,
    /// Envelope field 5: who acted, or whom it is about.
    pub user: Option<UserRef>,
    /// Envelope field 6.
    pub account_rev: Option<Revision>,
    /// Envelope field 7.
    pub conversation_revision: Option<Revision>,
    /// The kind number as sent, for kinds `kind` does not name.
    pub code: i64,
    pub kind: EventKind,
}

/// The most payloads read off one envelope. The capture showed one or a few (LF V22); this bounds
/// a broken envelope.
const MAX_PAYLOADS: usize = 64;

impl Event {
    /// Splits an envelope into one event per payload: field 4 (kind at envelope field 3) if set,
    /// then each entry of field 8 (kind at its field 12). LF V22 saw payloads only in field 8;
    /// field 4 is read too, as the spec has it.
    pub fn split<'a, S: Source<'a>>(envelope: &S) -> Vec<Event> {
        let conversation = envelope.msg(1).as_ref().and_then(ConversationRef::read);
        let user = envelope.msg(5).as_ref().and_then(UserRef::read);
        let account_rev = envelope.msg(6).as_ref().and_then(Revision::read);
        let conversation_revision = envelope.msg(7).as_ref().and_then(Revision::read);
        let first = envelope.msg(4).map(|p| (envelope.int(3).or_else(|| p.int(12)), p));
        let rest = envelope.msgs(8).into_iter().map(|p| (p.int(12), p));
        first
            .into_iter()
            .chain(rest)
            .take(MAX_PAYLOADS)
            .map(|(code, payload)| {
                let code = code.unwrap_or(0);
                let kind = EventKind::read(code, &payload);
                Event {
                    conversation: conversation.clone().or_else(|| kind.conversation().cloned()),
                    user: user.clone(),
                    account_rev,
                    conversation_revision,
                    code,
                    kind,
                }
            })
            .collect()
    }
}

impl EventKind {
    fn read<'a, S: Source<'a>>(code: i64, payload: &S) -> EventKind {
        let found = match code {
            KIND_OPENED => payload.msg(3).map(|p| EventKind::Opened {
                conversation: p.msg(1).as_ref().and_then(ConversationRef::read),
                at: time(&p, 2),
            }),
            KIND_NEW_MESSAGE => payload.msg(6).and_then(|p| p.msg(1)).as_ref().and_then(Message::read).map(EventKind::NewMessage),
            KIND_EDITED => payload.msg(6).and_then(|p| p.msg(1)).as_ref().and_then(Message::read).map(EventKind::Edited),
            KIND_DELETED => payload.msg(18).and_then(|p| p.msg(1)).as_ref().and_then(MessageRef::read).map(EventKind::Deleted),
            KIND_READ_UPDATED => payload.msg(65).map(|p| EventKind::ReadUpdated {
                conversation: p.msg(1).as_ref().and_then(ConversationRef::read),
                last_message: time(&p, 2),
                last_read: time(&p, 3),
                marked_unread_at: time(&p, 4),
            }),
            _ => None,
        };
        found.unwrap_or_default()
    }

    /// The conversation the payload itself names, if any.
    fn conversation(&self) -> Option<&ConversationRef> {
        match self {
            EventKind::Opened { conversation, .. } | EventKind::ReadUpdated { conversation, .. } => conversation.as_ref(),
            EventKind::NewMessage(m) | EventKind::Edited(m) => Some(&m.id.thread.conversation),
            EventKind::Deleted(r) => Some(&r.thread.conversation),
            EventKind::Other => None,
        }
    }
}

/// The events in one channel event's base64 text (LF V8): the envelope's bytes, split. Text that
/// is not a readable envelope gives no events.
#[allow(dead_code, reason = "sync.rs reads the listing and the glue reads pages through views, which keep quotes and reactions; these typed readers wait for catch-up (V11)")]
pub fn events(base64: &str) -> Vec<Event> {
    match wire::from_base64(base64) {
        Some(bytes) => Event::split(&WireView(&bytes)),
        None => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Every id, name, text and time below is invented, in the shapes of the live findings.
    const SPACE: &str = "AAAAfake01";
    const DM: &str = "BBBBfake02";
    const ME: &str = "100000000000000000001";
    const ADA: &str = "100000000000000000002";
    const T0: i64 = 1_762_800_000_000_000;

    fn space() -> ConversationRef {
        ConversationRef::Space(SPACE.to_owned())
    }

    fn view(text: &str) -> Value {
        arrays::parse(text, arrays::REPLY).unwrap()
    }

    /// A message as positional JSON, as `list_topics` and `create_topic` replies carry it.
    fn message_json(id: &str, text: &str) -> Value {
        json!([
            [[null, null, null, [null, id, [[SPACE]]]], id],
            [[ADA, 0], "Ada Example"],
            T0.to_string(),
            (T0 + 5).to_string(),
            null, null, null, null, null,
            text,
            [[6, 0, 4, null, [[ADA], 3, null, "Ada Example"]], [8, 5, 2, null, null, null, null, [1]],
             [1, 8, 3, null, null, null, [null, null, null, null, null, null, [null, null, "https://example.invalid/x"]]]],
            null,
            (T0 + 1).to_string(),
            id,
            null, null, null, null, null, null, null, null, null, null, null, null, null,
            1
        ])
    }

    /// The same message in binary protobuf, as a channel event carries it.
    fn message_wire(w: &mut wire::Writer, id: &str, text: &str) {
        w.message(1, |r| {
            r.message(1, |parent| {
                parent.message(4, |thread| {
                    thread.string(2, id);
                    thread.message(3, |c| c.message(1, |s| s.string(1, SPACE)));
                })
            });
            r.string(2, id);
        });
        w.message(2, |author| {
            author.message(1, |u| {
                u.string(1, ADA);
                u.varint(2, 0);
            });
            author.string(2, "Ada Example");
        });
        w.int64(3, T0);
        w.int64(4, T0 + 5);
        w.string(10, text);
        w.message(11, |a| {
            a.varint(1, 6);
            a.varint(2, 0);
            a.varint(3, 4);
            a.message(5, |m| {
                m.message(1, |u| u.string(1, ADA));
                m.varint(2, 3);
                m.string(4, "Ada Example");
            });
        });
        w.message(11, |a| {
            a.varint(1, 8);
            a.varint(2, 5);
            a.varint(3, 2);
            a.message(8, |f| f.varint(1, 1));
        });
        w.message(11, |a| {
            a.varint(1, 1);
            a.varint(2, 8);
            a.varint(3, 3);
            a.message(7, |link| link.message(7, |u| u.string(3, "https://example.invalid/x")));
        });
        w.int64(13, T0 + 1);
        w.string(14, id);
        w.varint(28, 1);
    }

    #[test]
    fn the_array_view_reads_numbers_strings_messages_and_flags() {
        let v = json!(["dfe.x", 7, "1762800000000000", "text", [["AAAAfake01"]], [[1], null, [2], 3], 1, false, 12]);
        let s = ArrayView(&v);
        assert_eq!(s.int(1), Some(7));
        assert_eq!(s.int(2), Some(T0));
        assert_eq!(s.str(3).as_deref(), Some("text"));
        assert_eq!(s.str(1).as_deref(), Some("7"));
        assert_eq!(s.str(5), None);
        assert_eq!(s.msg(4).and_then(|m| m.msg(1)).and_then(|m| m.str(1)).as_deref(), Some(SPACE));
        assert!(s.msg(3).is_none());
        assert_eq!(s.msgs(5).len(), 2);
        assert!(s.flag(6));
        assert!(!s.flag(7));
        assert!(!s.flag(8));
        assert!(!s.flag(99));
        assert!(s.msgs(1).is_empty());
    }

    #[test]
    fn the_wire_view_reads_the_same_kinds() {
        let mut w = wire::Writer::new();
        w.varint(1, 7);
        w.int64(2, T0);
        w.string(3, "text");
        w.message(4, |m| m.message(1, |s| s.string(1, SPACE)));
        w.message(5, |m| m.varint(1, 1));
        w.message(5, |m| m.varint(1, 2));
        w.bool(6, true);
        w.bool(7, false);
        w.bytes(8, b"bad \xff utf-8");
        let bytes = w.finish();
        let s = WireView(&bytes);
        assert_eq!(s.int(1), Some(7));
        assert_eq!(s.int(2), Some(T0));
        assert_eq!(s.str(3).as_deref(), Some("text"));
        assert_eq!(s.str(1).as_deref(), Some("7"));
        assert_eq!(s.msg(4).and_then(|m| m.msg(1)).and_then(|m| m.str(1)).as_deref(), Some(SPACE));
        assert_eq!(s.msgs(5).iter().map(|m| m.int(1)).collect::<Vec<_>>(), [Some(1), Some(2)]);
        assert!(s.flag(6));
        assert!(!s.flag(7));
        assert_eq!(s.str(8).as_deref(), Some("bad \u{fffd} utf-8"));
        assert!(s.msgs(9).is_empty());
    }

    #[test]
    fn one_message_decodes_the_same_from_both_forms() {
        let array = message_json("AAAAfake0aa", "hey **bold** link");
        let from_array = Message::read(&ArrayView(&array)).unwrap();
        let mut w = wire::Writer::new();
        message_wire(&mut w, "AAAAfake0aa", "hey **bold** link");
        let bytes = w.finish();
        let from_wire = Message::read(&WireView(&bytes)).unwrap();
        assert_eq!(from_array, from_wire);

        let m = from_array;
        assert_eq!(m.id.id, "AAAAfake0aa");
        assert_eq!(m.id.thread.id, "AAAAfake0aa");
        assert_eq!(m.id.thread.conversation, space());
        assert_eq!(m.author, Some(UserRef { id: ADA.to_owned(), bot: false }));
        assert_eq!(m.author_name.as_deref(), Some("Ada Example"));
        assert_eq!((m.created, m.updated, m.ordered_at), (Some(T0), Some(T0 + 5), Some(T0 + 1)));
        assert_eq!(m.text, "hey **bold** link");
        assert_eq!(m.client_id.as_deref(), Some("AAAAfake0aa"));
        assert!(!m.system);
        assert_eq!(m.edited, None);
        assert_eq!(m.annotations.len(), 3);
        let mention = &m.annotations[0];
        assert_eq!((mention.kind, mention.start, mention.length), (ANNOTATION_MENTION, 0, 4));
        let who = mention.mention.as_ref().unwrap();
        assert_eq!(who.user.as_ref().map(|u| u.id.as_str()), Some(ADA));
        assert_eq!((who.kind, who.name.as_deref()), (Some(3), Some("Ada Example")));
        assert_eq!((m.annotations[1].kind, m.annotations[1].format), (ANNOTATION_FORMAT, Some(1)));
        assert_eq!(m.annotations[2].url.as_deref(), Some("https://example.invalid/x"));
    }

    #[test]
    fn a_line_from_chat_itself_is_marked() {
        let mut array = message_json("AAAAfake0ab", "Ada Example joined");
        array.as_array_mut().unwrap()[27] = json!(2);
        assert!(Message::read(&ArrayView(&array)).unwrap().system);
    }

    #[test]
    fn conversation_refs_read_and_write_both_kinds() {
        let s = view(r#"[["AAAAfake01"]]"#);
        assert_eq!(ConversationRef::read(&ArrayView(&s)), Some(space()));
        let d = view(r#"[null,null,["BBBBfake02"]]"#);
        let dm = ConversationRef::read(&ArrayView(&d)).unwrap();
        assert_eq!(dm, ConversationRef::Dm(DM.to_owned()));
        assert!(dm.is_direct());
        assert_eq!(dm.id(), DM);
        for c in [space(), dm] {
            let mut b = Body::new();
            c.write(&mut b);
            let text = b.finish();
            assert_eq!(ConversationRef::read(&ArrayView(&view(&text))), Some(c));
        }
        // An empty id is no conversation.
        assert_eq!(ConversationRef::read(&ArrayView(&view(r#"[[""]]"#))), None);
        assert_eq!(ConversationRef::read(&ArrayView(&view("[]"))), None);
    }

    /// Splits a request body back into its fields, to check them by number.
    fn fields(text: &str) -> Value {
        view(text)
    }

    fn assert_header(header: &Value, write: bool) {
        let stamp = arrays::field(header, 1).unwrap();
        if write {
            let digits = stamp.as_str().unwrap();
            assert!((19..=20).contains(&digits.len()), "{digits}");
            assert!(digits.bytes().all(|b| b.is_ascii_digit()), "{digits}");
        } else {
            assert_eq!(stamp, &json!(0));
        }
        assert_eq!(arrays::field(header, 2), Some(&json!(3)));
        assert_eq!(arrays::field(header, 3), Some(&json!(1)));
        assert_eq!(arrays::field(header, 4), Some(&json!("en")));
        let caps = arrays::field(header, 5).unwrap().as_array().unwrap();
        assert_eq!(caps.len(), 78);
        let set: Vec<u32> = (1..=78).filter(|&f| caps[f as usize - 1] == json!(2)).collect();
        assert_eq!(set, CAPABILITIES_FULL);
        assert!(caps.iter().all(|v| v.is_null() || *v == json!(2)));
        assert_eq!(header.as_array().unwrap().len(), 5);
    }

    #[test]
    fn list_topics_is_written_as_the_browser_writes_it() {
        let c = space();
        let query = TopicsQuery { conversation: &c, anchor: Some(T0 - 9), account_rev: Some(T0 - 1), conversation_revision: Some(T0 - 2), before: None };
        let body = fields(&list_topics("en", &query));
        let f = |n| arrays::field(&body, n).cloned();
        assert_eq!(f(1), None);
        assert_eq!(f(2), Some(json!(32)));
        assert_eq!(f(3), None);
        assert_eq!(f(4), Some(json!([null, null, null, null, [T0 - 9]])));
        assert_eq!(f(5), Some(json!([3, 1, 4])));
        assert_eq!(f(6), Some(json!(1000)));
        assert_eq!(f(7), Some(json!(20)));
        assert_eq!(f(8), Some(json!([[SPACE]])));
        assert_eq!(f(9), Some(json!([T0 - 1])));
        assert_eq!(f(10), Some(json!([T0 - 2])));
        assert_eq!(f(11), Some(json!(2)));
        assert_header(&f(100).unwrap(), false);

        let d = ConversationRef::Dm(DM.to_owned());
        let query = TopicsQuery { conversation: &d, anchor: None, account_rev: None, conversation_revision: None, before: None };
        let body = fields(&list_topics("en", &query));
        assert_eq!(arrays::field(&body, 2), Some(&json!(40)));
        assert_eq!(arrays::field(&body, 4), None);
        assert_eq!(arrays::field(&body, 5), Some(&json!([3, 4])));
        assert_eq!(arrays::field(&body, 8), Some(&json!([null, null, [DM]])));
        assert_eq!(arrays::field(&body, 9), None);
        assert_eq!(arrays::field(&body, 11), Some(&json!(2)));

        // A scroll-up page: 30 threads older than a ordering time at 4.1, no 4.5 (live findings 3, C5).
        let query = TopicsQuery { before: Some(T0 - 5), anchor: Some(T0 - 9), ..query };
        let body = fields(&list_topics("en", &query));
        assert_eq!(arrays::field(&body, 2), Some(&json!(30)));
        assert_eq!(arrays::field(&body, 4), Some(&json!([T0 - 5])));
        assert_eq!(arrays::field(&body, 11), Some(&json!(2)));
    }

    #[test]
    fn create_topic_carries_our_id_in_field_7_and_no_field_4() {
        let id = new_message_id();
        let body = fields(&create_topic("en", &space(), &id, "Hello from Fernhill Collective"));
        let f = |n| arrays::field(&body, n).cloned();
        assert_eq!(f(1), None);
        assert_eq!(f(2), Some(json!("Hello from Fernhill Collective")));
        assert_eq!(f(3), None);
        assert_eq!(f(4), None);
        assert_eq!(f(5), Some(json!([[SPACE]])));
        assert_eq!(f(6), Some(json!([1])));
        assert_eq!(f(7), Some(json!(id)));
        assert_eq!(f(8), Some(json!(1)));
        assert_eq!(f(9), Some(json!([1])));
        assert_header(&f(100).unwrap(), true);
    }

    #[test]
    fn mark_group_readstate_names_the_conversation_and_the_time() {
        let body = fields(&mark_group_readstate("en", &space(), T0));
        assert_eq!(arrays::field(&body, 1), Some(&json!([[SPACE]])));
        assert_eq!(arrays::field(&body, 2), Some(&json!(T0)));
        assert_header(arrays::field(&body, 100).unwrap(), true);
    }

    #[test]
    fn paginated_world_puts_the_header_at_field_1_and_sends_the_browsers_four_sections() {
        let body = fields(&paginated_world("en", false));
        assert_header(arrays::field(&body, 1).unwrap(), false);
        let sections = arrays::field(&body, 2).unwrap().as_array().unwrap();
        assert_eq!(sections.len(), 4);
        for section in sections {
            assert_eq!(arrays::field(section, 1), Some(&json!(30)));
            assert!(arrays::field(section, 4).is_some());
            assert_eq!(arrays::field(section, 11), Some(&json!([1])));
            assert_eq!(arrays::field(section, 15), Some(&json!([1])));
        }
        assert_eq!(arrays::field(&body, 4), Some(&json!([4, 2, 5, 6, 7, 3])));
        assert_eq!(arrays::field(&body, 9), Some(&json!(0)));
        assert_eq!(arrays::field(&body, 10), None);
        assert_eq!(arrays::field(&body, 100), None);
        // Renewing differs only in field 9 (live findings 2, V11).
        let renew = fields(&paginated_world("en", true));
        assert_eq!(arrays::field(&renew, 9), Some(&json!(1)));
        assert_eq!(arrays::field(&renew, 2), arrays::field(&body, 2));
    }

    #[test]
    fn stamps_and_message_ids_have_the_captured_shapes() {
        for _ in 0..200 {
            let t = random_stamp().to_string();
            assert!((19..=20).contains(&t.len()), "{t}");
            let id = new_message_id();
            assert_eq!(id.len(), 11);
            assert!(id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'), "{id}");
        }
        assert_ne!(new_message_id(), new_message_id());
    }

    /// A listing in the shape of LF V12: tagged sections with no items, the account revision at 3,
    /// every conversation at 4. Read state fields per spec §6.2.
    fn world_json() -> Value {
        let read = |unread: i64, hidden: Option<&str>, membership: i64| {
            json!([null, (T0 - 50).to_string(), null, unread, 1, null, null, null, hidden, null, null, null, null, null, null, membership])
        };
        json!(["dfe.w.pw",
            [["dfe.w.ws", null, null, null, [1, 1, 2], null, "tokenfake01"], ["dfe.w.ws", null, null, null, [3]]],
            "ctokfake0001",
            [(T0 - 3).to_string()],
            [
                [[[SPACE]], [(T0 - 4).to_string()], T0.to_string(), read(2, None, 2),
                 null, null, null, null, null, null, null, null, null, null, null, null, null, null, null, null, null, null, null, null, null, null, null, null, null, null, null, null, null, null, null, null,
                 ["Fernhill Collective"]],
                [[null, null, [DM]], null, (T0 - 9).to_string(), read(0, None, 2),
                 null, [[[ME], [ADA]]]],
                [[["CCCCfake03"]], null, null, read(0, Some("1762700000000000"), 2), "Hidden Room"],
                [[["DDDDfake04"]], null, null, read(0, None, 1), "Elsewhere Room"],
                [null, null, null, read(0, None, 2), "No ref"]
            ]
        ])
    }

    #[test]
    fn a_listing_reads_from_a_reply_and_from_the_bootstrap_copy() {
        let world = world_json();
        let reply = format!(")]}}'\n[{world}]");
        let from_reply = World::decode(&reply).unwrap();
        let from_inline = World::inline(&world.to_string()).unwrap();
        assert_eq!(from_reply, from_inline);

        let w = from_reply;
        assert_eq!(w.account_rev, Some(Revision { at: T0 - 3, previous: None }));
        assert_eq!(w.sections.len(), 2);
        assert_eq!(w.sections[0].filter, Some(json!([1, 1, 2])));
        assert_eq!(w.sections[0].continue_from.as_deref(), Some("tokenfake01"));
        assert_eq!(w.sections[1].continue_from, None);
        // The entry with no conversation is dropped.
        assert_eq!(w.entries.len(), 4);
        let room = &w.entries[0];
        assert_eq!(room.conversation, space());
        assert_eq!(room.name.as_deref(), Some("Fernhill Collective"));
        assert_eq!(room.revision, Some(Revision { at: T0 - 4, previous: None }));
        assert_eq!(room.ordered_at, Some(T0));
        assert_eq!(room.read.unread, 2);
        assert_eq!(room.read.last_read, Some(T0 - 50));
        assert!(room.read.starred);
        assert!(room.read.shown());
        let dm = &w.entries[1];
        assert_eq!(dm.conversation, ConversationRef::Dm(DM.to_owned()));
        assert_eq!(dm.direct_with.iter().map(|u| u.id.as_str()).collect::<Vec<_>>(), [ME, ADA]);
        assert_eq!(dm.name, None);
        assert!(!w.entries[2].read.shown(), "hidden");
        assert!(!w.entries[3].read.shown(), "16 is a value other than 2");
    }

    #[test]
    fn a_listing_of_another_kind_or_with_an_error_is_refused() {
        assert_eq!(World::decode(")]}'\n[[\"dfe.t.lt\",[]]]"), Err(Bad::Tag("dfe.t.lt".to_owned())));
        assert_eq!(World::inline("[\"dfe.t.lt\"]"), Err(Bad::Tag("dfe.t.lt".to_owned())));
        assert_eq!(World::inline("not json"), Err(Bad::Shape(TAG_WORLD)));
        let fault = World::decode(")]}'\n[[\"er\",null,null,null,null,403,null,null,null,7]]").unwrap_err();
        assert_eq!(fault, Bad::Fault(Fault { status: Some(403), code: Some(7) }));
        assert_eq!(
            CallError::from(fault),
            CallError::Refused(403, "Google Chat refused this (status 403, code 7).".to_owned())
        );
        assert!(matches!(CallError::from(Bad::Tag("dfe.x".into())), CallError::Refused(0, _)));
        // A listing with no tag still reads: the tag is checked only when present.
        assert!(World::inline("[[],null,[\"1\"]]").is_ok());
    }

    #[test]
    fn list_topics_keeps_threads_oldest_first() {
        let thread = |id: &str, at: i64| {
            json!([[id, null, null], at.to_string(), null, null, null, null, [message_json(id, id)], null, null, null, null, 0, null, null, at.to_string()])
        };
        let mut first = thread("AAAAfake0a1", T0 - 20);
        // A thread ref in the shape spec §6.3 gives: 2 thread id, 3 conversation.
        first[0] = json!([null, "AAAAfake0a1", [[SPACE]]]);
        let second = thread("AAAAfake0a2", T0 - 10);
        let reply = json!([["dfe.t.lt", [first, second], null, [T0.to_string()], 1, true, []]]);
        let topics = Topics::decode(&format!(")]}}'\n{reply}")).unwrap();
        assert!(topics.contains_oldest);
        assert!(topics.contains_newest);
        assert_eq!(topics.conversation_revision, Some(Revision { at: T0, previous: None }));
        let ids: Vec<&str> = topics.threads.iter().map(|t| t.messages[0].id.id.as_str()).collect();
        assert_eq!(ids, ["AAAAfake0a1", "AAAAfake0a2"]);
        // The second thread's ref did not read, so it is the head message's thread.
        assert_eq!(topics.threads[1].thread.id, "AAAAfake0a2");
        assert_eq!(topics.threads[0].thread.conversation, space());
        assert_eq!(topics.threads[0].created, Some(T0 - 20));
        assert_eq!(topics.threads[0].ordered_at, Some(T0 - 20));
    }

    #[test]
    fn create_topic_answers_with_the_stored_message_and_both_revision_stamps() {
        let id = "AAAAfake0b1";
        let reply = json!([["dfe.t.ct",
            [[null, id, [[SPACE]]], T0.to_string(), null, null, null, null, [message_json(id, "Hi")], null, null, null, null, null, [1], null, T0.to_string()],
            [T0.to_string(), (T0 - 100).to_string()]
        ]]);
        let created = Created::decode(&format!(")]}}'\n{reply}")).unwrap();
        assert_eq!(created.revision, Some(Revision { at: T0, previous: Some(T0 - 100) }));
        assert_eq!(created.thread.thread.id, id);
        let m = created.message().unwrap();
        assert_eq!((m.id.id.as_str(), m.client_id.as_deref(), m.text.as_str()), (id, Some(id), "Hi"));
        assert_eq!(Created::decode(")]}'\n[[\"dfe.t.ct\"]]"), Err(Bad::Shape(TAG_CREATED)));
    }

    #[test]
    fn mark_group_readstate_answers_with_the_read_state() {
        let reply = format!(")]}}'\n[[\"dfe.rs.mgrs\",[null,\"{T0}\",null,0],[\"{}\",\"{}\"]]]", T0 + 1, T0 - 1);
        let marked = ReadMarked::decode(&reply).unwrap();
        assert_eq!(marked.read.unwrap().last_read, Some(T0));
        assert_eq!(marked.revision, Some(Revision { at: T0 + 1, previous: Some(T0 - 1) }));
        let bare = ReadMarked::decode(")]}'\n[[\"dfe.rs.mgrs\"]]").unwrap();
        assert_eq!(bare, ReadMarked { read: None, revision: None });
    }

    #[test]
    fn choose_server_gives_the_session_name() {
        let reply = format!("[\"gsessfake01\",1,null,\"{T0}\",\"{T0}\"]");
        assert_eq!(chosen_server(&reply).as_deref(), Some("gsessfake01"));
        assert_eq!(chosen_server("[null,1]"), None);
        assert_eq!(chosen_server("nope"), None);
    }

    /// An envelope in the shape of LF V22: fields 1, 5, 6, 7, 8 (several payloads, kind at 12),
    /// 9 and 11, and no 3 or 4.
    fn envelope() -> Vec<u8> {
        let mut w = wire::Writer::new();
        w.message(1, |c| c.message(1, |s| s.string(1, SPACE)));
        w.message(5, |u| u.string(1, ADA));
        w.message(6, |r| r.int64(1, T0 - 1));
        w.message(7, |r| {
            r.int64(1, T0);
            r.int64(2, T0 - 2);
        });
        w.message(8, |p| {
            p.message(6, |posted| {
                posted.message(1, |m| message_wire(m, "AAAAfake0c1", "new here"));
                posted.int64(4, T0);
            });
            p.varint(12, 6);
        });
        w.message(8, |p| {
            p.varint(12, 83);
            p.message(65, |r| {
                r.message(1, |c| c.message(1, |s| s.string(1, SPACE)));
                r.int64(2, T0);
                r.int64(3, T0 - 7);
            });
        });
        w.message(8, |p| p.varint(12, 76));
        w.message(8, |p| {
            p.varint(12, 8);
            p.message(18, |d| {
                d.message(1, |r| {
                    r.message(1, |parent| {
                        parent.message(4, |t| {
                            t.string(2, "AAAAfake0c0");
                            t.message(3, |c| c.message(1, |s| s.string(1, SPACE)));
                        })
                    });
                    r.string(2, "AAAAfake0c0");
                })
            });
        });
        w.message(9, |debug| debug.varint(1, 5));
        w.message(11, |debug| debug.varint(1, 5));
        w.finish()
    }

    #[test]
    fn an_envelope_splits_into_one_event_per_payload_in_field_8() {
        let bytes = envelope();
        let events = Event::split(&WireView(&bytes));
        assert_eq!(events.iter().map(|e| e.code).collect::<Vec<_>>(), [6, 83, 76, 8]);
        for e in &events {
            assert_eq!(e.conversation, Some(space()));
            assert_eq!(e.user.as_ref().map(|u| u.id.as_str()), Some(ADA));
            assert_eq!(e.account_rev, Some(Revision { at: T0 - 1, previous: None }));
            assert_eq!(e.conversation_revision, Some(Revision { at: T0, previous: Some(T0 - 2) }));
        }
        let EventKind::NewMessage(m) = &events[0].kind else { panic!("{:?}", events[0].kind) };
        assert_eq!((m.id.id.as_str(), m.text.as_str()), ("AAAAfake0c1", "new here"));
        assert_eq!(
            events[1].kind,
            EventKind::ReadUpdated { conversation: Some(space()), last_message: Some(T0), last_read: Some(T0 - 7), marked_unread_at: None }
        );
        assert_eq!(events[2].kind, EventKind::Other);
        let EventKind::Deleted(r) = &events[3].kind else { panic!("{:?}", events[3].kind) };
        assert_eq!(r.id, "AAAAfake0c0");
    }

    #[test]
    fn an_envelope_arrives_as_base64() {
        use base64::Engine;
        let text = base64::engine::general_purpose::STANDARD.encode(envelope());
        assert_eq!(events(&text).len(), 4);
        assert!(events("!!not base64!!").is_empty());
    }

    #[test]
    fn field_4_is_read_as_the_first_payload_with_its_kind_at_field_3() {
        // Spec §8.2: a first payload at 4 whose kind is envelope field 3. Not seen in LF V22, so
        // read only in case it comes. No conversation on the envelope: the payload names it.
        let mut w = wire::Writer::new();
        w.varint(3, 3);
        w.message(4, |p| {
            p.message(3, |v| {
                v.message(1, |c| c.message(3, |d| d.string(1, DM)));
                v.int64(2, T0);
            })
        });
        w.message(8, |p| {
            p.varint(12, 7);
            p.message(6, |e| e.message(1, |m| message_wire(m, "AAAAfake0d1", "edited")));
        });
        let bytes = w.finish();
        let events = Event::split(&WireView(&bytes));
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].kind, EventKind::Opened { conversation: Some(ConversationRef::Dm(DM.to_owned())), at: Some(T0) });
        assert_eq!(events[0].conversation, Some(ConversationRef::Dm(DM.to_owned())));
        assert!(matches!(&events[1].kind, EventKind::Edited(m) if m.text == "edited"));
        assert_eq!(events[1].conversation, Some(space()));
        assert_eq!(events[1].user, None);
    }

    #[test]
    fn a_payload_that_does_not_read_is_other_not_an_error() {
        let mut w = wire::Writer::new();
        w.message(8, |p| {
            p.varint(12, 6);
            p.message(6, |posted| posted.message(1, |m| m.string(10, "no ref")));
        });
        w.message(8, |p| p.varint(12, 8));
        let bytes = w.finish();
        let events = Event::split(&WireView(&bytes));
        assert_eq!(events.iter().map(|e| (e.code, &e.kind)).collect::<Vec<_>>(), [(6, &EventKind::Other), (8, &EventKind::Other)]);
    }

    #[test]
    fn an_envelope_of_many_payloads_is_cut_at_the_bound() {
        let mut w = wire::Writer::new();
        for _ in 0..(MAX_PAYLOADS + 10) {
            w.message(8, |p| p.varint(12, 76));
        }
        let bytes = w.finish();
        assert_eq!(Event::split(&WireView(&bytes)).len(), MAX_PAYLOADS);
    }

    #[test]
    fn random_input_never_panics() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        // Random bytes as an envelope, and random nesting as a message.
        for _ in 0..5_000 {
            let len = next() % 80;
            let bytes: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            let _ = Event::split(&WireView(&bytes));
            let _ = Message::read(&WireView(&bytes));
            let _ = ListingEntry::read(&WireView(&bytes));
        }
        let atoms = [json!(null), json!(1), json!("x"), json!("1762800000000000"), json!(true), json!([]), json!([[]])];
        for _ in 0..5_000 {
            let v: Value = (0..(next() % 30)).map(|_| {
                let atom = atoms[(next() % atoms.len() as u64) as usize].clone();
                if next() % 3 == 0 { json!([atom.clone(), [atom]]) } else { atom }
            }).collect();
            let _ = Message::read(&ArrayView(&v));
            let _ = ListingEntry::read(&ArrayView(&v));
            let _ = Thread::read(&ArrayView(&v));
            let _ = Event::split(&ArrayView(&v));
        }
    }

    /// The header's capability array as live findings V3 lists it, written out by hand, ten
    /// entries a line: 2 at 5, 6, 8-11, 16-29, 32, 33, 36-38, 43-46, 48, 51, 53-56, 58, 60-70,
    /// 72, 73, 75, 76 and 78.
    const CAPS: &str = concat!(
        "[null,null,null,null,2,2,null,2,2,2,",
        "2,null,null,null,null,2,2,2,2,2,",
        "2,2,2,2,2,2,2,2,2,null,",
        "null,2,2,null,null,2,2,2,null,null,",
        "null,null,2,2,2,2,null,2,null,null,",
        "2,null,2,2,2,2,null,2,null,2,",
        "2,2,2,2,2,2,2,2,2,2,",
        "null,2,2,null,2,2,null,2]"
    );

    fn nulls(n: usize) -> String {
        "null,".repeat(n)
    }

    #[test]
    fn the_fields_every_call_opens_with_match_our_capture_byte_for_byte() {
        let mut body = Body::new();
        body.msg(1, header("en", Stamp::Zero));
        assert_eq!(body.finish(), format!("[[0,3,1,\"en\",{CAPS}]]"));
        let mut body = Body::new();
        body.msg(1, header("en-GB", Stamp::Random(1_000_000_000_000_000_001)));
        assert_eq!(body.finish(), format!("[[\"1000000000000000001\",3,1,\"en-GB\",{CAPS}]]"));
    }

    #[test]
    fn list_topics_is_the_captured_body_to_the_byte() {
        // Fields 2, 4.5, 5-10 in place, 11-99 empty, the header at 100 (LF V13a, V3).
        let c = space();
        let query = TopicsQuery { conversation: &c, anchor: Some(T0 - 9), account_rev: Some(T0 - 1), conversation_revision: Some(T0 - 2), before: None };
        let expected = format!(
            "[null,32,null,[null,null,null,null,[1762799999999991]],[3,1,4],1000,20,[[\"AAAAfake01\"]],\
             [1762799999999999],[1762799999999998],2,{}[0,3,1,\"en\",{CAPS}]]",
            nulls(88)
        );
        assert_eq!(list_topics("en", &query), expected);

        let d = ConversationRef::Dm(DM.to_owned());
        let query = TopicsQuery { conversation: &d, anchor: None, account_rev: None, conversation_revision: None, before: None };
        let expected =
            format!("[null,40,null,null,[3,4],1000,20,[null,null,[\"BBBBfake02\"]],null,null,2,{}[0,3,1,\"en\",{CAPS}]]", nulls(88));
        assert_eq!(list_topics("en", &query), expected);
    }

    #[test]
    fn create_topic_is_the_captured_body_to_the_byte() {
        // 2 text, 5 space, 6 [1], 7 our id, 8 1, 9 [1], no 4, the header with a call stamp (LF V16).
        let text = create_topic_stamped("en", &space(), "AAAAfake0z1", "Hello from Fernhill Collective", 1_000_000_000_000_000_001);
        let expected = format!(
            "[null,\"Hello from Fernhill Collective\",null,null,[[\"AAAAfake01\"]],[1],\"AAAAfake0z1\",1,[1],\
             {}[\"1000000000000000001\",3,1,\"en\",{CAPS}]]",
            nulls(90)
        );
        assert_eq!(text, expected);
        // Text is escaped as JSON does it: quotes, backslashes and control characters, not the
        // rest of Unicode.
        let text = create_topic_stamped("en", &space(), "AAAAfake0z2", "Ada said \"hi\"\n\\ é 👋\u{1}", 1);
        assert!(text.starts_with("[null,\"Ada said \\\"hi\\\"\\n\\\\ é 👋\\u0001\",null,null,"), "{text}");
    }

    #[test]
    fn mark_group_readstate_is_the_captured_body_to_the_byte() {
        // 1 conversation, 2 the time as a JSON number (live findings 3, A2), the header at 100.
        let dm = ConversationRef::Dm(DM.to_owned());
        let text = mark_group_readstate_stamped("en", &dm, T0, 12_345_678_901_234_567_890);
        let expected = format!(
            "[[null,null,[\"BBBBfake02\"]],1762800000000000,{}[\"12345678901234567890\",3,1,\"en\",{CAPS}]]",
            nulls(97)
        );
        assert_eq!(text, expected);
    }

    #[test]
    fn the_catch_up_calls_send_the_range_as_numbers_and_the_browsers_page_sizes() {
        let user = fields(&catch_up_user("en", T0, T0 + 5));
        assert_eq!(arrays::field(&user, 1), Some(&json!([T0, T0 + 5])));
        assert_eq!((arrays::field(&user, 2), arrays::field(&user, 3), arrays::field(&user, 4)), (Some(&json!(2000)), Some(&json!(2000)), Some(&json!([8]))));
        assert_header(arrays::field(&user, 100).unwrap(), false);
        let group = fields(&catch_up_group("en", &ConversationRef::Space(SPACE.into()), T0, T0 + 5));
        assert_eq!(arrays::field(&group, 1), Some(&json!([[SPACE]])));
        assert_eq!(arrays::field(&group, 2), Some(&json!([T0, T0 + 5])));
        assert_eq!((arrays::field(&group, 3), arrays::field(&group, 4), arrays::field(&group, 5)), (Some(&json!(500)), Some(&json!(500)), Some(&json!([1, 78]))));
        assert_header(arrays::field(&group, 100).unwrap(), false);
    }

    #[test]
    fn paginated_world_is_the_captured_body_to_the_byte() {
        // The header at 1, the four sections of the browser's refresh, the include flags at 4,
        // 9 = 0 and no 10 (live findings 3, D1), written out as the capture shows it.
        let n = nulls;
        let tail = "[[1,1],[1]],[1],null,null,null,[1]]";
        let expected = format!(
            "[[0,3,1,\"en\",{CAPS}],[\
             [30,null,null,[{}1,null,null,null,[[3]]],{}[null,[[1]],null,1],{tail},\
             [30,null,null,[{}4,{}1,null,null,[[5]],[[3]]],{}[1,[[1],[2]],null,1],{tail},\
             [30,null,null,[{}1],{}[null,[[1]],null,1],{tail},\
             [30,null,null,[{}1],{}[1,[[1],[2]],null,1],{tail}\
             ],null,[4,2,5,6,7,3],null,null,null,null,0]",
            n(11), n(4), n(6), n(4), n(4), n(16), n(4), n(16), n(4)
        );
        assert_eq!(paginated_world("en", false), expected);
    }

    #[test]
    fn the_public_writers_send_a_fresh_stamp_on_each_write() {
        let one = fields(&create_topic("en", &space(), "AAAAfake0z3", "x"));
        let two = fields(&create_topic("en", &space(), "AAAAfake0z3", "x"));
        let stamp = |b: &Value| arrays::field(arrays::field(b, 100).unwrap(), 1).cloned();
        assert_ne!(stamp(&one), stamp(&two));
        let marked = fields(&mark_group_readstate("en", &space(), T0));
        assert!(stamp(&marked).unwrap().as_str().is_some_and(|t| (19..=20).contains(&t.len())));
    }

    #[test]
    fn both_views_read_every_field_the_same() {
        // One message, written once as positional JSON and once as protobuf. Bools are written
        // the two ways JSON has (1 and 0 at 6-7, true and false at 9 and 12).
        let array = json!(["dfe.x", 7, T0.to_string(), "Ada Example", [[SPACE]], [[1], [2]], 1, 0, 2, true, -5, null, false, "12a"]);
        let mut w = wire::Writer::new();
        w.varint(1, 7);
        w.int64(2, T0);
        w.string(3, "Ada Example");
        w.message(4, |m| m.message(1, |s| s.string(1, SPACE)));
        w.message(5, |m| m.varint(1, 1));
        w.message(5, |m| m.varint(1, 2));
        w.bool(6, true);
        w.bool(7, false);
        w.varint(8, 2);
        w.bool(9, true);
        w.int64(10, -5);
        w.bool(12, false);
        w.string(13, "12a");
        let bytes = w.finish();
        let (a, b) = (ArrayView(&array), WireView(&bytes));
        for f in 0..=15 {
            assert_eq!(a.int(f), b.int(f), "int {f}");
            assert_eq!(a.flag(f), b.flag(f), "flag {f}");
        }
        // str of a JSON bool is not asked for; the 1/0 form reads as its digits both ways.
        for f in [0, 1, 2, 3, 6, 7, 8, 10, 11, 13, 14] {
            assert_eq!(a.str(f), b.str(f), "str {f}");
        }
        for f in [0, 4, 5, 11, 14] {
            assert_eq!(a.msg(f).is_some(), b.msg(f).is_some(), "msg {f}");
            assert_eq!(a.msgs(f).len(), b.msgs(f).len(), "msgs {f}");
        }
        assert_eq!((a.int(9), a.int(12)), (Some(1), Some(0)));
        assert_eq!((a.flag(6), a.flag(8), a.flag(9)), (true, false, true));
        assert_eq!(a.int(10), Some(-5));
        assert_eq!(a.str(10).as_deref(), Some("-5"));
        assert_eq!(a.msgs(5).iter().map(|m| m.int(1)).collect::<Vec<_>>(), b.msgs(5).iter().map(|m| m.int(1)).collect::<Vec<_>>());
        assert_eq!(a.msg(4).and_then(|m| m.msg(1)).and_then(|m| m.str(1)), b.msg(4).and_then(|m| m.msg(1)).and_then(|m| m.str(1)));
    }

    #[test]
    fn negative_and_huge_numbers_are_clamped_or_dropped() {
        // An annotation with negative offsets, a read state with a negative count, times of 0
        // and below, and ints past 64 bits.
        let a = Annotation::read(&ArrayView(&json!([8, -4, "-9223372036854775808", null, null, null, null, [1]])));
        assert_eq!((a.start, a.length), (0, 0));
        let a = Annotation::read(&ArrayView(&json!([8, "9223372036854775807", 1e300, null, null, null, null, ["99999999999999999999"]])));
        assert_eq!((a.start, a.length, a.format), (i64::MAX, 0, None));
        let r = ReadState::read(&ArrayView(&json!([null, "0", null, -3, 2, null, null, null, "-1"])));
        assert_eq!((r.last_read, r.unread, r.starred, r.hidden_at), (None, 0, false, None));
        let mut w = wire::Writer::new();
        w.int64(2, -1);
        w.int64(3, -1);
        let bytes = w.finish();
        let a = Annotation::read(&WireView(&bytes));
        assert_eq!((a.start, a.length), (0, 0));
        assert_eq!(Revision::read(&ArrayView(&json!([1e30]))), None);
    }

    #[test]
    fn deep_nesting_is_walked_without_recursion_or_panic() {
        // Protobuf: ten thousand messages, each the next one's field 1. The views only go as deep
        // as a reader asks, so walking it all is a loop, and reading it as a message is not deep.
        let mut bytes = Vec::new();
        for _ in 0..10_000 {
            let mut w = wire::Writer::new();
            w.bytes(1, &bytes);
            bytes = w.finish();
        }
        let mut view = WireView(&bytes);
        let mut depth = 0;
        while let Some(inner) = view.msg(1) {
            view = inner;
            depth += 1;
        }
        assert_eq!(depth, 10_000);
        assert_eq!(Message::read(&WireView(&bytes)), None);
        assert!(Event::split(&WireView(&bytes)).is_empty());
        // JSON: the parser refuses what it cannot build without deep recursion, and reads what
        // it can.
        let text = format!("{}{}", "[".repeat(100), "]".repeat(100));
        let v = arrays::parse(&text, arrays::REPLY).unwrap();
        let mut view = ArrayView(&v);
        let mut depth = 0;
        while let Some(inner) = view.msg(1) {
            view = inner;
            depth += 1;
        }
        assert_eq!(depth, 99);
        assert_eq!(Message::read(&ArrayView(&v)), None);
        assert_eq!(arrays::parse(&format!("{}{}", "[".repeat(5_000), "]".repeat(5_000)), arrays::REPLY), None);
    }

    #[test]
    fn a_truncated_envelope_reads_a_prefix_and_never_panics() {
        let bytes = envelope();
        for cut in 0..bytes.len() {
            let events = Event::split(&WireView(&bytes[..cut]));
            assert!(events.len() <= 4, "cut at {cut}");
        }
        // A reply cut anywhere is a fault, never a panic.
        let reply = format!(")]}}'\n{}", json!([["dfe.t.lt", [], null, [T0.to_string()], 1, true]]));
        for cut in 0..reply.len() {
            if reply.is_char_boundary(cut) {
                let _ = Topics::decode(&reply[..cut]);
            }
        }
        assert!(Topics::decode(&reply).is_ok());
    }
}
