//! A message from the server into a `protocol::Message`: text, formatting, mentions, quotes and
//! reactions.

use super::schema;
use crate::adapters::Context;

/// `None` for a message tinyclient does not show, such as a system notice.
pub fn message(_ctx: &Context, _conversation_id: &str, _wire: &schema::Message) -> Option<protocol::Message> {
    todo!()
}
