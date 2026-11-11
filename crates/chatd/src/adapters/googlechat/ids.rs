//! Conversation, thread and message ids as tinyclient stores them, and back.

use super::schema::{ConversationRef, MessageRef};

pub fn conversation_id(_conversation: &ConversationRef) -> String {
    todo!()
}

/// `None` for an id this adapter did not make.
pub fn conversation_ref(_id: &str) -> Option<ConversationRef> {
    todo!()
}

pub fn message_id(_message: &MessageRef) -> String {
    todo!()
}

/// `None` for an id this adapter did not make.
pub fn message_ref(_conv: &str, _id: &str) -> Option<MessageRef> {
    todo!()
}
