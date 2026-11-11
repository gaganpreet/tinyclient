//! Attachments: the address to download one, and uploads. Built in a later stage.

use super::http::{Api, CallError};
use crate::adapters::Context;

/// The address an attachment can be downloaded from.
pub fn attachment_url(_api: &Api, _ctx: &Context, _token: &str) -> Result<String, CallError> {
    todo!()
}
