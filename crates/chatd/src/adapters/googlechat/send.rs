//! What the user sends: a new message and read marks now; replies, edits, deletes, reactions and
//! typing later.

use super::http::{Api, CallError};
use crate::adapters::Context;

/// Sends a new top-level message and answers with it as the server stored it.
pub fn create_topic(
    _api: &Api, _ctx: &Context, _conversation_id: &str, _client_id: &str, _text: &str,
) -> Result<protocol::Message, CallError> {
    todo!()
}

/// Marks the conversation read up to `micros`, the time of the newest message read
/// (`mark_group_readstate`, live findings V13b).
pub fn mark_read(_api: &Api, _ctx: &Context, _conversation_id: &str, _micros: i64) -> Result<(), CallError> {
    todo!()
}
