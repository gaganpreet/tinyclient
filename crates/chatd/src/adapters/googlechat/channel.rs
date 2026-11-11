//! The live channel: register, a session id, then one long-poll read at a time, with the
//! forward channel for the few messages the client sends and a reconnect after silence.

use super::http::{Api, CallError};
use super::schema::Event;
use crate::adapters::Context;

/// One open channel. Its fields are added with the channel.
pub struct Channel {}

impl Channel {
    pub fn open(_api: &Api) -> Result<Channel, CallError> {
        todo!()
    }

    /// Blocks until events arrive. `None` when the read ended with nothing new.
    pub fn next(&mut self, _ctx: &Context) -> Result<Option<Vec<Event>>, CallError> {
        todo!()
    }

    /// Tells the server this channel is still read, once per session id.
    pub fn ping(&mut self) -> Result<(), CallError> {
        todo!()
    }
}
