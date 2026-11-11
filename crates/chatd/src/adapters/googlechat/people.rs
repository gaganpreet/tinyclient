//! Names and avatars for the people the user can see, asked for in small batches.

use super::http::{Api, CallError};
use crate::adapters::Context;

/// Looks up these people and writes them to the store. Only ids on screen are asked for.
pub fn members(_api: &Api, _ctx: &Context, _ids: &[String]) -> Result<(), CallError> {
    todo!()
}
