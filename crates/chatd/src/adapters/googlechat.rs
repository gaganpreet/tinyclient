//! Google Chat (spaces, group conversations and direct messages), for personal Google accounts
//! and Workspace accounts, with the cookies of a real browser sign-in and the services the Chat
//! web client itself uses. One adapter is one Google account.
//!
//! Not built yet. This file and the files under `googlechat/` hold the signatures the parts are
//! built against, so they can be written side by side. Until the parts are joined here, `start`
//! refuses, `supported` is false and the shell does not offer the network, so no user reaches a
//! stub.

// The parts below are not called from here until they are joined, so the compiler would call
// every one of them dead. Each `allow` goes when its module is used.
#[allow(dead_code, reason = "not called until the adapter is joined")]
mod arrays;
#[allow(dead_code, reason = "not called until the adapter is joined")]
mod boot;
#[allow(dead_code, reason = "not called until the adapter is joined")]
mod channel;
#[allow(dead_code, reason = "not called until the adapter is joined")]
mod convert;
#[allow(dead_code, reason = "not called until the adapter is joined")]
mod http;
#[allow(dead_code, reason = "not called until the adapter is joined")]
mod ids;
#[allow(dead_code, reason = "not called until attachments are built")]
mod media;
#[allow(dead_code, reason = "not called until the adapter is joined")]
mod people;
#[allow(dead_code, reason = "not called until the adapter is joined")]
mod schema;
#[allow(dead_code, reason = "not called until the adapter is joined")]
mod send;
#[allow(dead_code, reason = "not called until the adapter is joined")]
mod session;
pub mod signin;
#[allow(dead_code, reason = "not called until the adapter is joined")]
mod sync;
#[allow(dead_code, reason = "not called until the adapter is joined")]
mod wire;

use super::{Command, Context, Signed};
use std::sync::mpsc::Receiver;

/// Said wherever a user could reach the network before it works.
const NOT_BUILT: &str = "Google Chat is not built yet";

pub fn supported() -> bool {
    false
}

/// The accounts in a stored session. None can be stored yet, so any session is refused.
pub fn accounts(_session: &str) -> Result<Vec<Signed>, String> {
    Err(NOT_BUILT.into())
}

/// Nothing is kept for an account that cannot have signed in.
pub fn without(_session: &str, _account: &str) -> Option<String> {
    None
}

/// Refuses with plain words, so a stray session or request never runs a stub.
pub fn start(_ctx: Context, _session: &str, _inbox: Receiver<Command>) -> Result<(), String> {
    Err(NOT_BUILT.into())
}
