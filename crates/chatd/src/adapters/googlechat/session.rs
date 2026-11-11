//! The stored session: the signed-in accounts with their cookies and the browser's user agent.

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
}

pub fn parse(_text: &str) -> Result<Saved, String> {
    todo!()
}

/// The `Cookie` header for a request to Google Chat.
pub fn cookie_header(_account: &Account) -> String {
    todo!()
}

/// Takes in the cookies a response set. True when any changed, so the session is saved again.
pub fn merge_set_cookie(_account: &mut Account, _headers: &[&str]) -> bool {
    todo!()
}
