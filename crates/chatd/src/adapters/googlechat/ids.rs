//! Conversation, thread, message, person and account ids as tinyclient stores them, and back.
//!
//! Ids on the wire are bare, with no kind (spec §6.3), and a space and a DM are told apart only by
//! where the id sits in a conversation ref. So a stored conversation id carries the kind:
//! `s.<id>` for a space and `d.<id>` for a DM. A topic's first message has thread id = message id
//! (live findings V16), so a head message is stored as its own id and a reply as
//! `<thread id>.<message id>`. Both go back to the wire with no lookup.
//!
//! Every id we make passes chatd's `safe()` (letters, digits, `.`, `_`, `-`): a bare id is taken
//! only when it is `[A-Za-z0-9_-]`, which also keeps `.` free as the separator. The ids seen in
//! our own capture are of that form; one that is not is refused, not escaped, so it never reaches
//! the store.

use super::schema::{ConversationRef, MessageRef, ThreadRef, UserRef};

const SPACE: &str = "s.";
const DM: &str = "d.";
/// Longer than any id seen (11 to 21 characters); anything past it is not one of ours.
const LONGEST: usize = 128;

/// Whether a bare id from the wire can be stored: `[A-Za-z0-9_-]`, 1 to 128 characters.
pub fn bare(id: &str) -> bool {
    !id.is_empty() && id.len() <= LONGEST && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The stored id of a conversation. Check the bare id with [`bare`] first: this does not.
pub fn conversation_id(conversation: &ConversationRef) -> String {
    match conversation {
        ConversationRef::Space(id) => format!("{SPACE}{id}"),
        ConversationRef::Dm(id) => format!("{DM}{id}"),
    }
}

/// `None` for an id this adapter did not make.
pub fn conversation_ref(id: &str) -> Option<ConversationRef> {
    if let Some(bare_id) = id.strip_prefix(SPACE).filter(|rest| bare(rest)) {
        return Some(ConversationRef::Space(bare_id.to_owned()));
    }
    id.strip_prefix(DM).filter(|rest| bare(rest)).map(|bare_id| ConversationRef::Dm(bare_id.to_owned()))
}

/// The bare id the wire wants, for `x-goog-chat-space-id` and the conversation ref.
pub fn bare_conversation(conversation: &ConversationRef) -> &str {
    match conversation {
        ConversationRef::Space(id) | ConversationRef::Dm(id) => id,
    }
}

/// A head message is its own id; a reply is `<thread id>.<message id>`.
pub fn message_id(message: &MessageRef) -> String {
    stored_message_id(&message.thread.id, &message.id)
}

/// The one rule for a stored message id, from the bare thread and message ids: the message id
/// alone for a thread's first message (or when no thread is known), else
/// `<thread id>.<message id>`. `convert` makes rows with it too, so both always agree.
pub fn stored_message_id(thread: &str, id: &str) -> String {
    if thread.is_empty() || thread == id {
        id.to_owned()
    } else {
        format!("{thread}.{id}")
    }
}

/// `None` for an id this adapter did not make.
pub fn message_ref(conv: &str, id: &str) -> Option<MessageRef> {
    let conversation = conversation_ref(conv)?;
    let (thread, message) = match id.split_once('.') {
        Some((thread, message)) => (thread, message),
        None => (id, id),
    };
    if !bare(thread) || !bare(message) {
        return None;
    }
    Some(MessageRef {
        thread: ThreadRef { conversation, id: thread.to_owned() },
        id: message.to_owned(),
    })
}

/// A person's id is the bare numeric account id (spec §6.3), for people and bots alike.
pub fn person_id(user: &UserRef) -> String {
    user.id.clone()
}

/// Whether an id is a Google account id: digits only (spec §6.3; `S06Grb` is 21 digits, live
/// findings V1). Our own account id is one, and it names the account's directory.
pub fn account(id: &str) -> bool {
    !id.is_empty() && id.len() <= 32 && id.bytes().all(|b| b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn space(id: &str) -> ConversationRef {
        ConversationRef::Space(id.to_owned())
    }

    #[test]
    fn a_conversation_id_says_its_kind_and_comes_back() {
        let dm = ConversationRef::Dm("AAAAfake01".to_owned());
        assert_eq!(conversation_id(&space("AAAAfake02")), "s.AAAAfake02");
        assert_eq!(conversation_id(&dm), "d.AAAAfake01");
        assert_eq!(conversation_ref("s.AAAAfake02"), Some(space("AAAAfake02")));
        assert_eq!(conversation_ref("d.AAAAfake01"), Some(dm.clone()));
        assert_eq!(bare_conversation(&dm), "AAAAfake01");
    }

    #[test]
    fn ids_we_did_not_make_are_refused() {
        for id in ["", "s.", "d.", "AAAAfake01", "x.AAAAfake01", "s.a.b", "s.a/b", "d.a b", "s.ä"] {
            assert_eq!(conversation_ref(id), None, "{id:?}");
        }
        assert_eq!(conversation_ref(&format!("s.{}", "a".repeat(129))), None);
        assert!(conversation_ref(&format!("s.{}", "a".repeat(128))).is_some());
    }

    #[test]
    fn a_head_message_is_its_own_id_and_a_reply_names_its_thread() {
        let head = message_ref("s.AAAAfake02", "Fake_msg-01").unwrap();
        assert_eq!((head.thread.id.as_str(), head.id.as_str()), ("Fake_msg-01", "Fake_msg-01"));
        assert_eq!(head.thread.conversation, space("AAAAfake02"));
        assert_eq!(message_id(&head), "Fake_msg-01");

        let reply = message_ref("d.AAAAfake01", "Fake_msg-01.Fake_msg-02").unwrap();
        assert_eq!((reply.thread.id.as_str(), reply.id.as_str()), ("Fake_msg-01", "Fake_msg-02"));
        assert_eq!(message_id(&reply), "Fake_msg-01.Fake_msg-02");
    }

    #[test]
    fn a_message_id_that_is_not_ours_is_refused() {
        for (conv, id) in [("s.AAAAfake02", ""), ("s.AAAAfake02", "a.b.c"), ("s.AAAAfake02", ".b"), ("s.AAAAfake02", "a."), ("q.x", "a")] {
            assert!(message_ref(conv, id).is_none(), "{conv:?} {id:?}");
        }
    }

    #[test]
    fn every_id_made_here_is_safe_for_the_store() {
        let safe = |id: &str| id.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)) && id != "." && id != "..";
        let reply = message_ref("s.AAAAfake02", "t-1.m_2").unwrap();
        assert!(safe(&conversation_id(&reply.thread.conversation)));
        assert!(safe(&message_id(&reply)));
    }

    #[test]
    fn people_and_accounts_are_numeric_ids() {
        let user = UserRef { id: "1000000001".to_owned(), bot: false };
        assert_eq!(person_id(&user), "1000000001");
        assert!(account("100000000000000000001"));
        for id in ["", "12a", "ada@example.invalid", &"1".repeat(33)] {
            assert!(!account(id), "{id:?}");
        }
    }
}
