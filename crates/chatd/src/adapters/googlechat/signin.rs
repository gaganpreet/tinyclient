//! The sign-in sheet: a Google sign-in in a browser, then the account is read and saved.

use crate::hub::Hub;
use protocol::{AccountKey, SignInInput, SignInStep};
use std::sync::Arc;

pub type Adopt = Box<dyn Fn(&str) -> Result<Vec<AccountKey>, String> + Send + Sync>;

/// Refuses until sign-in is built, so a request from an old or stray shell never runs a stub.
pub fn step(_hub: &Arc<Hub>, _input: Option<SignInInput>, _adopt: Adopt) -> Result<SignInStep, String> {
    Err(super::NOT_BUILT.into())
}

/// Nothing is running to cancel yet.
pub fn cancel() {}
