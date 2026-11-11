//! The bootstrap page and its XSRF token, `rpc(method, body)`, response decoding, error classes
//! and the pacing shared by every call.

use crate::adapters::Failure;
use std::time::Duration;

/// One account's connection to Google Chat. Its fields are added with the transport.
pub struct Api {}

/// What the bootstrap page gives. Its fields are added with the transport.
#[derive(Debug, Clone, Default)]
pub struct Boot {}

/// Why a call did not answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallError {
    /// The cookies no longer sign in. The user must sign in again.
    SignedOut(String),
    /// Google wants the user to do something in a browser first.
    NeedsAttention(String),
    /// Too many calls. Wait this long, then try again.
    Limited { retry_after: Duration },
    /// The connection failed. Try again later.
    Dropped(String),
    /// The server refused this call, with its status.
    Refused(u16, String),
}

impl Api {
    pub fn bootstrap(&mut self) -> Result<Boot, Failure> {
        todo!()
    }

    /// Calls `/api/<method>` and answers with the reply's text. Both are positional JSON arrays
    /// (live findings V4): the body is the request's JSON text, and the reply starts with `)]}'`
    /// and a type tag, for `arrays::parse` with `arrays::REPLY`.
    pub fn rpc(&self, _method: &str, _body: Vec<u8>) -> Result<Vec<u8>, CallError> {
        todo!()
    }
}
