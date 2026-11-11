//! The bootstrap fetch, `rpc(method, space, body)`, error classes and the pacing shared by every
//! call. One `Api` is shared by the socket thread and the command thread, so everything it
//! changes (the XSRF token, the call counter `c`, the cookies) sits behind a lock or an atomic.

use super::boot::Boot;
use super::session;
use std::time::Duration;

/// One account's connection to Google Chat. Its fields are added with the transport.
pub struct Api {}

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
    /// The channel session is gone (400 Unknown SID, 404, or a refused `gsessionid`). Start a new
    /// one at once: this is not a backoff.
    Restart(String),
}

impl Api {
    /// `base` replaces `https://chat.google.com` in tests.
    pub fn new(_account: &session::Account, _base: &str) -> Api {
        todo!()
    }

    pub fn base(&self) -> &str {
        todo!()
    }

    /// `GET /` (live findings V1). `SignedOut` for Google's sign-in page and `NeedsAttention` for
    /// any other page that is not Chat. It takes the new XSRF token and starts the counter `c`
    /// again at 1.
    pub fn bootstrap(&self) -> Result<Boot, CallError> {
        todo!()
    }

    /// Calls `/u/0/api/<method>?c=<n>` and answers with the reply's text. Both are positional JSON
    /// arrays (V3, V4): the body is the request's JSON text, and the reply starts with `)]}'`, for
    /// `arrays::reply`. `space` is the bare conversation id, sent as `x-goog-chat-space-id` on
    /// calls about one conversation.
    pub fn rpc(&self, _method: &str, _space: Option<&str>, _body: String) -> Result<String, CallError> {
        todo!()
    }

    /// The headers every request to Google carries as the browser would (user agent, cookie,
    /// Accept-Language, Origin, Referer), for the channel's own requests.
    pub fn browser_headers(&self) -> Vec<(&'static str, String)> {
        todo!()
    }

    /// Takes in a response's Set-Cookie values and marks the session to be saved when any changed.
    pub fn absorb(&self, _set_cookie: &[&str]) {
        todo!()
    }
}
