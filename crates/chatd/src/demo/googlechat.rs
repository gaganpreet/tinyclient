//! The demo's Google Chat account, Ada Example: one Space named "Google Chat" with the spaces in
//! one group and the direct messages in another, as the adapter lays them out
//! (`adapters/googlechat/sync.rs`). Only what the adapter carries today: text, read marks and
//! unread counts. No reactions, no edits, no files, no presence and no calls.
//!
//! "Fernhill Collective" is a flat space. "Garden Plans" is a threaded space with two threads;
//! the adapter shows a thread's replies in the space itself, in time order, so they are plain
//! messages here too. The direct message with Sam Example has 2 unread.

use super::{Fallible, Listed, Seeder, Who};
use crate::store::{ConversationRow, SpaceRow};
use protocol::{AccountKey, CallSupport, Capabilities, ConversationKind, Group, GroupKind, Key, Network, Presence, Relation};
use ConversationKind::{Channel, Direct};
use Presence::Unknown;
use Relation::Contact;

/// Our account id, as the Chat page names it (`S06Grb`, live findings V1): a number.
pub const ME: &str = "1000000001";
const FERNHILL: &str = "s.AAAAfake01";
const GARDEN: &str = "s.AAAAfake02";
/// The adapter's group ids (`sync::SPACES`, `sync::DIRECTS`).
const SPACES: &str = "spaces";
const DIRECTS: &str = "directs";

pub fn account() -> AccountKey {
    AccountKey {
        network: Network::GoogleChat,
        account: ME.to_owned(),
    }
}

/// The adapter reads no presence and no status, so every person is just a contact.
const PEOPLE: &[Listed] = &[
    ("Sam Example", "", Unknown, "", Contact),
    ("Bo Example", "", Unknown, "", Contact),
    ("Cal Example", "", Unknown, "", Contact),
];
const SAM: usize = 0;
const BO: usize = 1;
const CAL: usize = 2;

pub fn seed(s: &mut Seeder) -> Fallible<Who> {
    let account = account();
    s.store.set_account(&account, "Ada Example", "ada@example.invalid")?;
    let me = Who {
        id: ME.to_owned(),
        name: "Ada Example".to_owned(),
        avatar: Some(s.avatar(&account, "googlechat-avatar-me", "Ada Example")?),
        bot: false,
        me: true,
    };
    s.myself(&account, &me)?;
    let cast = s.people(&account, "googlechat-", PEOPLE)?;
    // Text only, as the adapter tells the shell.
    s.capabilities.push((account.clone(), Capabilities { max_file_bytes: 0, ..Capabilities::default() }));

    // One Space for the account, named as the adapter names it, under the account's own id.
    s.store.replace_spaces(&account, &[SpaceRow { id: ME.to_owned(), name: "Google Chat".to_owned(), icon: None, position: 0 }])?;
    let row = |id: &str, kind: ConversationKind, title: &str, group: &str, position: i32| ConversationRow {
        space: Some(ME.to_owned()),
        group: Some(group.to_owned()),
        position,
        // Meet calls open in the browser; the adapter offers none.
        call: CallSupport::None,
        ..ConversationRow::new(id, kind, title)
    };
    let sam = &cast[SAM];
    // Named by the person, as the demo's adapter names a direct message it is asked to open.
    let sam_dm = format!("d.{}", sam.id);
    let rows = [
        row(GARDEN, Channel, "Garden Plans", SPACES, 0),
        row(FERNHILL, Channel, "Fernhill Collective", SPACES, 1),
        ConversationRow {
            avatar: sam.avatar.as_ref().map(|file| file.id.clone()),
            peer: Some(sam.id.clone()),
            ..row(&sam_dm, Direct, &sam.name, DIRECTS, 2)
        },
    ];
    let groups = [
        Group::new(SPACES, "Spaces", 0),
        Group { kind: GroupKind::Directs, ..Group::new(DIRECTS, "Direct messages", 1) },
    ];
    s.store.replace_tree(&Key::new(&account, ME), &groups, &rows)?;

    // A flat space: one conversation, read up to our own last message.
    let fernhill = Key::new(&account, FERNHILL);
    let said = s.script(&fernhill, &cast, &me, &[
        (SAM, 300, "Morning, all. The seed swap is on Saturday."),
        (BO, 290, "I can bring the folding tables."),
        (usize::MAX, 280, "Great, see you there."),
    ])?;
    s.counts(&fernhill, 0, 0, Some(&said[2]))?;

    // A threaded space: two threads, each a first message and its replies.
    let garden = Key::new(&account, GARDEN);
    let said = s.script(&garden, &cast, &me, &[
        (CAL, 240, "Where should the raised beds go?"),
        (usize::MAX, 230, "Along the south fence gets the most sun."),
        (CAL, 225, "South fence it is."),
        (BO, 120, "Compost rota for November: who can take a week?"),
        (SAM, 110, "I'll take the first two weeks."),
    ])?;
    s.counts(&garden, 0, 0, Some(&said[4]))?;

    // A direct message with 2 unread.
    let direct = Key::new(&account, sam_dm);
    let said = s.script(&direct, &cast, &me, &[
        (usize::MAX, 50, "Are you coming on Saturday?"),
        (SAM, 12, "Yes, with the seed packets."),
        (SAM, 11, "And a flask of tea."),
    ])?;
    s.counts(&direct, 2, 0, Some(&said[0]))?;
    Ok(me)
}
