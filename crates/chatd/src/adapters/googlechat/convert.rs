//! A message from the server into a `protocol::Message`: text, formatting, mentions, quotes and
//! reactions.
//!
//! The message is read once, through `schema::Source`, so the same code takes a message from an
//! `/api` reply (a positional JSON array) and from a live event (binary protobuf). Field numbers
//! are the specification's message object (spec §8.5) and annotation (spec §9.3); every name
//! here is ours.
//!
//! Annotation offsets count UTF-16 code units (spec §4 [C] for what the server sends; design
//! §4.5 keeps UTF-16 both ways until live check V16b). A `protocol::Span` counts bytes of the
//! UTF-8 text, so every offset is mapped, and one that falls inside a character (half of an
//! emoji's surrogate pair) moves to the end of that character instead of splitting it.
//!
//! Left out, so the caller stores nothing: system messages (kind 2: joined, renamed, and the
//! like; the web client shows them in grey but tinyclient has no words for them yet), deleted
//! messages, and messages with no id.

use super::ids;
use super::schema::{self, Source};
use crate::adapters::Context;
use protocol::{AccountKey, Key, MentionKind, Message, Reaction, ReplyTo, Span, Style};

/// Most characters of a message's text kept. Google's own limit for a person is far lower; this
/// bounds what a bot or a broken reply could make us store.
const TEXT_LIMIT: usize = 32_000;
/// Most annotations read from one message.
const ANNOTATION_LIMIT: usize = 500;
/// Most distinct reactions read from one message.
const REACTION_LIMIT: usize = 50;
/// Most characters of a quoted message's snippet.
const SNIPPET_LIMIT: usize = 200;
/// Message kind 2 is a system message (spec §8.5 field 28).
const SYSTEM: i64 = 2;

/// A message as the server sent it, read and bounded, before it becomes a row.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Parts {
    /// The thread the message is in. Equal to `id` for a thread's first message (live findings
    /// V16).
    pub thread: String,
    pub id: String,
    pub author: Author,
    /// Times in µs. 0 when absent.
    pub created: i64,
    pub edited: i64,
    pub deleted: i64,
    pub text: String,
    pub annotations: Vec<Annotation>,
    /// Field 14: the id the sender chose. On our own sends it is the 11-character id of
    /// `create_topic` field 7, which is also `id` (live findings V16).
    pub client_id: String,
    pub system: bool,
    pub quote: Option<Quote>,
    pub reactions: Vec<Reaction>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Author {
    /// The numeric account id. Empty when the server did not say.
    pub id: String,
    /// Often absent: the message usually carries only the id (spec §8.5).
    pub name: String,
    pub bot: bool,
}

/// One annotation, offsets still in UTF-16 code units.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Annotation {
    pub start: u32,
    pub length: u32,
    pub what: Marked,
}

/// What an annotation says about its range. Kinds tinyclient does not draw are not kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Marked {
    Link(String),
    /// A user id, or `None` for everyone in the conversation (`@all`).
    Mention(Option<String>),
    Format(Format),
}

/// Format kinds of spec §9.3 that have a `protocol::Style`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Bold,
    Italic,
    Strike,
    /// Source code (4) and inline monospace (5).
    Code,
    /// A monospace block (7).
    CodeBlock,
    Underline,
    ListItem,
}

impl Format {
    fn from_kind(kind: i64) -> Option<Format> {
        Some(match kind {
            1 => Format::Bold,
            2 => Format::Italic,
            3 => Format::Strike,
            4 | 5 => Format::Code,
            7 => Format::CodeBlock,
            8 => Format::Underline,
            11 => Format::ListItem,
            // Hidden text, colours, list containers and search highlights draw as plain text.
            _ => return None,
        })
    }

    fn style(self) -> Style {
        match self {
            Format::Bold => Style::Bold,
            Format::Italic => Style::Italic,
            Format::Strike => Style::Strike,
            Format::Code => Style::Code,
            Format::CodeBlock => Style::CodeBlock { language: String::new() },
            Format::Underline => Style::Underline,
            Format::ListItem => Style::ListItem { ordered: false, depth: 0 },
        }
    }
}

/// The message this one quotes (spec §8.5 field 37). Its sub-fields 2 and 13 are disputed [U],
/// so only the ones both readings agree on are used: the ref, the sender and the text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Quote {
    pub thread: String,
    pub id: String,
    pub sender_id: String,
    pub sender_name: String,
    pub text: String,
}

/// Annotation kinds (spec §9.3 field 1).
const LINK: i64 = 1;
const MENTION: i64 = 6;
const FORMAT: i64 = 8;
/// Mention kinds (spec §9.3, mention info field 2).
const MENTION_USER: i64 = 3;
const MENTION_ALL: i64 = 4;

/// The row a message shows, or `None` for one tinyclient does not show (a system notice, a
/// deleted message, a message with no id).
///
/// F1 pinned this with `wire: &schema::Message`; that struct has no fields yet, so it reads the
/// message through `Source` instead (an `ArrayView` or a `WireView` of the message itself).
pub fn message<'a, S: Source<'a>>(ctx: &Context, _conversation_id: &str, wire: &S) -> Option<Message> {
    to_message(&ctx.account, &read(wire)?)
}

/// Reads a message object (spec §8.5). `None` when it has no message id.
pub fn read<'a, S: Source<'a>>(msg: &S) -> Option<Parts> {
    // Message ref: 1 parent (4 thread ref: 2 thread id), 2 message id (spec §6.3).
    let reference = msg.msg(1)?;
    let id = reference.str(2).filter(|id| ids::bare(id))?.into_owned();
    // An id that is not `[A-Za-z0-9_-]` could not be stored or sent back (`ids`), so the
    // message is left out rather than stored under a mangled id.
    let thread = match thread_of(&reference) {
        Some(thread) if ids::bare(&thread) => thread,
        Some(_) => return None,
        None => id.clone(),
    };

    let mut text = msg.str(10).map(|text| text.into_owned()).unwrap_or_default();
    protocol::clip(&mut text, TEXT_LIMIT);

    let annotations = msg.msgs(11).iter().take(ANNOTATION_LIMIT).filter_map(annotation).collect();
    let reactions = msg.msgs(21).iter().filter_map(reaction).take(REACTION_LIMIT).collect();

    Some(Parts {
        thread,
        id,
        author: msg.msg(2).map(|profile| author(&profile)).unwrap_or_default(),
        created: msg.int(3).unwrap_or(0),
        edited: msg.int(17).unwrap_or(0),
        deleted: msg.int(8).unwrap_or(0),
        text,
        annotations,
        client_id: msg.str(14).map(|id| id.into_owned()).unwrap_or_default(),
        system: msg.int(28) == Some(SYSTEM),
        quote: msg.msg(37).and_then(|quoted| quote(&quoted)),
        reactions,
    })
}

/// The row for a message that was read. `account.account` is our own numeric id (`S06Grb`),
/// which marks our own messages and mentions of us.
pub fn to_message(account: &AccountKey, parts: &Parts) -> Option<Message> {
    if parts.system || parts.deleted > 0 {
        return None;
    }
    let me = account.account.as_str();
    let outgoing = !me.is_empty() && parts.author.id == me;
    let (sent, millis) = seconds(parts.created);
    let mut message = Message::plain(message_id(&parts.thread, &parts.id), parts.author.name.clone(), parts.text.clone(), sent, outgoing);
    message.sent_subsec_millis = millis;
    message.sender.id = parts.author.id.clone();
    message.sender.bot = parts.author.bot;
    message.edited = parts.edited > 0;
    message.spans = spans(&parts.text, &parts.annotations);
    message.mentions_me = parts.annotations.iter().any(|annotation| match &annotation.what {
        Marked::Mention(None) => true,
        Marked::Mention(Some(id)) => !me.is_empty() && id == me,
        _ => false,
    });
    message.reactions = parts.reactions.clone();
    message.reply_to = parts.quote.as_ref().map(|quote| reply_to(account, quote));
    Some(message)
}

/// Our id for a message (design §2): `ids::stored_message_id`, the one rule.
pub fn message_id(thread: &str, id: &str) -> String {
    super::ids::stored_message_id(thread, id)
}

/// The row for a message `schema` decoded (a live event's), or `None` as for [`to_message`].
/// The schema's message carries no quote and no reactions, so the row has none.
pub fn from_schema(account: &AccountKey, wire: &schema::Message) -> Option<Message> {
    if !ids::bare(&wire.id.id) || !ids::bare(&wire.id.thread.id) {
        return None;
    }
    let mut text = wire.text.clone();
    protocol::clip(&mut text, TEXT_LIMIT);
    let annotations = wire.annotations.iter().take(ANNOTATION_LIMIT).filter_map(from_schema_annotation).collect();
    let parts = Parts {
        thread: wire.id.thread.id.clone(),
        id: wire.id.id.clone(),
        author: Author {
            id: wire.author.as_ref().map(|user| user.id.clone()).unwrap_or_default(),
            name: wire.author_name.clone().unwrap_or_default(),
            bot: wire.author.as_ref().is_some_and(|user| user.bot),
        },
        created: wire.created.unwrap_or(0),
        edited: wire.edited.unwrap_or(0),
        deleted: wire.deleted_at.unwrap_or(0),
        text,
        annotations,
        client_id: wire.client_id.clone().unwrap_or_default(),
        system: wire.system,
        quote: None,
        reactions: Vec::new(),
    };
    to_message(account, &parts)
}

/// The same reading as [`annotation`], from the schema's decoded form.
fn from_schema_annotation(a: &schema::Annotation) -> Option<Annotation> {
    let start = u32::try_from(a.start).ok()?;
    let length = u32::try_from(a.length).ok().filter(|length| *length > 0)?;
    let what = match a.kind {
        LINK => Marked::Link(a.url.clone().filter(|url| !url.is_empty())?),
        MENTION => {
            let mention = a.mention.as_ref()?;
            match mention.kind? {
                MENTION_USER => Marked::Mention(Some(mention.user.as_ref().map(|user| user.id.clone()).filter(|id| !id.is_empty())?)),
                MENTION_ALL => Marked::Mention(None),
                _ => return None,
            }
        }
        FORMAT => Marked::Format(Format::from_kind(a.format?)?),
        _ => return None,
    };
    Some(Annotation { start, length, what })
}

/// Unix seconds and the milliseconds within them, from µs.
fn seconds(micros: i64) -> (i64, u32) {
    (micros.div_euclid(1_000_000), (micros.rem_euclid(1_000_000) / 1_000) as u32)
}

fn thread_of<'a, S: Source<'a>>(reference: &S) -> Option<String> {
    let thread = reference.msg(1)?.msg(4)?.str(2)?;
    (!thread.is_empty()).then(|| thread.into_owned())
}

/// A user profile: 1 user ref (1 id, 2 kind, 1 = bot), 2 display name (spec §7.1, §6.3).
fn author<'a, S: Source<'a>>(profile: &S) -> Author {
    let user = profile.msg(1);
    Author {
        id: user.as_ref().and_then(|user| user.str(1)).map(|id| id.into_owned()).unwrap_or_default(),
        name: profile.str(2).map(|name| name.into_owned()).unwrap_or_default(),
        bot: user.as_ref().and_then(|user| user.int(2)) == Some(1),
    }
}

fn annotation<'a, S: Source<'a>>(a: &S) -> Option<Annotation> {
    let start = u32::try_from(a.int(2).unwrap_or(0)).ok()?;
    let length = u32::try_from(a.int(3)?).ok().filter(|length| *length > 0)?;
    let what = match a.int(1)? {
        // Link info 7 is a URL wrapper whose field 3 is the URL.
        LINK => Marked::Link(a.msg(7)?.msg(7)?.str(3).filter(|url| !url.is_empty())?.into_owned()),
        MENTION => {
            let info = a.msg(5)?;
            match info.int(2)? {
                MENTION_USER => Marked::Mention(Some(info.msg(1)?.str(1).filter(|id| !id.is_empty())?.into_owned())),
                MENTION_ALL => Marked::Mention(None),
                // Invites and failed adds are membership notices, not mentions.
                _ => return None,
            }
        }
        FORMAT => Marked::Format(Format::from_kind(a.msg(8)?.int(1)?)?),
        _ => return None,
    };
    Some(Annotation { start, length, what })
}

/// A reaction summary: 1 emoji (1 Unicode text, 2 a custom emoji), 2 count, 3 I reacted.
/// Custom emoji need their picture, which is not built, so they are left out.
fn reaction<'a, S: Source<'a>>(r: &S) -> Option<Reaction> {
    let emoji = r.msg(1)?.str(1).filter(|emoji| !emoji.is_empty())?.into_owned();
    let count = u32::try_from(r.int(2).unwrap_or(0)).ok().filter(|count| *count > 0)?;
    Some(Reaction { emoji, file: None, count, mine: r.flag(3) })
}

/// A quoted message: 1 message ref, 4 sender (a user ref), 5 sender profile, 6 text.
fn quote<'a, S: Source<'a>>(q: &S) -> Option<Quote> {
    let reference = q.msg(1)?;
    let id = reference.str(2).filter(|id| !id.is_empty())?.into_owned();
    let profile = q.msg(5).map(|profile| author(&profile)).unwrap_or_default();
    let sender_id = q.msg(4).and_then(|user| user.str(1)).map(|id| id.into_owned()).unwrap_or(profile.id);
    Some(Quote {
        thread: thread_of(&reference).unwrap_or_else(|| id.clone()),
        id,
        sender_id,
        sender_name: profile.name,
        text: q.str(6).map(|text| text.into_owned()).unwrap_or_default(),
    })
}

fn reply_to(account: &AccountKey, quote: &Quote) -> ReplyTo {
    let mut snippet = quote.text.lines().next().unwrap_or_default().to_owned();
    protocol::clip(&mut snippet, SNIPPET_LIMIT);
    ReplyTo {
        id: message_id(&quote.thread, &quote.id),
        sender: quote.sender_name.clone(),
        snippet,
        person: (!quote.sender_id.is_empty()).then(|| Key::new(account, quote.sender_id.as_str())),
        deleted: false,
    }
}

/// The annotations as spans over the text, in bytes. A range that is empty once mapped, or that
/// starts past the end of the (possibly clipped) text, is dropped.
pub fn spans(text: &str, annotations: &[Annotation]) -> Vec<Span> {
    annotations
        .iter()
        .filter_map(|annotation| {
            let start = byte_at_utf16(text, u64::from(annotation.start));
            let end = byte_at_utf16(text, u64::from(annotation.start) + u64::from(annotation.length));
            if end <= start {
                return None;
            }
            let style = match &annotation.what {
                Marked::Link(url) => Style::Link { url: url.clone() },
                Marked::Mention(Some(id)) => Style::Mention { kind: MentionKind::User, id: id.clone() },
                Marked::Mention(None) => Style::Mention { kind: MentionKind::Everyone, id: String::new() },
                Marked::Format(format) => format.style(),
            };
            Some(Span { start: start as u32, end: end as u32, style })
        })
        .collect()
}

/// The byte offset in `text` of UTF-16 code unit `unit`. A unit inside a character (the second
/// half of a surrogate pair) moves to the end of that character; one past the end gives the
/// text's length.
pub fn byte_at_utf16(text: &str, unit: u64) -> usize {
    let mut units = 0u64;
    for (at, c) in text.char_indices() {
        if units >= unit {
            return at;
        }
        units += c.len_utf16() as u64;
    }
    text.len()
}

/// The UTF-16 code unit at byte `byte` of `text`, for annotations we send. A byte inside a
/// character counts from that character's start; one past the end counts the whole text.
pub fn utf16_at_byte(text: &str, byte: usize) -> u64 {
    let mut byte = byte.min(text.len());
    while !text.is_char_boundary(byte) {
        byte -= 1;
    }
    text[..byte].encode_utf16().count() as u64
}

#[cfg(test)]
mod tests {
    use super::super::arrays;
    use super::*;
    use protocol::Network;
    use serde_json::{json, Value};
    use std::borrow::Cow;

    /// A positional array read the way design §4.2 says: a leading `dfe.*` tag skipped, ints as
    /// numbers or strings, bools as `true` or 1. `schema::ArrayView` does this for the adapter;
    /// this copy keeps these tests free of it while it is being written.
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
    const ADA: &str = "100000000000000000002";

    fn account() -> AccountKey {
        AccountKey { network: Network::GoogleChat, account: ME.to_owned() }
    }

    /// A positional array with `fields` at their numbers and `null` between.
    fn fields(fields: &[(u32, Value)]) -> Value {
        let len = fields.iter().map(|(f, _)| *f).max().unwrap_or(0) as usize;
        let mut items = vec![Value::Null; len];
        for (f, value) in fields {
            items[*f as usize - 1] = value.clone();
        }
        Value::Array(items)
    }

    /// Sets field `f` of a positional array, growing it when needed.
    fn set(value: &mut Value, f: u32, field: Value) {
        let items = value.as_array_mut().unwrap();
        if items.len() < f as usize {
            items.resize(f as usize, Value::Null);
        }
        items[f as usize - 1] = field;
    }

    /// Message ref: parent (thread ref in field 4: thread id at 2, conversation at 3), id at 2.
    fn reference(thread: &str, id: &str) -> Value {
        let thread_ref = fields(&[(2, json!(thread)), (3, json!([["AAAAfake01"]]))]);
        fields(&[(1, fields(&[(4, thread_ref)])), (2, json!(id))])
    }

    fn profile(id: &str, name: &str) -> Value {
        fields(&[(1, json!([id, 0])), (2, json!(name))])
    }

    fn format(start: u32, length: u32, kind: i64) -> Value {
        fields(&[(1, json!(FORMAT)), (2, json!(start)), (3, json!(length)), (8, json!([kind]))])
    }

    fn mention(start: u32, length: u32, user: Option<&str>) -> Value {
        let info = match user {
            Some(id) => fields(&[(1, json!([id])), (2, json!(MENTION_USER)), (4, json!("Ada Example"))]),
            None => fields(&[(2, json!(MENTION_ALL))]),
        };
        fields(&[(1, json!(MENTION)), (2, json!(start)), (3, json!(length)), (5, info)])
    }

    fn link(start: u32, length: u32, url: &str) -> Value {
        let wrapper = fields(&[(3, json!(url))]);
        fields(&[(1, json!(LINK)), (2, json!(start)), (3, json!(length)), (7, fields(&[(7, wrapper)]))])
    }

    fn wire(text: &str, annotations: Vec<Value>) -> Value {
        fields(&[
            (1, reference("AAAAthread1", "AAAAthread1")),
            (2, profile(ADA, "Ada Example")),
            (3, json!("1762800000123456")),
            (4, json!("1762800000123456")),
            (10, json!(text)),
            (11, Value::Array(annotations)),
            (13, json!("1762800000123456")),
            (14, json!("AAAAthread1")),
            (28, json!(1)),
        ])
    }

    fn convert(value: &Value) -> Option<Message> {
        to_message(&account(), &read(&View(value))?)
    }

    fn styles(message: &Message) -> Vec<(&str, Style)> {
        let text = message.text.as_str();
        message.spans.iter().map(|s| (&text[s.start as usize..s.end as usize], s.style.clone())).collect()
    }

    #[test]
    fn a_plain_message_becomes_a_row() {
        let message = convert(&wire("Hello from Fernhill Collective", vec![])).unwrap();
        assert_eq!(message.id, "AAAAthread1");
        assert_eq!(message.text, "Hello from Fernhill Collective");
        assert_eq!(message.sender.id, ADA);
        assert_eq!(message.sender.name, "Ada Example");
        assert_eq!(message.sent, 1_762_800_000);
        assert_eq!(message.sent_subsec_millis, 123);
        assert!(!message.outgoing);
        assert!(!message.edited);
        assert!(!message.mentions_me);
        assert!(message.spans.is_empty());
    }

    #[test]
    fn the_same_message_reads_from_a_tagged_array() {
        // A message nested in a reply may carry a `dfe.*` tag at element 0.
        let mut value = wire("Tagged", vec![]);
        value.as_array_mut().unwrap().insert(0, json!("dfe.m.m"));
        assert_eq!(convert(&value).unwrap().text, "Tagged");
    }

    #[test]
    fn our_own_message_is_outgoing() {
        let mut value = wire("Mine", vec![]);
        set(&mut value, 2, profile(ME, ""));
        let message = convert(&value).unwrap();
        assert!(message.outgoing);
        assert_eq!(message.shown_sender(), "You");
    }

    #[test]
    fn a_reply_in_a_thread_names_its_thread() {
        let mut value = wire("A reply", vec![]);
        set(&mut value, 1, reference("AAAAthread1", "AAAAreply01"));
        assert_eq!(convert(&value).unwrap().id, "AAAAthread1.AAAAreply01");
        assert_eq!(message_id("", "AAAAreply01"), "AAAAreply01");
    }

    #[test]
    fn system_deleted_and_unnamed_messages_are_left_out() {
        let mut system = wire("Ada Example joined", vec![]);
        set(&mut system, 28, json!(2));
        assert_eq!(convert(&system), None);
        let mut deleted = wire("gone", vec![]);
        set(&mut deleted, 8, json!("1762800000999999"));
        assert_eq!(convert(&deleted), None);
        let mut nameless = wire("no id", vec![]);
        set(&mut nameless, 1, fields(&[(2, json!(""))]));
        assert_eq!(convert(&nameless), None);
        assert_eq!(convert(&json!([])), None);
    }

    #[test]
    fn an_edit_time_marks_the_message_edited() {
        let mut value = wire("fixed", vec![]);
        set(&mut value, 17, json!("1762800001000000"));
        assert!(convert(&value).unwrap().edited);
    }

    #[test]
    fn formats_become_styles() {
        let text = "bold italic strike code block under";
        let message = convert(&wire(
            text,
            vec![format(0, 4, 1), format(5, 6, 2), format(12, 6, 3), format(19, 4, 5), format(24, 5, 7), format(30, 5, 8)],
        ))
        .unwrap();
        assert_eq!(
            styles(&message),
            vec![
                ("bold", Style::Bold),
                ("italic", Style::Italic),
                ("strike", Style::Strike),
                ("code", Style::Code),
                ("block", Style::CodeBlock { language: String::new() }),
                ("under", Style::Underline),
            ]
        );
    }

    #[test]
    fn unknown_kinds_and_formats_are_skipped_not_fatal() {
        // A colour (9), a hidden range (6), a Drive chip (kind 2), a negative start and a zero
        // length are each skipped; the bold after them still counts.
        let drive = fields(&[(1, json!(2)), (2, json!(0)), (3, json!(3))]);
        let negative = fields(&[(1, json!(FORMAT)), (2, json!(-1)), (3, json!(2)), (8, json!([1]))]);
        let message = convert(&wire(
            "one two",
            vec![format(0, 3, 9), format(0, 3, 6), drive, negative, format(0, 0, 1), format(4, 3, 1)],
        ))
        .unwrap();
        assert_eq!(styles(&message), vec![("two", Style::Bold)]);
    }

    #[test]
    fn mentions_name_the_user_and_mark_mentions_of_me() {
        let text = "@Ada Example and @You and @all";
        let message = convert(&wire(text, vec![mention(0, 12, Some(ADA)), mention(17, 4, Some(ME))])).unwrap();
        assert_eq!(
            styles(&message),
            vec![
                ("@Ada Example", Style::Mention { kind: MentionKind::User, id: ADA.to_owned() }),
                ("@You", Style::Mention { kind: MentionKind::User, id: ME.to_owned() }),
            ]
        );
        assert!(message.mentions_me);

        let not_me = convert(&wire(text, vec![mention(0, 12, Some(ADA))])).unwrap();
        assert!(!not_me.mentions_me);

        let everyone = convert(&wire(text, vec![mention(26, 4, None)])).unwrap();
        assert_eq!(styles(&everyone), vec![("@all", Style::Mention { kind: MentionKind::Everyone, id: String::new() })]);
        assert!(everyone.mentions_me);
    }

    #[test]
    fn a_link_carries_its_url() {
        let text = "see the notes";
        let message = convert(&wire(text, vec![link(8, 5, "https://notes.example.invalid/a")])).unwrap();
        assert_eq!(styles(&message), vec![("notes", Style::Link { url: "https://notes.example.invalid/a".to_owned() })]);
        // A link with no URL is not a link.
        let bare = fields(&[(1, json!(LINK)), (2, json!(0)), (3, json!(3))]);
        assert!(convert(&wire(text, vec![bare])).unwrap().spans.is_empty());
    }

    #[test]
    fn utf16_offsets_after_astral_emoji_map_to_the_right_bytes() {
        // 😀 is one character, two UTF-16 units and four bytes; é is one unit and two bytes.
        let text = "😀 *bold* é @Ada Example 🎉🎉 end";
        // UTF-16: 😀=0..2, ' '=2, "*bold*"=3..9, ' '=9, é=10, ' '=11, "@Ada Example"=12..24,
        // ' '=24, 🎉🎉=25..29, ' '=29, "end"=30..33.
        let message = convert(&wire(
            text,
            vec![format(3, 6, 1), mention(12, 12, Some(ADA)), format(25, 4, 2), format(30, 3, 3), format(0, 2, 8)],
        ))
        .unwrap();
        assert_eq!(
            styles(&message),
            vec![
                ("*bold*", Style::Bold),
                ("@Ada Example", Style::Mention { kind: MentionKind::User, id: ADA.to_owned() }),
                ("🎉🎉", Style::Italic),
                ("end", Style::Strike),
                ("😀", Style::Underline),
            ]
        );
    }

    #[test]
    fn utf16_and_bytes_convert_both_ways() {
        let text = "a😀b🎉é";
        // Bytes: a=0, 😀=1..5, b=5, 🎉=6..10, é=10..12. Units: a=0, 😀=1..3, b=3, 🎉=4..6, é=6.
        for (unit, byte) in [(0, 0), (1, 1), (3, 5), (4, 6), (6, 10), (7, 12)] {
            assert_eq!(byte_at_utf16(text, unit), byte, "unit {unit}");
            assert_eq!(utf16_at_byte(text, byte), unit, "byte {byte}");
        }
        // Inside a surrogate pair: to the end of the emoji.
        assert_eq!(byte_at_utf16(text, 2), 5);
        assert_eq!(byte_at_utf16(text, 5), 10);
        // Past the end: the whole text.
        assert_eq!(byte_at_utf16(text, 99), text.len());
        // Inside a character's bytes: from its start; past the end: every unit.
        assert_eq!(utf16_at_byte(text, 3), 1);
        assert_eq!(utf16_at_byte(text, 11), 6);
        assert_eq!(utf16_at_byte(text, 99), 7);
        // Every boundary round-trips.
        for (byte, _) in text.char_indices().chain([(text.len(), ' ')]) {
            assert_eq!(byte_at_utf16(text, utf16_at_byte(text, byte)), byte);
        }
    }

    #[test]
    fn a_range_cut_inside_an_emoji_keeps_whole_characters() {
        // A range ending in the middle of 😀 covers all of it; one starting there skips it.
        let text = "x😀y";
        let message = convert(&wire(text, vec![format(0, 2, 1), format(2, 2, 2)])).unwrap();
        assert_eq!(styles(&message), vec![("x😀", Style::Bold), ("y", Style::Italic)]);
        // A range inside one emoji only is empty once mapped and dropped.
        let inside = convert(&wire("😀", vec![format(1, 1, 1)])).unwrap();
        assert!(inside.spans.is_empty());
    }

    #[test]
    fn ranges_past_the_text_are_cut_to_it() {
        let message = convert(&wire("short", vec![format(2, 100, 1), format(50, 3, 2)])).unwrap();
        assert_eq!(styles(&message), vec![("ort", Style::Bold)]);
    }

    #[test]
    fn a_quote_becomes_a_reply_line() {
        let quoted = fields(&[
            (1, reference("AAAAthread0", "AAAAthread0")),
            (4, json!([ADA])),
            (5, profile(ADA, "Ada Example")),
            (6, json!("The plan for Saturday\nsecond line")),
        ]);
        let mut value = wire("Agreed", vec![]);
        set(&mut value, 37, quoted);
        let reply = convert(&value).unwrap().reply_to.unwrap();
        assert_eq!(reply.id, "AAAAthread0");
        assert_eq!(reply.sender, "Ada Example");
        assert_eq!(reply.snippet, "The plan for Saturday");
        assert_eq!(reply.person, Some(Key::new(&account(), ADA)));
        assert!(!reply.deleted);
    }

    #[test]
    fn reactions_are_read_and_custom_ones_left_out() {
        let mut value = wire("Lunch?", vec![]);
        set(&mut value, 21, json!([
            [["👍"], 2, true],
            [["🎉"], "1", 0],
            [[null, ["custom-1"]], 4, false],
            [["😀"], 0, false]
        ]));
        let message = convert(&value).unwrap();
        assert_eq!(
            message.reactions,
            vec![
                Reaction { emoji: "👍".to_owned(), file: None, count: 2, mine: true },
                Reaction { emoji: "🎉".to_owned(), file: None, count: 1, mine: false },
            ]
        );
    }

    #[test]
    fn the_client_id_is_read_for_echo_matching() {
        let parts = read(&View(&wire("sent here", vec![]))).unwrap();
        assert_eq!(parts.client_id, "AAAAthread1");
        assert_eq!(parts.id, "AAAAthread1");
    }

    #[test]
    fn long_text_and_many_annotations_are_bounded() {
        let text = "é".repeat(TEXT_LIMIT + 10);
        let annotations: Vec<Value> = (0..ANNOTATION_LIMIT as u32 + 20).map(|i| format(i, 1, 1)).collect();
        let parts = read(&View(&wire(&text, annotations))).unwrap();
        assert_eq!(parts.text.chars().count(), TEXT_LIMIT);
        assert_eq!(parts.annotations.len(), ANNOTATION_LIMIT);
        // A span past the clipped end is dropped, not out of range.
        let message = to_message(&account(), &Parts { annotations: vec![Annotation { start: TEXT_LIMIT as u32 + 2, length: 3, what: Marked::Format(Format::Bold) }], ..parts }).unwrap();
        assert!(message.spans.is_empty());
    }
}
