//! The live channel: Google's `/punctual/` multi-watch service on WebChannel (live findings
//! V5-V7). `chooseServer`, with the handle and key of the bootstrap's registration, gives a
//! `gsessionid`. One init POST then carries the first watch, the user's events; its reply body
//! holds the session id (SID). After that, one long-poll GET is open at a time, and a forward POST
//! adds or removes a watch (stage 2: typing for the conversation on screen). There is no register
//! call and no ping on the stream (V7).

use super::boot::Registration;
use super::http::{Api, CallError};
use super::schema::{ConversationRef, Event};
use crate::adapters::Context;

/// One open channel. Its fields are added with the channel.
pub struct Channel {}

impl Channel {
    /// chooseServer, the init POST with the user events watch, and the first long poll.
    pub fn open(_api: &Api, _registration: &Registration) -> Result<Channel, CallError> {
        todo!()
    }

    /// Blocks until events arrive. `None` when the read ended with nothing new.
    pub fn next(&mut self, _ctx: &Context) -> Result<Option<Vec<Event>>, CallError> {
        todo!()
    }

    /// Watches typing in this conversation, in place of any conversation watched before. Stage 2.
    pub fn watch_typing(&mut self, _api: &Api, _conversation: &ConversationRef) -> Result<(), CallError> {
        todo!()
    }

    /// Stops watching typing. Stage 2.
    pub fn unwatch_typing(&mut self, _api: &Api) -> Result<(), CallError> {
        todo!()
    }
}
