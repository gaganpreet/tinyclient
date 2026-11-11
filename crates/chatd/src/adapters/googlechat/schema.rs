//! Our structs for every request and response the adapter uses, decoded through one trait so
//! each message is read once, whether it came as binary protobuf (a realtime event envelope) or
//! as a positional JSON array (an `/api` reply).

use serde_json::Value;
use std::borrow::Cow;

/// One encoded message, from either source. Field numbers are the specification's. `int` reads a
/// number or a decimal string, and `flag` a bool or 1/0, since the positional form writes them
/// either way (live findings V4).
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
    fn int(&self, _f: u32) -> Option<i64> {
        todo!()
    }
    fn str(&self, _f: u32) -> Option<Cow<'a, str>> {
        todo!()
    }
    fn msg(&self, _f: u32) -> Option<Self> {
        todo!()
    }
    fn msgs(&self, _f: u32) -> Vec<Self> {
        todo!()
    }
    fn flag(&self, _f: u32) -> bool {
        todo!()
    }
}

/// A message in binary protobuf (an event envelope from the live channel).
#[derive(Debug, Clone, Copy)]
pub struct WireView<'a>(pub &'a [u8]);

impl<'a> Source<'a> for WireView<'a> {
    fn int(&self, _f: u32) -> Option<i64> {
        todo!()
    }
    fn str(&self, _f: u32) -> Option<Cow<'a, str>> {
        todo!()
    }
    fn msg(&self, _f: u32) -> Option<Self> {
        todo!()
    }
    fn msgs(&self, _f: u32) -> Vec<Self> {
        todo!()
    }
    fn flag(&self, _f: u32) -> bool {
        todo!()
    }
}

/// A space or a direct message. Ids on the wire are bare, with no kind prefix.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ConversationRef {
    Space(String),
    Dm(String),
}

/// A thread names its conversation. A top-level message is a thread whose id is its own.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ThreadRef {
    pub conversation: ConversationRef,
    pub id: String,
}

/// A message's parent is always a thread.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MessageRef {
    pub thread: ThreadRef,
    pub id: String,
}

/// A person or a bot, by numeric account id.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UserRef {
    pub id: String,
    pub bot: bool,
}

// The fields of the structs below are added with their decoders.

/// One row of the conversation listing.
#[derive(Debug, Clone, Default)]
pub struct ListingEntry {}

/// How far the user has read in one conversation.
#[derive(Debug, Clone, Default)]
pub struct ReadState {}

/// A message as the server sends it, before it becomes a `protocol::Message`.
#[derive(Debug, Clone, Default)]
pub struct Message {}

/// One event from the live channel or from a catch-up.
#[derive(Debug, Clone, Default)]
pub struct Event {}

/// What an event is about.
#[derive(Debug, Clone, Default)]
pub enum EventKind {
    /// A kind the adapter does not use. It is skipped.
    #[default]
    Other,
}

/// The server's position in the event stream, kept to catch up after a reconnect.
#[derive(Debug, Clone, Default)]
pub struct Revision {}
