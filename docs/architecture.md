# Architecture

How the processes fit together and who may edit what. The contract itself is the code in
`crates/protocol`; this file is the map.

## Processes, and what each may never do

| Process | Does | Never |
|---|---|---|
| `chatd` | Always on, one per support directory (`chatd.lock`). Answers its socket first, then reads the sessions behind it. Holds the sessions, the network sockets, SQLite and the media cache. Call signalling. | Decode media, link a codec or audio code, hold a tree, a member list or history in memory, fetch a link from a message, send anything the user did not ask for. |
| `mediad` | One call, from "connecting" until it ends: Discord's voice gateway, UDP, Opus and DAVE, or a Tiny call's WebRTC (str0m) with Opus and H.264. Echo cancellation, noise suppression and automatic gain when the three voice switches are on (they default on). Also `mediad --play` (one voice message or audio file), `--sound` (one notification), `test` (microphone test, no call), and `--devices` (list devices and exit). Control frames are stdin and stdout. | Touch SQLite, the keychain or the chat socket. Open the microphone to play a file. |
| `tinyclient` | The window. Draws what chatd reports, including a Tiny call's pictures. Decodes images and short animations for rows on screen. Starts chatd when nothing answers (`protocol::launch`). Hands a message video or an MP4 GIF to the system's player. Settings lists audio devices by running `mediad --devices`. While open, asks GitHub whether a newer release exists, and asks Wikipedia for a linked article's summary. | Read the database or keychain, run a socket call, file read or decode on the main thread, link Opus or H.264. |
| `tinyclient-login` | One sign-in window, then exits with the session on stdout. | Stay running. |

`notifier` (`crates/notifier`) is a library, not a process and not an adapter. chatd decides what to post (`chatd/src/notify.rs`) and the library shows it. The window reports focus and draws the taskbar or Dock count. Tests use `notifier::Fake`.

Eight adapters ship, one per `Network::ALL`, started from `adapters::start`: Discord, Slack, Telegram, Teams, Signal, Messages (Google Messages paired from the phone), Google Chat (a personal or Workspace Google account, through the services the Chat web client uses), and Tiny. `adapters/tiny_bots.rs` is a REST helper an owner uses to create and revoke a Tiny server's application bots. It is not an adapter and has no `start`.

## Contract in brief (`crates/protocol`)

- **Frames**: 4-byte length, then JSON, at most 1 MiB. One request, one response, per connection or in sequence.
- **Identity**: an account is `AccountKey { network, account }`. A conversation, Space or person is a
  `Key { network, account, id }`. A Space is a server, workspace or team. The keychain holds one
  item per network (`service` `tinyclient`). A sign-in that yields several accounts (Slack
  workspaces, Tiny servers) is still that one item; `adapters::accounts` splits it. An item found
  only under the old service name `tinychat` is moved to `tinyclient` the first time it is read.
  An account id is one plain file name (letters, digits, `.`, `_`, `-`; never `.` or `..`): it
  names a directory.
- **Bounded**: rows are capped at `PAGE_LIMIT` 200 (a tree page at 500), and so is everything a
  network could make large: 3 thread faces, 25 occupants, 10 card fields, 256 waveform bytes, 32
  device names, 20 mutual Spaces, and a character cap on every string that is not a message's
  text. `Message::bound` applies the message's caps on the way into the store.
- **Additions are optional**: every field added after the first cut has `#[serde(default)]` and
  is left off the wire when empty, so an older frame still reads.

| Request | Answer | Served by |
|---|---|---|
| `Ping`, `Status` | `Pong`; `Status {networks, accounts (link, detail, reconnecting, required, totals, own avatar, presence, status, can), media, call, seq, keychain, started}` | hub, store |
| `ReadSessions` | `Status` (the read goes on behind it) | server: reads again the networks in `keychain.denied` |
| `Wait {since}` | `Changes {seq, reset, changes}` | hub |
| `Inbox {network, filter, offset, limit}` | `Conversations {conversations, total, counts (all, unread, mentions, apps)}` | store (rules below) |
| `Home {network, account, folder, shelf, offset, limit}` | `Conversations` (with this list's `counts`) | store; `Command::OpenHome` at offset 0 |
| `Folders {network}` | `Folders {folders}` (name, order, colour, Spaces, unread, mentions) | store |
| `Threads {space, offset, limit}`, `Topics {forum, offset, limit}` | `Conversations` | store; `Command::OpenThreads` at offset 0 |
| `InVoice {network}`, `Around {network}` | `Conversations`; `Around {requests, in_call, online, recent}` | hub (occupants, presence, activity) and store |
| `Find {network, query, limit}` | `Conversations` (title contains, newest first, cache only) | store |
| `SearchMessages {conversation, network, space, query, limit}` | `MessageHits {hits (where, snippet, sender, title)}` (text contains, newest first, cache only) | store |
| `SearchNetwork {conversation, space, query}` | `MessageHits` (the network's own hits, mapped like the cache's) | `Command::Search`. Discord: the server's search for a Space, the channel's for one conversation, 202 while indexing. Telegram: text search in one conversation or forum topic; a Space scope is `Unsupported`. An adapter that cannot search answers `Unsupported`. |
| `Spaces {network}`, `Tree {space, offset, limit, peek}` | `Spaces`; `Tree {groups (kind, count), conversations, total}` | store; `Command::OpenSpace` |
| `Conversation`, `Collapse`, `Star`, `SetDraft` | `Conversation`; `Ok` | store (local only) |
| `People {network, relation, query, offset, limit}` | `People {people, total}` | store; `Command::SearchPeople`, debounced |
| `Members`, `StartDirect`, `Handoff` | `Members`; `Conversation`; `Link` | adapter only; Discord `Members.pending` returns a cache miss immediately, while `Watch.members` owns the live viewport |
| `Profile {person, space}` | `Profile` (typed, kept 5 min) | `Command::ProfileIn`, falling back to `Command::Profile` |
| `ConversationInfo {conversation}`, `SpaceInfo {space}` | `ConversationInfo {info}`; `SpaceInfo {info}` (kept 5 min) | `Command::ConversationInfo` / `SpaceInfo` |
| `SetMute {conversation, notify}`, `Leave`, `CloseDirect` | `Ok` once the network accepted | `Command::SetMute` / `Leave` / `CloseDirect` |
| `Pinned {conversation}` | `Pinned {conversation, messages}` (≤ 50) | `Command::Pinned` |
| `Shared {conversation, kind, before, limit, search}` | `Shared {items, more, complete, total}` | store; with `search`, `Command::SearchShared` |
| `Relate {person, action}`, `SetPresence {account, presence, status}` | `Ok` | `Command::Relate` / `SetPresence`. Discord does both. An adapter that does not answers `Unsupported`. |
| `Watch(Watching)` | `Watching {people, typists}` | hub; `Command::Watch` |
| `Messages {conversation, page, limit}` | `Messages {messages, last_read, older, newer}` | store; `Command::Backfill` / `History` / `HistoryAfter` / `HistoryAround` |
| `MarkRead {conversation, message_id}` | `Ok` | store; `Command::MarkRead` |
| `Send {.., with}`, `Retry`, `Discard`, `CancelSend`, `Typing` | `Sent {message}` (pending, files listed); `Ok` | store; `Command::Send`, or `SendWith` when `with` is not plain; `CancelSend`; `Typing` |
| `Catalog {account, kind, space, query, cursor}` | `Catalog {items, cursor}` (≤ 200, kept 5 min) | `Command::Catalog` |
| `React {conversation, message_id, emoji, on}` | `Ok` | refused by the rules first; store at once; `Command::React`. Discord, Telegram and Tiny do this. An adapter that does not answers `Unsupported`. |
| `Reactions {conversation}` | `Reactions {conversation, rules}` (kept 5 min) | `Command::ReactionRules` |
| `Edit {.., text}`, `Delete {..}` | `Ok` once the network accepted | `Command::Edit` / `Delete`. Discord, Telegram and Tiny do this. An adapter that does not answers `Unsupported`. |
| `Fetch {account, ids, size, retry}` | `Media {files}` | store (size, retry); `blobs` |
| `SignIn {network, at}`, `SignOut {account}` | `Status` | server |
| `CallStart`, `CallAccept`, `CallDecline`, `CallEnd`, `CallSet`, `Media(..)` | `Status` | `media::Calls`; `Command::Call*` |
| `Play(Start {account, file, path, conversation, message, title, at, rate, output} \| Pause \| Seek {at} \| Rate {rate} \| Stop)` | `Ok`; then `Change::Playback` | `playback::Player`; `mediad --play` |
| `Settings`, `Set {scope, key, value}`, `ResetSettings` | the stored settings, missing keys at their defaults; `Ok` | chatd. `Set` refuses a key `settings::valid` does not know. `Change::Settings` follows a write. |
| `Storage`, `Clear`, `Prunable {days}` | bytes kept; `Ok`; `Prunable {messages, bytes}` | Settings › Storage. `Clear` deletes cached messages and files. Sessions, drafts and settings stay. |
| `Shutdown` | `Ok`, then chatd exits | a call is left on the network first |
| `TinyCommunity`, `TinyInvite`, `TinyRole`, `TinyRemove`, `TinyRevoke`, `TinyRename`, `TinySignOutEverywhere`, `TinyRoomCreate`, `TinyRoomRename`, `TinyRoomDelete` | `TinyCommunity` (members, invites, audit, rooms with who sits in each, online, the server's `media`); `TinyCode`; `Ok` | `adapters::tiny` over the server's REST; seats and presence from the hub |
| `TinyAvatar` | `Ok` | Any member may set or clear their own picture (PNG, JPEG or WebP, at most `TINY_ICON_MAX` bytes). |
| `TinyLocalServers` | `TinyLocalServers` (account keys and exact server origins; no session tokens) | Reads locally saved Tiny accounts without contacting a server; lets invite confirmation offer an already-added server. |
| `TinyCallJoin`, `TinyCallLeave`, `TinyCallKick` | `Ok` once the server took it, or its refusal in words | `Command::Tiny`, sent on the account's live socket (`adapters/tiny/live.rs`). On a server whose `/health` says media is `up`, a join is a call with `mediad` (below); otherwise a seat only. `CallStart` on a Tiny room key is the same join |

A Tiny server is more than its voice rooms. `adapters/tiny/messages.rs` lists text channels and
direct messages in the Space's tree, sends and edits there, and follows `channel.*` and
`direct.*` on the live socket. Several Tiny servers can be signed in at once: one keychain item
for the network, one account per server, and `TinyLocalServers` reads those origins locally.

- **Rows**: a `Conversation` carries its Space's and Group's titles and its topic
  (`Conversation::subtitle()` is the header's second line: `Space > group · topic`), `read_only`,
  `private`, the user's `draft`, and for a `Thread` its `parent` conversation and `root` message.
  A voice channel's row carries `occupants` when anyone is in it.
- **Messages** are one model: `text` plus `spans` (byte ranges on character boundaries: styles,
  links, mentions, custom emoji), `attachments` (file and thumbnail, dimensions known, `spoiler`,
  `sticker`, a voice message's `waveform` and `duration`), `previews`, `reactions`, `reply_to`
  (with the sender's `Key`, and `deleted` when the original is gone), `thread` (replies, the last
  three `participants`, `unread`), `forwarded` (where from; what was forwarded is the message's
  own text), `card` (a bot's embed: title, text, fields, footer, colour), flags, `kind` (normal,
  system, unsupported with a link) and `state` (sent, pending, failed with a reason). A deleted
  message that a thread hangs off stays as a tombstone (`deleted`, nothing else). No network
  markup reaches the shell.
- **Acting on a message**: a reaction shows at once (ours counts once, however often it is
  reported) and is taken back if the network refuses; a custom emoji that is not on the message
  yet waits for the network's word, which names it. Before that, chatd checks it against the
  conversation's `ReactionRules` (which emoji, custom ones, how many of mine and how many
  different ones a message holds), as the adapter reports them, and refuses what they refuse
  without asking the network; where one reaction a person is the rule, a new one replaces mine
  at once. It is sent as the network spells it (Telegram's ❤, not ❤️). Edit and delete change nothing until the
  adapter reports the result; the request's answer is the network's.
- **Media** is `MediaFile {id, kind, width, height, bytes, path, failed}`. `path` is `None` until
  the file is on disk. The shell asks `Fetch` for what is on screen; a file landing is
  `Change::Media`. A file that could not be fetched says why in `failed`, in plain words, and is
  not fetched again until `Fetch` says `retry` or the adapter registers a fresh address.
  `Fetch.size` is the longest side, in device pixels, of the whole picture at the scale it is
  drawn (for a cropped tile, the uncropped picture; points times the screen's scale). An adapter
  registers a file once at the size a row normally shows (`Context::media`) and then the other
  sizes the network serves (`Context::media_variants`, at most six, the longest side each). chatd
  points the file at the smallest registered size that is large enough, never at a smaller one
  than it holds, and a file pointed at a larger size reads as not fetched until it lands.
- **Unread** is three fields: `unread`, `mentions`, `muted`. `Conversation::badge()` is the one
  rule for number, dot or nothing; `AccountStatus.attention` and `Space.attention` are its sums.
  The Inbox filters ask different questions: `Unread` is anything unread or mentioning me that is
  not muted, `Mentions` is anything mentioning me, muted or not, `Directs` is direct and group
  conversations. Every `Inbox` answer carries the counts of all three tabs.
- **Read** happens only on `MarkRead`, which the shell sends when the window is active, the
  conversation is open and the message is on screen. `Messages` never marks anything. A shell
  built with `gui-shot` (screenshots, driven tests) never sends `MarkRead` at all: taking a
  picture of a conversation must not read it on the network.
- **Send**: the shell makes `client_id` (digits, at most 25, unique). `Send` stores a `Pending`
  message under that id and answers at once. The adapter ends it with `Context::sent`; the echo
  carrying the same `client_id` replaces the pending row. Pending for 60 s, or across a restart,
  becomes `Failed`. Nothing is queued while offline: `Send` is refused with `Offline`.
- **Never automated**: a friend request is answered, a presence set, a message edited, deleted or
  reacted to only by the shell's own request. No adapter does any of it on its own.
- **Links**: `SignedOut`, `Expired` (the network ended the session; cache and keychain item stay,
  sign-in replaces it), `Offline`, `Connected`, per account. Two details ride beside the link:
  `reconnecting` (offline, and the next attempt is under 30 s away, as opposed to backed off or
  never connected) and `required` (what the user must do in the network's own app, a captcha or
  a verification, in words; the adapter sets it with `Context::attention`).
- **Sign-in and sign-out**: `SignIn.at` is the main window's corner, passed to the helper as
  `--at X,Y`. The helper's exit says how it ended: 1 the window was closed (`SignIn`), 3 the page
  could not load (`SignInUnreachable`), 4 the organization blocks it (`SignInBlocked`). `SignOut`
  sends `Command::SignOut(reply)` and waits up to 5 s for the adapter to end the session on the
  network before it drops the adapter and forgets the account. A session part a network reissues
  while in use (Slack's rotated `d` cookie) is saved with `Context::save_session`.
- **Tiny server sign-in** is the sheet's (`SignInBegin`, `SignInAnswer`), and it ends in the
  system browser, not in `tinyclient-login`: chatd reads the server's provider
  (`GET /v1/auth/config`), listens on `127.0.0.1:0`, sends a PKCE S256 challenge, its state and the
  invite to `POST /v1/auth/start`, opens the page it gets back, and waits up to 5 minutes for one
  `GET /callback`. The one-time code and the verifier go to `POST /v1/auth/token`, whose answer is
  saved as every Tiny session is. The sheet shows `SignInStep::Browser` meanwhile; Cancel closes
  the listener (`adapters/tiny/signin.rs`, `adapters/tiny/browser.rs`).
- **Google Chat sign-in** is the sheet's too. `SignInAnswer` with `OpenBrowser` runs
  `tinyclient-login googlechat`, which opens Chrome, Edge or Chromium on Google's own sign-in page
  and prints the cookies the browser would send to chat.google.com, its user agent and its
  language. chatd loads Chat once with them to learn the account id, and only then keeps the
  session (`adapters/googlechat/signin.rs`). `SignIn` (the helper-window path) refuses Google
  Chat, since what that helper prints is not yet a session.
- **People search** is debounced in the server: a query of at least 2 characters goes to the
  connected accounts of the request's network 400 ms after it last changed, the newest only, and
  the same query is not sent to an account twice within a minute. The adapter says
  `Context::searched` when it is done, found or not (`Change::Searched`).

### Added in the polish round (`protocol/src/info.rs` and the fields below)

- **Start and the keychain**: chatd binds and answers first, then reads each network's session on
  a thread (`Chat::read_sessions`). `Status.keychain` says `reading`, `waiting` (a read past one
  second: the shell shows "Waiting for permission to read your sign-in from the keychain") and
  `denied` (refused, cancelled or locked: cache kept, "Try again" is `ReadSessions`). Meanwhile
  a cached account is listed `Offline` with that in `detail`, never dropped. `Status.started`
  (unix ms) changes at every start: with `Changes.reset`, how a shell learns chatd restarted.
- **Starting chatd** is the shell's (`protocol::launch`): `chatd_answers`, `start_chatd` (its own
  process group, stderr to `chatd.log`), `chatd_path` (`TINYCLIENT_CHATD`, else beside the running
  binary: the bundle's `Contents/MacOS` or `target/<profile>`; build both with
  `cargo build -p chatd -p tinyclient`). A second chatd finds `chatd.lock` held and exits.
- **Panics**: `protocol::crash::install_panic_hook` in chatd, mediad (and the shell) writes one
  redacted entry (`protocol::redact`) to stderr and `crash.log`. chatd answers a request that
  panicked with `Internal` and keeps the connection; every lock in chatd is taken with
  `hub::lock`, which recovers a poisoned one. A failed accept or thread spawn drops that one
  connection. A frame chatd cannot parse is answered `Unsupported` ("versions differ"); an
  answer over 1 MiB is `TooLarge`; `write_frame` refuses to write one.
- **Navigation**: a network may have no Spaces: its rows have no `space`, and its home is `Home`
  (the network's pins in `pin` order, then recency; `shelf` picks the archive or message
  requests). A row carries `folders`, `archived`, `pin` (the network's, apart from the local
  `starred`), `hidden`, `followed`, `bot`, `meeting` (the shell folds one quiet 14 days by
  `updated`), `special` (Saved, Service, Request), `mark`, `opted_out` (under "Browse n more"),
  and `quiet` (filled by chatd: nothing in 30 days, nothing unread, not starred, no draft). A
  folder (`Folder`) is a filter over chats (Telegram, membership on the row, the folder's own
  pins first) or a group of Spaces (Discord, `spaces`, `Space.folder`). `Change::Folders` says
  the list or a membership changed; the counts on folders move with unread, so a shell showing
  them reads `Folders` again on `Status` too. `Space` has `muted` and
  `hide_muted`; `Group` has `muted` (starts collapsed) and `unread_only`.
- **The Inbox** holds direct and group conversations, starred rows, rows the adapter lists, and
  channels that mention me, for 24 h after the mention, read or not. Never hidden rows, message
  requests, rows with no message, archived rows unless they mention me, or rows idle 30 days that
  are not starred, unread, drafted or failed. Bot rows are in it, `bot` set, for the one Apps
  row; their plain unread raises no number (`counts.apps` is their dot). Order: All starred then
  newest; Unread and Mentions mentions first. Day groups are the shell's, from `updated`.
  `Conversation::badge` and the SQL `ATTENTION` agree: bots and archived rows count mentions
  only; requests and hidden rows nothing.
- **Previews**: a row carries `preview`, `preview_from` (a group's last speaker), `preview_mine`
  and `seen` (the other side read my last message). The shell names the rows on screen in
  `Watching.rows`; chatd sends `Command::Previews` for those with none, each once, never to
  Discord.
- **People**: `Presence::Busy`; `Person.emoji` and `activity` (live, from `Context::activity`),
  `title`, `utc_offset`, `mark` (stored, `Context::details`). People and Around never list bots.
- **Profiles** are typed (`nickname`, `pronouns`, `title`, `department`, `roles`, `contacts` with
  phones `masked`, `mutual_total`, `joined`, `friends_since`, `last_seen`, `status_until`, `away`,
  `away_until`, `note`, `warning`); `fields` keeps leftovers only, and chatd moves a labelled
  line an adapter still sends (Pronouns, Title, Email, Phone, Roles) to its place.
- **Sending**: `Send.with` (`Outgoing`) carries `files` (paths, never bytes; ≤ 10 and the
  account's `max_files`), `silent`, `suppress_embeds`, `ping` (on by default), `pick` (a sticker
  or GIF by catalog id) and `schedule` (the network's own). chatd checks `AccountStatus.can`
  (`Capabilities`) first and refuses in words ("trail.mov is too big for Discord (limit 10 MB)").
  The pending message lists the files from their paths at once; progress is `Change::Upload`,
  at most four a second; `CancelSend` ends it `Failed` ("Cancelled"), and `Retry` sends the files
  again. Catalogs are asked when a picker tab opens, never before. On a Tiny server whose
  `GET /v1/capabilities` includes `file_scan`, the composer keeps the attach chips until that
  send is `Sent` or `Failed` ("Scanning that file before it sends." / "Scanning those files
  before they send."). Send in that conversation stays blocked while the scan is open. Archives
  (`zip`, `7z`, `rar`, `tar`, `gz`, `tgz`, `bz2`) are refused with "This server doesn't take
  archives." when `allow_archives` is false. A server that does not advertise `file_scan`, and
  every other network, still clears the chips when the pending row is stored.
- **Shell memory** (last conversation, sidebar mode, Details switches, pane width, scroll
  anchors, remembered threads) is the shell's own prefs file, not chatd's: nothing else needs it.

## How the shell learns what changed

The hub keeps one entry per changed thing, each stamped with a rising `seq`; the same thing
changing again replaces its entry, so the list is bounded (256) by how many things there are.
`Wait {since}` blocks up to 30 s and answers every entry newer than `since`.

- Stored things name what to read again: `Status`, `Conversation`, `Messages`, `Spaces`, `Tree`,
  `People`, `Members`, `Folders`, `Media` (carries the file).
- Ephemeral things carry their whole value and cause no reads: `Typing {typists}` (each with
  `until`; the shell times the line out itself), `Presence` (with `emoji` and `activity`),
  `Call`, `Occupants`, `Searched`, `Upload {client_id, sent, total}`, `Playback` (the file
  playing, paused or just ended, `None` once stopped; its position runs with the clock while
  it plays, `Playback::position`, so no tick crosses the socket).
- `Occupants {conversation, occupants}` is who is in a voice channel: at most 25 people with
  mute, deafen and streaming flags, and the true total. It never announces the tree. The current
  value rides on the row whenever `Tree`, `Conversation` or `Inbox` is read; an emptied channel
  is told once with a total of 0. Held for 256 channels at most, never stored.
- `Tiny {account}` says a Tiny server's people, roles, invites or rooms changed: read
  `TinyCommunity` again. Its live socket sends it for each room, member and invite event, and
  after each `ready`. Who sits in a room is `Occupants` under the room's id, and who is online
  `Presence`, as for a voice channel.
- `reset: true` means read everything on screen again: `seq` starts from the clock at each chatd
  start, so a shell that outlived a restart or fell more than 256 things behind is told so.
- Presence is kept only for owned lists and for `Watching.people` (500 at most, 2,000 entries in
  all); the rest is dropped on arrival. `Watch` lapses 90 s after the last `Wait`. Adapters get
  `Command::Watch` on change and should re-read `Context::watching()` on their heartbeat.
  `Watching.space` names the Space whose tree is on screen, open conversation or not: an adapter
  keeps a Space's live subscription only while it is named there.

## Where data lives

| Data | Where |
|---|---|
| Sessions | Keychain, service `tinyclient`, one item per network. Slack workspaces and Tiny servers are several accounts inside that item (`adapters::accounts`). An item still stored under the old service name `tinychat` is moved across on read. Never in chat.sqlite. Signal's item holds the account id and the key to `signal/<account>.state`, where its ratchets, keys, contacts and groups live, each value sealed with that key (`adapters/signal/vault.rs`, built with the `signal` feature only). |
| Accounts, Spaces (muted, hide muted), folders, groups (kind, muted, unread only), conversations (unread, mentions, muted, read marker, star, topic, thread parent and root, draft, filing, kind flags, preview parts, seen, when it last mentioned me), people and relationships (title, time zone, mark), messages (rich fields as JSON in `message.body`), media rows with their failure and size variants, adapter notes | `chat.sqlite`, schema version in `PRAGMA user_version` (now 4), page cache 1 MB. A version change drops and refills the cache: the 3 → 4 change does, once. |
| Media bytes | `media/<network>/<account>/` under the support directory, least recently used first. The cap defaults to 500 MB and is Settings' `cache_mb`: 250, 500, 1000 or 2000. |
| Presence and activity, typing, voice occupants, what the shell watches, links and capabilities, the change list, the call, upload progress, previews asked, and five minutes of profiles, info panes and catalog pages (64 / 64 / 16 / 32 at most) | chatd memory, bounded, gone at restart. |
| Files opened in another app under their own names | `open/` in the support directory: hard links into the cache, emptied when the shell starts. |
| Panics, chatd's stderr | `crash.log` (cut at 256 KB), `chatd.log` (cut at 4 MB at start) in the support directory. |
| Retention | Newest 2,000 messages per conversation (`KEEP_MESSAGES`). Nothing older than the retention the user chose, 7, 30 or 90 days, default 90, unless the conversation was opened in that time. A thread row that names its parent goes when its parent goes, or when its root message has aged out and nobody opened the thread in that same window. `Store::prune`, at start and daily. |

## What an adapter must do

- **Trees**: `Context::tree` writes a Space whole. A `Thread` row that names its `parent` is not
  the tree's to list: it survives a tree replacement and lives and dies with its parent. One
  group created, renamed or moved is `Context::group` / `group_gone`, with no tree resend.
- **A Space that keeps its direct conversations inside it** (a Slack workspace): the adapter
  lists its DMs and group DMs as rows of the Space's tree, with `space` set, under one `Group`
  whose `kind` is `GroupKind::Directs`, after the channel sections. They stay in the Inbox, which
  holds every direct conversation whatever its Space. Discord's DMs belong to no Space.
- **Calls**: set `call: Native` only on what tinyclient can carry itself. A stage channel, and
  anything else a listener cannot simply join and speak in, is not `Native`.
- **Voice occupancy**: `Context::occupants(conversation, people, total)` for every voice channel
  of a Space on screen, whenever it changes, us included when we are in it.
- **Idle**: `serve_commands` blocks on the inbox with no timer, and `Context::pause` is the one
  interruptible wait. No loop of short sleeps: the whole process has a budget of about one idle
  wakeup a second.
- **Filing**: `ConversationRow` carries `bot`, `meeting`, `special`, `mark`, `opted_out`, and
  `filing: Option<Filing>` (folders, archived, pin, hidden, followed): `None` leaves what is
  stored, so a tree reload never undoes a pin. One change alone is `Context::filing`; the
  folder list is `Context::folders` (`FolderRow`); a Space's mute and hide-muted
  `Context::space_flags`.
- **Previews and reads**: `Command::Previews(ids)` for rows on screen with none: one request a
  second at most, recorded with `Context::history` (a whole message) or `Context::preview` (a
  line). `Context::seen` when the other side read up to a message.
- **People**: `Context::details` (title, time zone, mark) after `Context::people`;
  `Context::activity` (emoji, playing, in voice, in a meeting) beside `Context::presence`.
- **Sending**: `Context::capabilities` once the session says what the account may send.
  `Command::SendWith` streams each file from its path in parts (one part in memory, 512 KB on
  Telegram, 8 MB elsewhere), calls `Context::upload` as it goes and `Context::sent` at the end
  (a failure names the file); `CancelSend` stops it.

## chatd and mediad (`protocol/src/call.rs`)

chatd writes `MediaRequest` frames to mediad's stdin; closing stdin is the hang-up. Every request
gets exactly one reply (`Streams`, `Done`, `Refused`), in order. Everything else on stdout is an
event at any time: `Connected {ssrc, dave_version}`, `Source {user_id, ssrc}`, `Speaking` (our
own user id reports us), `Gone`, `Levels`, `Devices`, `DeviceList`, `Interrupted`,
`Failed {reason, detail}` (then mediad exits).

A Discord call: `CallStart` is refused with `Unsupported`, and no mediad, unless the row's `call`
is `Native`. Otherwise it spawns mediad (`Connecting`) and sends the adapter `Command::CallJoin`.
The adapter updates its voice state on the gateway and, when it has both events, calls
`Context::voice(VoiceJoin {endpoint, token, session_id, user_id, server_id, channel_id, dave, stream, watch, group_id})`.
chatd forwards the voice session as `MediaRequest::Join`; a second one for the same call (the voice server
moved) goes as `MediaRequest::Rejoin`. `stream`, `watch` and `group_id` are empty on that connection.
A camera is one H.264 layer on it. Go Live is a second connection, `MediaRequest::Stream`, whose
group id is the stream server id minus one. Watching a share is another receive-only `Stream`. `Connected` makes the call `Joined`, the only state drawn
as "in a call". A call we rang stays `RingingOut`, whatever our own media does, until the adapter
says `Context::answered` (or lists someone else in the call). The roster comes from the adapter
(`Context::participants`); who is speaking comes from mediad and is merged by user id, ours into
`Call.speaking`. A ring is `Context::ring`, with no mediad until Accept.

Every way a call can fail ends the same way: the failure stays on screen in words until it is
dismissed, mediad is gone, and the adapter is sent `Command::CallLeave` so the network stops
showing us in the channel or ringing the other side. That covers a failure the adapter reported,
one mediad reported, a deadline here (10 s for the session, 15 s to connect, 60 s of ringing),
and mediad dying at any point, before the session arrived included.

A Tiny server call is offered from our side, so the order is turned round. The live socket
thread has chatd's call start mediad (`Context::tiny_offer`), which answers `TinyOffer` with
`Offer {sdp}`: one UDP socket, a host candidate and an active ICE-TCP candidate
on the same address, one `sendonly` Opus m-line, one `recvonly` Opus m-line per other seat, then
H.264 constrained baseline video: a simulcast camera and one screen share, both inactive until
asked, and one `recvonly` picture. The camera is the system's camera on Windows, macOS, and
Linux, and the phone's camera on Android and iOS. Screen share is a screen or a window on
Windows, the primary screen on macOS, the X11 root on an X11 Linux session, and the desktop
portal's picker on Wayland. UDP is preferred; TCP is the path when UDP cannot get through. The offer goes out
as `call.join` `sdp`; `call.answer` comes back as `TinyAnswer` (from here the call is joining,
with the 15 s connect deadline), and each `call.slots` for that `call_id` as `TinySlots`.
`Connected` makes it `Joined` as for Discord. Mute and deafen go out as `call.state`, a hang-up
or a failure as `call.leave` (only while the socket still sees us in the room), and `call.left`
for us with `media_timeout`, `kicked`, `room_deleted` or `joined_elsewhere` fails
the call in words. After a server restart the live socket sends a fresh `TinyOffer` to the same
mediad and joins again; mediad keeps its devices and takes up the new connection. str0m, its
sockets and every packet stay in mediad (`mediad/src/tiny.rs`).

`media_lost` while the socket is up is a blip: the seat is taken again with a fresh offer, as
after a restart, up to three times in two minutes before it fails in words too. A link mediad
itself drops is the other budget, the same shape as a Discord resume: three tries, waiting 1 s,
then 2 s, then 3 s, and a link that stayed up for 60 s starts that count over. Past that budget
the call fails in words and mediad is let go. A drop already on one of these paths does not
start the other.

On a server whose capabilities include `e2ee_calls`, the client seals Opus and the H.264
picture. The one-byte NAL header stays clear. Discord's DAVE seals Opus, and on a picture the
H.264 access unit. It does not use the Tiny lock.

The microphone goes through `process` (WebRTC's AEC3, noise suppression and AGC2, ported to Rust
by `sonora`) when those switches are on. All three default on. Enhanced noise, the default,
isolates the near voice with `hush-vani` after echo cancellation and before automatic gain.
The mix played is the echo canceller's reference, then the gate as `Input` and `Talk` say
(`talk`); the mix plays each voice at its `Gain` and ducks everyone else 12 dB under a
`Priority` holder who is speaking (`hear`); the encoder takes `Bitrate`.

The device menu: the shell sends `Media(Meter {on})` when it opens and closes. While on, mediad
sends `Levels` and chatd passes our input level on as `Call.level`; `Call.inputs` and
`Call.outputs` are every device the system lists (`DeviceList`), so the shell never runs
`mediad` to ask.

## Playing voice messages and audio (`protocol/src/play.rs`, `chatd/src/playback.rs`, `mediad/src/play.rs`)

One file plays at a time, across every network. The shell fetches the attachment with `Fetch`
like any file (the first press; Telegram's comes over the session, `adapters/telegram/files.rs`)
and then sends `Play(Start)` with its path. chatd refuses a path outside its media cache, starts
`mediad --play`, writes `PlayerRequest::Open {path, at, rate, output}` and tells the shell
`Loading` at once. mediad answers `Playing {at, duration, rate}` when sound leaves the speaker,
again after each `Seek` or `Rate`, then `Ended` (and exits). Pause closes its stdin: it answers
`Stopped {at}` with where the listener got to, and exits, so a paused file holds no process,
decoder, buffer or device; Play again starts a new one from there. `Stop` forgets it.
A mediad that dies while playing is `Failed` in words. Sign-out stops a file of that account.

Why mediad and not the window: the Opus decoder, the resampler and the device code are already
there and are reused as they are; a decoder fed a stranger's file runs in a process that can
crash alone and holds nothing (no session, no socket, no window); the shell and chatd stay free of
codecs; and the process model already says media lives in mediad for as long as it is used.
`mediad --play` opens only the speaker (`audio::Speaker`), never the microphone, so no
permission prompt or recording light. It reads Ogg, WebM, MP4, WAV, MP3 and FLAC with
symphonia (pure Rust, the same on every platform); Opus goes to the call's libopus. It decodes
only 250 ms ahead of the speaker. 1.5x and 2x keep the pitch (WSOLA, `stretch.rs`). The speaker
is the one picked in the call's device menu in this window, else the system default. The cost
is mediad's size: release mediad went from 5.4 MB to 7.5 MB (symphonia), the shell grew 0.15 MB
and chatd nothing. Playing costs 5.3 MB of footprint and under 1% CPU (`07-budgets-and-risk.md`).

A message's video, or a GIF that is an MP4, is not decoded by tinyclient. Once fetched it plays
in the system's player, through a hard link under the attachment's name in `open/` in the support
directory (emptied at the shell's start), since cached files are named by a hash with no
extension. `Pane::moving` is the one place an inline, muted, looping player for that attachment
would go. A Tiny call's camera and screen share are a different path: mediad decodes and encodes
H.264, and the call view draws those pictures.

GIFs, animated WebP and APNG are not video and play in the window itself (`tinyclient/src/frames.rs`
decodes, `gui/anim.rs` plays). A file is sniffed by its header for canvas, frame count and play
count; frames are decoded with the `image` crate at the size drawn, one at a time, within a
per-picture limit (16 MB and 120 frames in a message, 2 MB for emoji, avatars and picker cells:
smaller first, down to half, then fewer frames) and a window-wide budget (48 MB of frames for
messages and pickers, 8 MB for avatars). Off screen, a picture keeps its first frame only. A
picture plays while it is painted, on screen, in the key window, and as the autoplay setting
(`shell.prefs`, `anim::Autoplay`) and Reduce Motion allow; one timer per window draws it again
when the next frame is due. The networks are asked for their small moving copies, never the
original: Discord's proxy with `animated=true` (attachments, `a_` avatars and icons, animated
emoji), Discord's GIF search with `media_format=tinygif`, Slack's `thumb_480_gif`, Giphy's
`200.webp` for Teams' Giphy button. Telegram's GIFs are MP4 and its animated stickers TGS or
WebM: stills.

| Network | GIFs shown | GIF picker |
|---|---|---|
| Discord | play (attachments, embeds, stickers, emoji, avatars, icons); `gifv` is MP4: still | search and trending, cells play, sends the link Discord unfurls |
| Telegram | MP4: still with a badge; static stickers | saved GIFs and `@gif` search, sent as Telegram animations; cells are stills |
| Slack | play (`thumb_*_gif`) | none: Slack has no GIF search of its own (its Giphy is a slash-command app) |
| Teams | Giphy button GIFs play (Giphy's host, nothing else outside Teams) | none: no search Teams documents |
| Signal | not yet | none |
| Google Chat | not yet: files are not shown | none |

| Network | Voice messages | Audio files | Video, MP4 GIFs |
|---|---|---|---|
| Discord | play inline (Ogg Opus, Discord's waveform and length) | play inline | system player; `gifv` and proxied `video` embeds are attachments with their still |
| Telegram | play inline (Ogg Opus, Telegram's waveform) | play inline | system player; round video messages are drawn round |
| Slack | play inline (clips with `audio_wave_samples`) | play inline | system player |
| Teams | none sent as such | file row; SharePoint and OneDrive files cannot be fetched yet | file row, same |
| Signal | not yet: attachments are not fetched or decrypted | not yet | not yet |
| Google Chat | not yet | not yet | not yet |

## The demo (`chatd --seed-demo`, `chatd/src/demo*`)

Invented data in a scratch `TINYCLIENT_DIR`, and an adapter with no network behind it
(`demo/adapter.rs`) that answers for the eight demo accounts (Discord, two Slack workspaces,
Telegram, Teams, Signal, one Tiny server, "Night Shift", with voice channels, and Google Chat as
Ada Example, with a flat space, a threaded space and a direct message): a send is accepted, files "upload" from their paths with progress and can be
cancelled, a reaction toggles, edit and delete work, a friend request can be answered, our
presence set, a typed profile, a conversation's and a Space's info, a member list, pinned
messages, a shared-media search and the pickers' catalogs read, a mute set, a group left, a DM
closed, rows with no preview filled when on screen, and a call in a voice channel puts us among
its occupants. What each account holds is listed at the top of `demo.rs` (`demo/telegram.rs`,
`demo/teams.rs`, `demo/signal.rs`, `demo/googlechat.rs`, `demo/polish.rs` for this round). Its portraits, icons and
photographs are files in `demo/photos/`, read when seeding and credited in `demo/photos/CREDITS.md`. The server's own tests use it as their network
(`tests/e2e.rs`, `tests/calls.rs`, `tests/polish.rs`). Variants, comma separated: `live`,
`expired`, `many` (50 Discord servers), `attention`, `reconnecting`. `TINYCLIENT_DEMO_VOICE` hands
calls a voice server; `TINYCLIENT_DEMO_ANSWER_MS`, `TINYCLIENT_DEMO_SIGN_OUT_MS` and
`TINYCLIENT_DEMO_UPLOAD_MS` set how long the "network" takes to answer a ring, to sign out and to
take each quarter of a file. In a scratch directory only, `TINYCLIENT_TEST_KEYCHAIN_MS` makes each
session read that slow, `TINYCLIENT_TEST_PANIC=<query>` makes a `Find` for it panic while it
holds the store, and `TINYCLIENT_FRESH_MS` sets how long a fetched history is trusted (60 s
otherwise), so a test that connects several times within a minute can see whether an adapter
asks for the same history again.

## Ownership (polish round)

**Shared, edit only through the extension point:**

| File | Extension point |
|---|---|
| `crates/protocol/**` | Frozen. Ask the integrator; additions must be optional fields (`default`, `skip_serializing_if`). |
| `chatd/src/store.rs` | Frozen. Small lookups: `Context::note` / `set_note`. A new column is a `SCHEMA` bump by the integrator. |
| `chatd/src/adapters/mod.rs`, `adapters/net.rs` | Frozen. Serve a `Command`, call a `Context` method. Unserved commands go to `Command::unsupported`, which every adapter's `match` already ends in. |
| `chatd/src/hub.rs`, `server.rs`, `session.rs`, `lib.rs`, `main.rs`, `media.rs`, `demo.rs`, `demo/*`, `tests/e2e.rs`, `tests/polish.rs`, `tests/calls.rs`, `crates/mediad/**` | Frozen. A demo answer a slice needs is a `// CONTRACT:` note for the integrator. |
| `tinyclient/src/gui/state.rs` | Slice A, except the `load_*` list functions (`load_inbox`, `load_spaces`, `load_tree`, `load_directs`, `load_row`, `refresh_row`), which are slice B's. Other views keep their own `State` and take changes in their `*_changed` hook. |
| `Cargo.toml` files | Add only your own dependency lines. Telegram owns one current-thread tokio runtime. Signal's feature links rustls for Signal's sockets. The other networks stay on the system TLS. |

New files go in a directory named after your module and are declared from your own file
(`adapters/discord/*.rs` from `discord.rs`, `gui/pane/*.rs` from `pane.rs`), so no shared `mod`
list changes; a new top-level `gui/<name>.rs` is declared in `gui/mod.rs` by slice A on request.
Tests go in your own files or a new `tests/<slice>.rs`. A gap in the contract is a
`// CONTRACT:` comment where it was worked around, for the integrator.

| | Slice | May edit | Implements or consumes |
|---|---|---|---|
| A | Shell foundation | `tinyclient/src/main.rs`, `client.rs`, `gui/mod.rs`, `gui/state.rs` (above), `gui/layout.rs`, `gui/theme.rs`, `gui/components.rs`, `gui/components/*`, `gui/assets.rs`, `gui/time.rs`, `gui/signin.rs`, `gui/signin/*`, new `gui/app/*` (menu bar, window states, overlays), `packaging/**` | Tokens and components of `design/polish/01-system.md`; every overlay (menu, popover, modal scrim) inside the window; window states from `Status.keychain` (`reading`, `waiting`, `denied` → `ReadSessions`), an account's `detail`, `reconnecting`, `required`; starting chatd with `protocol::launch::{chatd_answers, start_chatd}`, keeping the last snapshot behind "Reconnecting…", three restarts in 30 s, re-reading on `Status.started` changing or `reset`; socket timeouts in `client.rs`; `ErrorCode::TooLarge` and `Unsupported` ("versions differ") in words; `install_panic_hook("tinyclient")` and the crash-restart toast from `crash.log`; menu bar, ⌘W hides, window frame and prefs restored (last conversation, sidebar mode, Details switches, pane width). |
| B | Shell lists | `gui/sidebar.rs`, `gui/sidebar/*`, `gui/rail.rs`, `gui/people.rs`, `gui/people/list.rs`, `gui/people/hub.rs`, `gui/people/presence.rs`, `gui/people/status.rs`, the `load_*` functions of `gui/state.rs`, new `gui/home/*` | Inbox by `Inbox` (its rules are chatd's), day headers from `updated`, one Apps row from `bot` and `counts.apps`, chips from `counts`; `Watching.rows` for every list on screen (previews); People sections from `Around` (`in_call`, `online`, `recent`, `requests`), never bots; the rail's one number (`AccountStatus.attention`) and dots, its own picture fetched with `Fetch`; the switcher (`Find`, Needs you, Recent); the four homes: Discord (`Home` DMs, `Shelf::Requests`, `InVoice`, `Folders` of Spaces, `Space.folder` / `muted`, `opted_out` under "Browse", `Group.muted` collapsed, `followed` threads), Slack (`Tree`, `Group.unread_only`, `quiet` rows folded, `Threads`), Telegram (`Home` with `pin`, `Folders` chips and `folder`, `Shelf::Archive`, `Topics`, `special`, `mark`, `seen`, `preview_from`), Teams (`Home` chats, `meeting` 14-day fold, `special` Saved, `hidden`, teams' `opted_out` channels); `Presence::Busy`, `Person.emoji`, `activity`, `title`, `utc_offset` on rows. |
| C | Shell conversation and panes | `gui/conversation.rs`, `gui/conversation/*` (but `emoji.rs`), `gui/people/members.rs`, new `gui/pane.rs`, `gui/pane/*` | **P0**: a thread composer never posts to the conversation the user left (put the thread away on every switch, R2). Right pane kinds and following (07 §1), one width 300 (260–420), landing at the first unread, per-conversation memory (scroll anchor, remembered thread, last 50), Escape ladder; header from `Conversation::subtitle()`, `read_only`, `special` (no composer for Service), `mark`; `Pinned` for the pins; `Change::Upload` progress and Cancel (`CancelSend`) on a pending row; a pending row keeps its place and time; `rich.rs` span ranges never panic. |
| D | Shell profile, info pane and card | `gui/people/card.rs`, `gui/people/info.rs`, `gui/people/shot.rs`, new `gui/profile/*` | `Profile {person, space}` with the typed fields in the fixed order (06), `contacts` masked until clicked, `warning`, `away`; `ConversationInfo` (description, members, online, created, creator, `notify`, `pinned`, `external`, `link`) and `SpaceInfo` from the Space's name; `SetMute`, `Leave` (one confirm), `CloseDirect`, `Relate`; `Shared` from the cache labelled as such (`complete: false`) and "Search all" as `search: true`, counts only from `total`; the floating card 300 wide, 64 avatar. |
| E | Shell composer and pickers | `gui/composer.rs`, `gui/composer/*`, `gui/input.rs`, `gui/conversation/emoji.rs`, new `gui/picker/*` | `Send.with` (`Outgoing`): attach, paste and drop staging paths (pasted pixels to `$TINYCLIENT_DIR/outbox/`), per-file `spoiler`, `as_file`, `original`, refusals checked against `AccountStatus.can` before staging; `silent` (Option-Return where `can.silent`), `suppress_embeds` (the preview chip), `ping` on replies, `pick` from the picker; one picker with Emoji (Unicode list local, custom from `Catalog` `Emoji`), GIFs and Stickers tabs, each only where `can` allows, asked on tab open; autocomplete; the `@everyone` confirm from `ConversationInfo.members`; `input.rs` IME ranges never panic. |
| F | Discord and Slack adapters | `adapters/discord.rs`, `adapters/discord/*`, `adapters/slack.rs`, `adapters/slack/*`, `crates/login/**`, `tests/discord.rs`, `tests/slack.rs`, `tests/fixtures/{discord,slack}/**` | Discord: `guild_folders` → `Context::folders`, server mute and hide-muted → `space_flags`, opt-in → `opted_out`, muted categories → `Group.muted`, message requests → `Special::Request`, bot DMs `bot`, joined threads `followed`, `Context::activity` from presences and voice states (friends in voice reported as occupants), `ProfileIn` (nickname, roles, joined), `ConversationInfo`, `SpaceInfo`, `SetMute`, `Leave`, `CloseDirect`, `Pinned`, `SearchShared`, `Catalog` (READY's emoji and stickers, `/gifs/search`), `SendWith` (attachments, `SPOILER_`, flags `silent` / `suppress_embeds`, `allowed_mentions.replied_user`), `capabilities` from `premium_type`; never a per-row preview fetch. Slack: sections' `unread_only`, app and bot DMs `bot` (Slackbot too), guests and external `mark`, `details` (title, `tz_offset`), status emoji through `activity`, huddles, `Previews` (`conversations.history limit=1`, paced), `OpenThreads` (`subscriptions.thread.getView`) → `followed`, `ConversationInfo`, `SetMute`, `Pinned`, `SearchShared` (`files.list`), `Catalog` (`emoji.list`), `SendWith` (`files.getUploadURLExternal` …), `schedule`. |
| G | Telegram and Teams adapters | `adapters/telegram.rs`, `adapters/telegram/*`, `adapters/teams.rs`, `adapters/teams/*`, `tests/telegram.rs`, `tests/teams.rs`, `tests/fixtures/{telegram,teams}/**` | Telegram: no Space (rows with no `space`), `filing` (folders from the dialog filters' rules, archive, pins), `Context::folders` with the folders' own pins, `listed` only for people, groups, bots and the service chat, `special` Saved and Service, `mark` (verified, scam, fake), `seen` from `read_outbox_max_id`, topics as `Thread` rows under the forum with their pins, `OpenHome`, `Previews` (paced), `ProfileIn` (admin title), `ConversationInfo`, `SetMute`, `Leave`, `Pinned`, `SearchShared` (with counters), `Catalog` (saved GIFs, `@gif`, sticker packs), `SendWith` (`saveFilePart` in 512 KB parts, albums, spoiler, as file), `silent`, `schedule`. Teams: chats with no Space, `meeting`, bot chats `bot`, Notes `Special::Saved`, `hidden` (unhidden by a new message), team channels' `opted_out`, `Presence::Busy` and `activity` (in a meeting, presenting), out of office in `Profile.away`, `details` (title, department), `Context::preview` from `lastMessage`, `seen`, `ConversationInfo`, `SetMute`, `SendWith` (OneDrive, second token). |
| H | Media and sending in chatd | `chatd/src/blobs.rs`, `blobs/*`, new `chatd/src/upload.rs`, `upload/*`, `tests/blobs.rs`, new `tests/upload.rs` | One upload helper for F and G: a file read from its path in bounded parts, progress through `Context::upload`, cancel, a failure that names the file; the catalog previews' files under `media/<network>/pick/`, deleted when the picker closes, custom emoji in the 48 px cache; the on-screen rows' avatars and previews fetched with at most 4 in flight; each account's own picture fetched at sign-in (the rail's). |
## Working in one checkout

- One cargo command at a time, `-j 6`. Slices A and B share the `chatd` crate, so someone else's
  half-written file can break your build: check with `cargo check -p chatd` and say so, do not fix it.
- Never run `chatd` without `TINYCLIENT_DIR`. A scratch directory never reads the keychain; a test
  hands an adapter its session in `TINYCLIENT_SESSION_DISCORD` / `TINYCLIENT_SESSION_SLACK` and points
  it at a local fake with `TINYCLIENT_DISCORD_API`, `TINYCLIENT_DISCORD_GATEWAY`, `TINYCLIENT_SLACK_API`,
  `TINYCLIENT_SLACK_SOCKET`; Google Chat's tests put one fake behind `TINYCLIENT_GOOGLECHAT_API` and
  hand the session in `TINYCLIENT_SESSION_GOOGLECHAT`. Telegram and Signal have no HTTP to fake: `TINYCLIENT_TELEGRAM_FAKE` and
  `TINYCLIENT_SIGNAL_FAKE` put a scripted wire under the adapter instead (`adapters/*/fake.rs`). In a scratch directory `SignIn` runs only a helper the test names in
  `TINYCLIENT_LOGIN`, and a session an adapter saves goes to `session.<network>` in that directory.
- Slices F, G and H share the `chatd` crate, and A to E the `tinyclient` crate: someone else's
  half-written file can break your build. Check with `cargo check -p chatd` (or `-p tinyclient
  --features gui`) and say so; do not fix it.
- Notifications: chatd decides and posts (`notify.rs`, through the `notifier` library; rules tested against `notifier::Fake`). The window reports its focus and draws the taskbar or Dock count. Sounds play through `mediad --sound`.
- Left for later, with room kept: inline playback of a message video or MP4 GIF (those still open in the system's player), Discord's per-server file limit (boosts) and Telegram's boosted packs in `Capabilities`, picker recents in SQLite.
