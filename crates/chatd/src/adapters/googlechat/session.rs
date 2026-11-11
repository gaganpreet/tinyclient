//! The stored session: the signed-in accounts with their cookies, and the user agent and locale of
//! the browser they came from.

use std::collections::BTreeMap;

#[derive(Debug, Clone, Default)]
pub struct Saved {
    pub accounts: Vec<Account>,
}

#[derive(Debug, Clone, Default)]
pub struct Account {
    /// The numeric Google account id. It is the tinyclient account id too.
    pub id: String,
    pub name: String,
    pub email: String,
    pub cookies: BTreeMap<String, String>,
    pub user_agent: String,
    /// The browser's language, such as `en`. It goes in `Accept-Language` and in the request
    /// header's field 4, which must agree (live findings V3).
    pub locale: String,
}

pub fn parse(_text: &str) -> Result<Saved, String> {
    todo!()
}

/// The `Cookie` header for a request to Google Chat.
pub fn cookie_header(_account: &Account) -> String {
    todo!()
}

/// Takes in the cookies a response set. True when any changed, so the session is saved again. A
/// cookie set with `Max-Age=0` or an `Expires` in the past is removed, and one for a `Domain`
/// other than `chat.google.com` or `.google.com` is ignored.
pub fn merge_set_cookie(_account: &mut Account, _headers: &[&str]) -> bool {
    todo!()
}
