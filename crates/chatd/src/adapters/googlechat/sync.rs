//! The conversation listing into the tree and the unread counts, and the catch-up after a new
//! channel session. Nothing here crawls: each call is one bounded page the user's view needs.

use super::http::{Api, CallError};
use super::schema::{Event, Revision};
use crate::adapters::Context;

/// Reads the listing and writes the tree and the counts to the store.
pub fn listing(_api: &Api, _ctx: &Context) -> Result<(), CallError> {
    todo!()
}

/// The events missed since `since`, one bounded page.
pub fn catch_up(_api: &Api, _ctx: &Context, _since: &Revision) -> Result<Vec<Event>, CallError> {
    todo!()
}
