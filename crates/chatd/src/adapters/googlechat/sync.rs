//! The conversation listing into the tree and the unread counts, and the repair after a lost
//! channel session. Nothing here crawls: each call is one bounded page the user's view needs.
//!
//! The listing is `paginated_world`'s flat item list (field 4), which holds every conversation of
//! the account (live findings V12: 8 entries, every conversation, while each section response
//! held none). The page itself carries a copy (`dfe.w.pw` in `ds:0`, V1), so the first listing
//! costs no call. A later refresh asks for the browser's four-section form, not its 33 sections.
//!
//! The tree: one Space per account, named after the network, with a "Spaces" group for named
//! spaces and one `GroupKind::Directs` group for DMs and group conversations, as a Slack
//! workspace keeps its DMs (docs/architecture.md, "Trees"). Each group is newest first, as the
//! web client lists them. Left out, as the web client leaves them out: hidden (read state
//! field 9 set), blocked (15), and a row whose field 16 is set to anything but 2 (2 is the value
//! for a conversation the user is in; other values: not seen in our captures).
//!
//! Field numbers are the spec's (§6.1 to §6.3), read here straight off the positional array so
//! the listing is decoded once and the parsed value dropped at once (bounded memory).

use super::arrays::{self, Fault};
use super::boot::{self, Registration};
use super::http::{Api, CallError};
use super::ids;
use super::schema::{self, ConversationRef, UserRef};
use crate::adapters::{Command, Context};
use crate::store::{ConversationRow, Filing, SpaceRow};
use protocol::{ConversationKind, Group, GroupKind};
use serde_json::Value;
use std::time::Duration;

/// The tag of a `paginated_world` reply (V4, V12).
const WORLD: &str = "dfe.w.pw";
/// The Space's two groups.
pub const SPACES: &str = "spaces";
pub const DIRECTS: &str = "directs";
/// The Space's name: one Space per account, so the network's name is enough.
const SPACE_NAME: &str = "Google Chat";
/// The most rows one listing writes. Far above an account's real list; it bounds a broken one.
const MOST: usize = 2000;
/// Names are cut to this many characters.
const NAME: usize = 200;
/// How long a 429 on the listing waits, when nothing says.
const LIMITED: Duration = Duration::from_secs(30);

/// What a listing gave besides the tree: what later calls need from it.
#[derive(Debug, Default)]
pub struct Listed {
    /// 1:1 DM partners the listing gave no name for, so the glue can ask `people` and then
    /// [`name_direct`].
    #[allow(dead_code, reason = "naming people waits on a live check (V23)")]
    pub partners: Vec<Partner>,
    /// Per stored conversation id, what `list_topics` sends back (live findings 3, C1-C2).
    pub cursors: Vec<(String, Cursor)>,
    /// The account revision (field 3): `list_topics` field 9.
    pub account_rev: Option<i64>,
    /// Conversations with unread messages, newest first: what connect may warm.
    pub unread: Vec<String>,
}

/// One conversation's place in the server's history, from its listing entry.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cursor {
    /// Entry 4.2, µs: how far the user has read. `list_topics` field 4.5 on the opening call.
    pub last_read: Option<i64>,
    /// Entry 2.1, µs: the conversation revision. `list_topics` field 10.
    pub revision: Option<i64>,
    /// Entry 3, µs: the conversation's newest activity, the end of a `catch_up_group` range
    /// (live findings 2, V11).
    pub newest: Option<i64>,
}

/// Writes the tree and the counts to the store. `inline` is the bootstrap's copy of the listing
/// (live findings V1, V12), read with no call; without it, one `paginated_world` call.
pub fn listing(api: &Api, ctx: &Context, inline: Option<&str>) -> Result<Listed, CallError> {
    let inline = inline.and_then(|text| {
        let world = arrays::parse(text, arrays::REPLY).and_then(|value| World::read(&value, &ctx.account.account));
        if world.is_none() {
            // Then the page changed shape; one call still lists the account.
            tracing::warn!("chatd: Google Chat: the conversation list in the page could not be read");
        }
        world
    });
    let world = match inline {
        Some(world) => world,
        None => fetch(api, &ctx.account.account)?,
    };
    publish(ctx, &world).map_err(|why| CallError::Dropped(format!("the conversation list was not stored: {why}")))
}

/// One DM partner, so the glue can ask `people` for names and then [`name_direct`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Partner {
    pub person: String,
    pub conversation: String,
}

/// The listing refresh that starts a repair (live findings 2, V11): `paginated_world` with field
/// 9 = 1, as the browser sends it after a reconnect. Its reply also holds a fresh registration at
/// field 10, answered so the channel's next session uses it. A 429 is not waited out here
/// (`Api::rpc_once`): the `Limiter` counts it, and the repair leaves one retry (rule 7).
pub fn renewed_listing(api: &Api, ctx: &Context) -> Result<(Listed, Option<Registration>), CallError> {
    let text = api.rpc_once(schema::PAGINATED_WORLD, None, schema::paginated_world(&api.locale(), true))?;
    let value = arrays::reply(&text).map_err(refused)?;
    drop(text);
    let fresh = boot::registration_in(&value);
    let world = World::read(&value, &ctx.account.account).ok_or_else(|| CallError::Dropped("Google Chat's conversation list could not be read".into()))?;
    drop(value);
    let listed = publish(ctx, &world).map_err(|why| CallError::Dropped(format!("the conversation list was not stored: {why}")))?;
    Ok((listed, fresh))
}

/// Asks the command thread for the newest page of the open conversation, if it is one of ours:
/// what a repair falls back on when catching up cannot cover the gap (the old design §5.6).
pub fn queue_open(ctx: &Context, open: Option<&str>) {
    if let Some(open) = open.filter(|id| ids::conversation_ref(id).is_some()) {
        let _ = ctx.commands.send(Command::Backfill(open.to_owned()));
    }
}

#[allow(dead_code, reason = "naming people waits on a live check (V23)")]
/// Names a DM after its partner once `people` knows them. Only a direct conversation already in
/// the store is renamed, and only when its name changes.
pub fn name_direct(ctx: &Context, conversation_id: &str, name: &str) -> rusqlite::Result<()> {
    let name = clean(name);
    let Some(stored) = ctx.known(conversation_id)? else {
        return Ok(());
    };
    if stored.kind != ConversationKind::Direct || name.is_empty() || stored.title == name {
        return Ok(());
    }
    let mut row = ConversationRow::new(conversation_id, stored.kind, name);
    row.space = stored.space;
    row.group = stored.group;
    row.position = stored.position;
    row.avatar = stored.avatar.map(|file| file.id);
    row.peer = stored.peer;
    row.bot = stored.bot;
    row.call = stored.call;
    // `filing: None` leaves the pin and the rest as stored.
    ctx.conversation(&row)
}

/// One one-section `paginated_world` call. Only the socket thread lists, so a 429 is not waited
/// out here (`Api::rpc_once`): the `Limiter` counts it and the socket thread waits (rule 7).
fn fetch(api: &Api, me: &str) -> Result<World, CallError> {
    let text = api.rpc_once(schema::PAGINATED_WORLD, None, schema::paginated_world(&api.locale(), false))?;
    let value = arrays::reply(&text).map_err(refused)?;
    World::read(&value, me).ok_or_else(|| CallError::Dropped("Google Chat's conversation list could not be read".into()))
}

fn refused(fault: Fault) -> CallError {
    match fault.status {
        Some(429) => CallError::Limited { retry_after: LIMITED },
        Some(401) => CallError::SignedOut("Google Chat signed this account out".into()),
        Some(status) => CallError::Refused(u16::try_from(status).unwrap_or(500), "Google Chat refused the conversation list".into()),
        None => CallError::Dropped("Google Chat's conversation list could not be read".into()),
    }
}

/// The listing as decoded: only what the tree and the counts use.
#[derive(Debug, Default)]
struct World {
    entries: Vec<Entry>,
    /// The account revision (field 3), kept for catch-up once V11 shows it.
    revision: Option<i64>,
}

#[derive(Debug)]
struct Entry {
    conversation: ConversationRef,
    /// The space's own name, or the server's computed name for an unnamed conversation.
    name: String,
    named: bool,
    /// Everyone in a DM but us.
    others: Vec<UserRef>,
    sort_us: i64,
    unread: u32,
    pinned: bool,
    cursor: Cursor,
}

impl World {
    /// `None` when this is not a listing (another tag, or no item list at all).
    fn read(value: &Value, me: &str) -> Option<World> {
        let world = message(value);
        if tag(world).is_some_and(|found| found != WORLD) {
            return None;
        }
        let items = arrays::field(world, 4)?.as_array()?;
        let revision = arrays::field(world, 3).and_then(|stamp| num(arrays::field(stamp, 1)));
        let entries = items.iter().take(MOST).filter_map(|item| Entry::read(item, me)).collect();
        Some(World { entries, revision })
    }
}

impl Entry {
    /// `None` for an entry left out of the tree, or one that cannot be read.
    fn read(item: &Value, me: &str) -> Option<Entry> {
        let conversation = conversation_ref(arrays::field(item, 1)?)?;
        let read = arrays::field(item, 4);
        let state = |f| read.and_then(|read| arrays::field(read, f));
        let hidden = num(state(9)).is_some_and(|at| at != 0);
        let blocked = yes(state(15));
        // 2: the user is in it. Absent (or 0) is taken the same way, since a field at its default
        // is not written. Other values: not seen in our captures, so left out.
        let inside = num(state(16)).is_none_or(|membership| membership == 0 || membership == 2);
        if hidden || blocked || !inside {
            return None;
        }
        let details = arrays::field(item, 37);
        let explicit = text(arrays::field(item, 5)).or_else(|| text(details.and_then(|d| arrays::field(d, 1))));
        let computed = || {
            let naming = |at: Option<&Value>| text(at.and_then(|users| arrays::field(users, 3)));
            naming(arrays::field(item, 20)).or_else(|| naming(details.and_then(|d| arrays::field(d, 3))))
        };
        let members = arrays::field(item, 6).or_else(|| details.and_then(|d| arrays::field(d, 2)));
        let others = members
            .and_then(|members| arrays::field(members, 1))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(user_ref)
            .filter(|user| user.id != me)
            .take(64)
            .collect();
        Some(Entry {
            conversation,
            named: explicit.is_some(),
            name: explicit.or_else(computed).unwrap_or_default(),
            others,
            sort_us: num(arrays::field(item, 3)).unwrap_or(0),
            unread: num(state(4)).map_or(0, |n| u32::try_from(n.max(0)).unwrap_or(u32::MAX)),
            pinned: yes(state(5)),
            cursor: Cursor {
                last_read: num(state(2)).filter(|&at| at > 0),
                revision: arrays::field(item, 2).and_then(|revision| num(arrays::field(revision, 1))).filter(|&at| at > 0),
                newest: num(arrays::field(item, 3)).filter(|&at| at > 0),
            },
        })
    }

    /// A DM with one other person is `Direct`. A DM with more, or a space with no name of its own
    /// but people to name it after, files as `Group` beside the DMs. A named space is a `Channel`.
    fn kind(&self) -> ConversationKind {
        match &self.conversation {
            ConversationRef::Dm(_) if self.others.len() > 1 => ConversationKind::Group,
            ConversationRef::Dm(_) => ConversationKind::Direct,
            ConversationRef::Space(_) if self.named => ConversationKind::Channel,
            ConversationRef::Space(_) if !self.name.is_empty() || !self.others.is_empty() => ConversationKind::Group,
            ConversationRef::Space(_) => ConversationKind::Channel,
        }
    }
}

/// Writes the Space, its tree and every row's counts, and answers the DM partners to name.
fn publish(ctx: &Context, world: &World) -> rusqlite::Result<Listed> {
    let space = ctx.account.account.clone();
    ctx.spaces(&[SpaceRow { id: space.clone(), name: SPACE_NAME.to_owned(), icon: None, position: 0 }])?;

    let mut listed: Vec<(&Entry, ConversationKind)> = world.entries.iter().map(|entry| (entry, entry.kind())).collect();
    // Spaces first, then the Directs group; each newest first.
    listed.sort_by_key(|(entry, kind)| (kind.is_direct(), std::cmp::Reverse(entry.sort_us)));
    let mut seen = std::collections::HashSet::new();
    listed.retain(|(entry, _)| seen.insert(ids::conversation_id(&entry.conversation)));

    let mut rows = Vec::with_capacity(listed.len());
    let mut partners = Vec::new();
    let mut pins = 0;
    for (position, (entry, kind)) in listed.iter().enumerate() {
        let id = ids::conversation_id(&entry.conversation);
        let partner = entry.others.first().filter(|_| *kind == ConversationKind::Direct);
        let title = match clean(&entry.name) {
            name if !name.is_empty() => name,
            // A DM's partner is named by `people`; until then keep the name it had.
            _ => ctx.known(&id)?.map(|stored| stored.title).filter(|title| !title.is_empty()).unwrap_or_else(|| {
                match kind {
                    ConversationKind::Direct => "Direct message",
                    ConversationKind::Group => "Group conversation",
                    _ => "Space",
                }
                .to_owned()
            }),
        };
        let mut row = ConversationRow::new(&id, *kind, title);
        row.space = Some(space.clone());
        row.group = Some(if kind.is_direct() { DIRECTS } else { SPACES }.to_owned());
        row.position = position as i32;
        if let Some(partner) = partner {
            row.bot = partner.bot;
            row.peer = (!partner.bot).then(|| ids::person_id(partner));
            if entry.name.is_empty() {
                partners.push(Partner { person: ids::person_id(partner), conversation: id.clone() });
            }
        }
        let pin = entry.pinned.then(|| {
            pins += 1;
            pins - 1
        });
        row.filing = Some(Filing { pin, ..Filing::default() });
        rows.push(row);
    }
    let used = |group: &str| rows.iter().any(|row| row.group.as_deref() == Some(group));
    let mut groups = Vec::new();
    if used(SPACES) {
        groups.push(Group::new(SPACES, "Spaces", 0));
    }
    if used(DIRECTS) {
        groups.push(Group { kind: GroupKind::Directs, ..Group::new(DIRECTS, "Direct messages", 1) });
    }
    ctx.tree(&space, &groups, &rows)?;
    drop(rows);

    for (entry, _) in &listed {
        let id = ids::conversation_id(&entry.conversation);
        // The listing has a read time, not a message: with nothing unread, the newest message
        // stored is read, so a badge cleared on another device clears here too.
        let read = if entry.unread == 0 { ctx.newest(&id)? } else { None };
        ctx.counts(&id, entry.unread, 0, read.as_deref(), entry.sort_us.max(0) / 1_000_000)?;
    }
    if let Some(revision) = world.revision {
        ctx.set_note("account_rev", &revision.to_string());
    }
    let cursors = listed.iter().map(|(entry, _)| (ids::conversation_id(&entry.conversation), entry.cursor)).collect();
    let mut unread: Vec<&Entry> = listed.iter().map(|(entry, _)| *entry).filter(|entry| entry.unread > 0).collect();
    unread.sort_by_key(|entry| std::cmp::Reverse(entry.sort_us));
    let unread = unread.iter().map(|entry| ids::conversation_id(&entry.conversation)).collect();
    Ok(Listed { partners, cursors, account_rev: world.revision, unread })
}

/// A reply may come as the message or wrapped in one more array (`[["dfe.w.pw", …]]`, V4).
fn message(value: &Value) -> &Value {
    match value.as_array().and_then(|items| items.first()) {
        Some(inner) if tag(inner).is_some() => inner,
        _ => value,
    }
}

fn tag(value: &Value) -> Option<&str> {
    value.as_array()?.first()?.as_str().filter(|tag| *tag == "er" || tag.starts_with("dfe."))
}

/// A conversation ref: a DM when field 3 is set, else a space (spec §6.3). Wire ids are bare.
fn conversation_ref(conversation: &Value) -> Option<ConversationRef> {
    let id = |at: Option<&Value>| text(at.and_then(|inner| arrays::field(inner, 1))).filter(|id| ids::bare(id));
    if let Some(dm) = id(arrays::field(conversation, 3)) {
        return Some(ConversationRef::Dm(dm));
    }
    id(arrays::field(conversation, 1)).map(ConversationRef::Space)
}

/// A user ref: 1 numeric id, 2 kind (1 is a bot) (spec §6.3).
fn user_ref(user: &Value) -> Option<UserRef> {
    let id = match arrays::field(user, 1)? {
        Value::String(id) => id.clone(),
        Value::Number(id) => id.to_string(),
        _ => return None,
    };
    ids::account(&id).then(|| UserRef { id, bot: num(arrays::field(user, 2)) == Some(1) })
}

/// An int written as a number or a decimal string (V4).
fn num(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        Value::Bool(b) => Some(i64::from(*b)),
        _ => None,
    }
}

/// A bool written as `true`/`false` or `1`/`0` (V4).
fn yes(value: Option<&Value>) -> bool {
    num(value).is_some_and(|n| n != 0)
}

fn text(value: Option<&Value>) -> Option<String> {
    let name = clean(value?.as_str()?);
    (!name.is_empty()).then_some(name)
}

/// One line, no control characters, at most [`NAME`] characters.
fn clean(name: &str) -> String {
    name.chars().filter(|c| !c.is_control()).take(NAME).collect::<String>().trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::local;
    use crate::hub::Hub;
    use crate::store::Store;
    use protocol::{AccountKey, Network};
    use serde_json::json;
    use std::sync::Arc;

    const ME: &str = "100000000000000000001";
    const ADA: &str = "1000000001";
    const BEA: &str = "1000000002";
    const CAL: &str = "1000000003";
    const BOT: &str = "1000000009";
    const HOUR: i64 = 3_600_000_000;
    const NOW: i64 = 1_762_000_000_000_000;

    fn ctx() -> Context {
        let hub = Arc::new(Hub::new(Store::open(std::path::Path::new(":memory:")).expect("store")));
        let account = AccountKey { network: Network::GoogleChat, account: ME.to_owned() };
        let (adapter, ctx, inbox) = local(account, hub);
        // Kept alive for the test, so a queued command does not fail.
        std::mem::forget((adapter, inbox));
        ctx
    }

    /// A positional message: field n at element n - 1, nulls between.
    fn msg(fields: &[(u32, Value)]) -> Value {
        let last = fields.iter().map(|(f, _)| *f).max().unwrap_or(0) as usize;
        let mut items = vec![Value::Null; last];
        for (f, value) in fields {
            items[*f as usize - 1] = value.clone();
        }
        Value::Array(items)
    }

    fn user(id: &str, kind: i64) -> Value {
        json!([id, kind])
    }

    fn space(id: &str) -> Value {
        json!([[id]])
    }

    fn dm(id: &str) -> Value {
        json!([null, null, [id]])
    }

    fn read(fields: &[(u32, Value)]) -> Value {
        msg(fields)
    }

    fn entry(conversation: Value, sort: i64, state: Value, more: &[(u32, Value)]) -> Value {
        let mut fields = vec![(1, conversation), (2, json!([sort.to_string()])), (3, json!(sort.to_string())), (4, state)];
        fields.extend_from_slice(more);
        msg(&fields)
    }

    fn members(ids: &[(&str, i64)]) -> Value {
        msg(&[(1, Value::Array(ids.iter().map(|(id, kind)| user(id, *kind)).collect()))])
    }

    fn world(entries: Vec<Value>) -> String {
        let mut page = vec![json!(WORLD)];
        page.extend(msg(&[(1, json!([["dfe.w.ws"]])), (2, json!("Zz0fake000000")), (3, json!([NOW.to_string()])), (4, Value::Array(entries))]).as_array().unwrap().clone());
        Value::Array(page).to_string()
    }

    fn inside(unread: i64) -> Value {
        read(&[(2, json!((NOW - HOUR).to_string())), (4, json!(unread)), (16, json!(2))])
    }

    fn the_world() -> String {
        world(vec![
            // A named space, older.
            entry(space("AAAAfake02"), NOW - 5 * HOUR, inside(3), &[(37, msg(&[(1, json!("Fernhill Collective"))]))]),
            // A newer named space, its name at field 5, pinned.
            entry(space("AAAAfake03"), NOW - HOUR, read(&[(4, json!("0")), (5, json!(1))]), &[(5, json!("Orchard Notes"))]),
            // A DM with Ada; no name in the listing.
            entry(dm("AAAAfake01"), NOW - 2 * HOUR, inside(1), &[(6, members(&[(ME, 0), (ADA, 0)]))]),
            // A group DM, named by the server's computed name.
            entry(dm("AAAAfake04"), NOW, inside(0), &[(6, members(&[(ME, 0), (BEA, 0), (CAL, 0)])), (20, msg(&[(3, json!("Bea, Cal"))]))]),
            // A DM with a bot, members only under field 37.
            entry(dm("AAAAfake05"), NOW - 3 * HOUR, inside(0), &[(37, msg(&[(2, members(&[(BOT, 1), (ME, 0)]))]))]),
            // Left out: hidden, blocked, and two values of field 16 other than 2 (invented).
            entry(dm("AAAAfake06"), NOW, read(&[(9, json!(NOW.to_string()))]), &[(6, members(&[(ME, 0), (BEA, 0)]))]),
            entry(dm("AAAAfake07"), NOW, read(&[(15, json!(true))]), &[(6, members(&[(ME, 0), (CAL, 0)]))]),
            entry(space("AAAAfake08"), NOW, read(&[(16, json!(1))]), &[(5, json!("Elsewhere Room"))]),
            entry(space("AAAAfake09"), NOW, read(&[(16, json!(3))]), &[(5, json!("Gone Room"))]),
            // Not one of ours: an id with a character we never store.
            entry(space("AAAA/fake"), NOW, inside(0), &[(5, json!("Odd"))]),
        ])
    }

    fn inline(ctx: &Context, text: &str) -> Vec<Partner> {
        let value = arrays::parse(text, arrays::REPLY).expect("parses");
        let world = World::read(&value, &ctx.account.account).expect("a listing");
        publish(ctx, &world).expect("stored").partners
    }

    fn tree(ctx: &Context) -> crate::store::Tree {
        ctx.hub.store().tree(&ctx.key(ME), 0, 100).unwrap().expect("the space")
    }

    #[test]
    fn the_inline_listing_becomes_one_space_with_spaces_then_directs() {
        let ctx = ctx();
        let partners = inline(&ctx, &the_world());
        let spaces = ctx.hub.store().spaces(Some(Network::GoogleChat)).unwrap();
        assert_eq!(spaces.len(), 1);
        assert_eq!(spaces[0].name, "Google Chat");

        let tree = tree(&ctx);
        let groups: Vec<(&str, &str, GroupKind)> = tree.groups.iter().map(|g| (g.id.as_str(), g.name.as_str(), g.kind)).collect();
        assert_eq!(groups, [("spaces", "Spaces", GroupKind::Section), ("directs", "Direct messages", GroupKind::Directs)]);
        let rows: Vec<(&str, &str, ConversationKind, Option<&str>)> =
            tree.conversations.iter().map(|c| (c.key.id.as_str(), c.title.as_str(), c.kind, c.group.as_deref())).collect();
        assert_eq!(
            rows,
            [
                ("s.AAAAfake03", "Orchard Notes", ConversationKind::Channel, Some("spaces")),
                ("s.AAAAfake02", "Fernhill Collective", ConversationKind::Channel, Some("spaces")),
                ("d.AAAAfake04", "Bea, Cal", ConversationKind::Group, Some("directs")),
                ("d.AAAAfake01", "Direct message", ConversationKind::Direct, Some("directs")),
                ("d.AAAAfake05", "Direct message", ConversationKind::Direct, Some("directs")),
            ]
        );
        let ada = &tree.conversations[3];
        assert_eq!((ada.peer.as_deref(), ada.bot), (Some(ADA), false));
        let bot = &tree.conversations[4];
        assert_eq!((bot.peer.as_deref(), bot.bot), (None, true));
        assert_eq!(tree.conversations[0].pin, Some(0), "pinned in Google Chat");
        assert_eq!(tree.conversations[1].pin, None);
        assert_eq!(
            partners,
            [
                Partner { person: ADA.into(), conversation: "d.AAAAfake01".into() },
                Partner { person: BOT.into(), conversation: "d.AAAAfake05".into() },
            ]
        );
    }

    #[test]
    fn counts_and_order_come_from_the_listing() {
        let ctx = ctx();
        inline(&ctx, &the_world());
        let fernhill = ctx.known("s.AAAAfake02").unwrap().unwrap();
        assert_eq!((fernhill.unread, fernhill.updated), (3, (NOW - 5 * HOUR) / 1_000_000));
        let ada = ctx.known("d.AAAAfake01").unwrap().unwrap();
        assert_eq!(ada.unread, 1);
        assert_eq!(ctx.known("s.AAAAfake03").unwrap().unwrap().unread, 0);
        assert_eq!(ctx.note("account_rev").as_deref(), Some(NOW.to_string().as_str()));
    }

    #[test]
    fn hidden_blocked_and_outside_conversations_are_left_out() {
        let ctx = ctx();
        inline(&ctx, &the_world());
        for id in ["d.AAAAfake06", "d.AAAAfake07", "s.AAAAfake08", "s.AAAAfake09"] {
            assert!(ctx.known(id).unwrap().is_none(), "{id}");
        }
        // A conversation hidden since the last listing goes from the tree.
        let again = world(vec![entry(space("AAAAfake02"), NOW, read(&[(9, json!(NOW.to_string()))]), &[(5, json!("Fernhill Collective"))])]);
        inline(&ctx, &again);
        assert!(ctx.known("s.AAAAfake02").unwrap().is_none());
    }

    #[test]
    fn a_dm_keeps_the_name_people_gave_it_and_name_direct_renames_it() {
        let ctx = ctx();
        inline(&ctx, &the_world());
        name_direct(&ctx, "d.AAAAfake01", "Ada Example").unwrap();
        assert_eq!(ctx.known("d.AAAAfake01").unwrap().unwrap().title, "Ada Example");
        // Only a direct conversation is renamed.
        name_direct(&ctx, "s.AAAAfake02", "Not This").unwrap();
        assert_eq!(ctx.known("s.AAAAfake02").unwrap().unwrap().title, "Fernhill Collective");
        name_direct(&ctx, "d.AAAAfake99", "Nobody").unwrap();
        // The next listing has no name for the DM: the one people gave it stays.
        inline(&ctx, &the_world());
        let ada = ctx.known("d.AAAAfake01").unwrap().unwrap();
        assert_eq!((ada.title.as_str(), ada.peer.as_deref()), ("Ada Example", Some(ADA)));
    }

    #[test]
    fn an_unnamed_space_with_people_files_as_a_group_beside_the_dms() {
        let ctx = ctx();
        let text = world(vec![
            entry(space("AAAAfake10"), NOW, inside(0), &[(37, msg(&[(3, msg(&[(3, json!("Ada, Bea"))]))]))]),
            entry(space("AAAAfake11"), NOW - HOUR, inside(0), &[]),
        ]);
        inline(&ctx, &text);
        let group = ctx.known("s.AAAAfake10").unwrap().unwrap();
        assert_eq!((group.title.as_str(), group.kind, group.group.as_deref()), ("Ada, Bea", ConversationKind::Group, Some("directs")));
        let bare = ctx.known("s.AAAAfake11").unwrap().unwrap();
        assert_eq!((bare.title.as_str(), bare.kind), ("Space", ConversationKind::Channel));
    }

    #[test]
    fn elided_entries_and_a_wrapped_reply_read_the_same() {
        let ctx = ctx();
        let elided = format!(r#"[["{WORLD}",,,["{NOW}"],[[[["AAAAfake02"]],,"{NOW}",[,,,2],"Fernhill Collective"]]]]"#);
        inline(&ctx, &elided);
        let row = ctx.known("s.AAAAfake02").unwrap().unwrap();
        assert_eq!((row.title.as_str(), row.unread), ("Fernhill Collective", 2));
    }

    #[test]
    fn what_is_not_a_listing_is_refused_and_leaves_the_tree_alone() {
        for text in [r#"["dfe.t.lt",[]]"#, r#"["dfe.w.pw",null,null,null]"#, r#"["er",null,null,null,403]"#, "[]"] {
            let value = arrays::parse(text, arrays::REPLY).unwrap();
            assert!(World::read(&value, ME).is_none(), "{text}");
        }
        // An empty item list is an empty account, not an error.
        let value = arrays::parse(&world(vec![]), arrays::REPLY).unwrap();
        assert!(World::read(&value, ME).is_some_and(|world| world.entries.is_empty()));
    }

    #[test]
    fn a_broken_list_is_cut_at_the_cap() {
        let ctx = ctx();
        let many = (0..MOST + 5).map(|n| entry(space(&format!("AAAAfake{n:05}")), NOW - n as i64, inside(0), &[(5, json!("Room"))])).collect();
        inline(&ctx, &world(many));
        assert_eq!(tree(&ctx).total as usize, MOST);
    }

    #[test]
    fn names_are_one_bounded_line() {
        assert_eq!(clean("  Fern\nhill\u{7}  "), "Fernhill");
        assert_eq!(clean(&"a".repeat(500)).len(), NAME);
    }

    #[test]
    fn the_listing_gives_each_conversations_cursor_and_the_unread_newest_first() {
        let ctx = ctx();
        let value = arrays::parse(&the_world(), arrays::REPLY).unwrap();
        let world = World::read(&value, &ctx.account.account).unwrap();
        let listed = publish(&ctx, &world).unwrap();
        assert_eq!(listed.account_rev, Some(NOW));
        let fernhill = listed.cursors.iter().find(|(id, _)| id == "s.AAAAfake02").map(|(_, cursor)| *cursor).unwrap();
        assert_eq!((fernhill.last_read, fernhill.revision), (Some(NOW - HOUR), Some(NOW - 5 * HOUR)));
        assert!(fernhill.newest.is_some());
        assert!(listed.unread.contains(&"s.AAAAfake02".to_owned()));
        assert!(!listed.unread.contains(&"s.AAAAfake03".to_owned()), "nothing unread there");
    }

    #[test]
    fn a_fault_becomes_the_matching_error() {
        assert_eq!(refused(Fault { status: Some(429), code: None }), CallError::Limited { retry_after: LIMITED });
        assert!(matches!(refused(Fault { status: Some(401), code: None }), CallError::SignedOut(_)));
        assert!(matches!(refused(Fault { status: Some(403), code: Some(7) }), CallError::Refused(403, _)));
        assert!(matches!(refused(Fault { status: None, code: None }), CallError::Dropped(_)));
    }

    #[test]
    fn repair_asks_for_the_open_conversation_only_when_it_is_ours() {
        let hub = Arc::new(Hub::new(Store::open(std::path::Path::new(":memory:")).expect("store")));
        let account = AccountKey { network: Network::GoogleChat, account: ME.to_owned() };
        let (_adapter, ctx, inbox) = local(account, hub);
        queue_open(&ctx, Some("d.AAAAfake01"));
        queue_open(&ctx, Some("C0FAKE"));
        queue_open(&ctx, None);
        let queued: Vec<String> = inbox.try_iter().map(|command| match command {
            Command::Backfill(id) => id,
            _ => "other".into(),
        }).collect();
        assert_eq!(queued, ["d.AAAAfake01"]);
    }
}
