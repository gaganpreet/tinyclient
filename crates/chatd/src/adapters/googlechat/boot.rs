//! The bootstrap page, `GET https://chat.google.com/` (live findings V1). Its `WIZ_global_data`
//! gives the XSRF token (`SMqcke`), the app (`qwAQke`), our numeric account id (`S06Grb`) and the
//! build (`cfb2h`). Its `AF_initDataCallback` block `ds:0` holds the first conversation listing
//! (`dfe.w.pw`) and the realtime registration (`dfe.cr.rr`, V5), so connecting costs no listing
//! call and no register call.
//!
//! The page is JavaScript, not JSON: the parser finds each key and reads the JSON value after it
//! with `arrays::parse`. Only the text of the listing is kept, and only until the first listing
//! is written.

/// What a Chat page gives.
#[derive(Debug, Clone, Default)]
pub struct Boot {
    /// `SMqcke`, sent as `X-Framework-Xsrf-Token` on every `/api` call.
    pub xsrf: String,
    /// `S06Grb`, the numeric account id.
    pub account_id: String,
    /// `cfb2h`, kept only for logs.
    pub build: String,
    /// The text of the `dfe.w.pw` array in `ds:0`, if the page had it.
    pub world: Option<String>,
    /// The `dfe.cr.rr` record in `ds:0`, if the page had it.
    pub registration: Option<Registration>,
}

/// The realtime registration, its fields in the order `dfe.cr.rr` holds them (V5).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Registration {
    /// A UUID.
    pub id: String,
    /// `/punctual/prod-dynamite-<region>/user-targeted-changes`.
    pub path: String,
    pub topics: Vec<String>,
    /// When it was made: seconds and nanoseconds.
    pub created: (i64, i32),
    /// How long it lives, in seconds (3600 in the capture).
    pub ttl_s: i64,
    /// 32 hex characters, named in chooseServer and in the events watch.
    pub handle: String,
    /// Assumed to be the punctual `key=` (design §8 L1).
    pub key: String,
}

/// What the page turned out to be.
#[derive(Debug, Clone)]
pub enum Page {
    /// Google Chat, signed in.
    Chat(Boot),
    /// Google's sign-in page (`qwAQke == AccountsSignInUi`): the cookies no longer sign in.
    SignIn,
    /// Anything else, such as a verify-it's-you page: the user must act in a browser.
    Challenge,
}

/// Reads the page. An error is a Chat page missing what it must have, such as the XSRF token.
pub fn parse(_html: &str) -> Result<Page, String> {
    todo!()
}
