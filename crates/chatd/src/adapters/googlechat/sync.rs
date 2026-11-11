//! The conversation listing into the tree and the unread counts, and the repair after a lost
//! channel session. Nothing here crawls: each call is one bounded page the user's view needs.

use super::http::{Api, CallError};
use crate::adapters::Context;

/// Writes the tree and the counts to the store. `inline` is the bootstrap's copy of the listing
/// (live findings V1, V12), read with no call; without it, one one-section `paginated_world` call.
pub fn listing(_api: &Api, _ctx: &Context, _inline: Option<&str>) -> Result<(), CallError> {
    todo!()
}

/// After a new channel session or a new bootstrap: one listing refresh, then the newest page of
/// `open`, the conversation on screen, if any. Other conversations are read when opened.
pub fn repair(_api: &Api, _ctx: &Context, _open: Option<&str>) -> Result<(), CallError> {
    todo!()
}
