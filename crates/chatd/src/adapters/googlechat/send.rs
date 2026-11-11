//! What the user sends: a new message now; replies, edits, deletes, reactions, read marks and
//! typing later.

use super::http::{Api, CallError};
use crate::adapters::Context;

/// Sends a new top-level message and answers with it as the server stored it.
pub fn create_topic(
    _api: &Api, _ctx: &Context, _conversation_id: &str, _client_id: &str, _text: &str,
) -> Result<protocol::Message, CallError> {
    todo!()
}
