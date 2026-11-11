# Google Chat fixtures

Hand-written. Shape from our capture, values invented.

The shapes come from our own capture of the Chat web client (capture1: Firefox 158, desktop Linux,
2026-11-11, research notes "live findings" V1-V16). No byte here was copied from that capture,
which came from a real account. Every person, space, id, time, token and cookie is made up:

| Invented | Value |
| --- | --- |
| Me | Sam Example, `100000000000000000001`, sam@example.invalid |
| People | Ada Example `100000000000000000002`, Bo Example `100000000000000000003` |
| Spaces | Fernhill Collective `AAAAfake01` (read), Orchard Notes `AAAAfake02` (2 unread), Quarry Reading Group `AAAAfakeN1` (read state field 16 = 1: not one of ours, left out) |
| Direct messages | with Ada `AAAAfakeD1` (1 unread), with Bo `AAAAfakeH1` (hidden) |
| Messages | `fakeMsg0001` and on: 11 characters, as the web client's ids are |
| Times | microseconds from 2026-11-11 09:00 UTC (`1794387600000000`) |
| Registration | id `00000000-0000-4000-8000-00000000fa4e`, handle `f00df00df00df00df00df00df00df00d`, key `fakeKEY0001` |
| Tokens | XSRF `fakeXSRF0001` (+1 per page load), `gsessionid` `fakeGSESSION0001`, SID `fakeS001`; all made by the fake |

| File | What it is | Shape from |
| --- | --- | --- |
| `bootstrap.html` | `GET /` signed in, trimmed to one `WIZ_global_data` (`SMqcke`, `S06Grb`, `qwAQke`, `cfb2h`, `WZsZ1e`, `FdrFJe`) and two `AF_initDataCallback` blocks. The fake fills `{{XSRF}}`, `{{ACCOUNT}}` and `{{DS0}}` | V1 |
| `world.json` | The `dfe.w.pw` listing inside `ds:0` (and the `paginated_world` reply): field 1 one `dfe.w.ws` section, 2 a token, 3 the account revision, 4 the flat list of entries. Entry: 1 conversation ref, 2 revision, 3 the time the listing orders by, 4 read state (2 last read, 4 unread, 9 hidden at, 16 whether I am in it, 22 role), 5 name, 6 the people of a DM, 20 the people a group is named after | V12, spec §6.1-6.2 |
| `settings.json` | `dfe.uset.gus`, empty: the adapter does not read it | V1 |
| `registration.json` | `dfe.cr.rr`: 1 `[uuid]`, 2 the registration: 2.2 `[null, path, [topics]]`, 2.3 `[created s, ns]` as numbers (the fake writes the time the page is made in place of `{{CREATED_S}}`), 2.4 `[3600]`, 2.5 the 32-hex handle, 2.6 the key; 3 = 1. In the page it sits at field 10 of the `dfe.w.pw` listing | V5, live findings 3 E1 |
| `topics.AAAAfake01.json` | `list_topics` reply (`dfe.t.lt`) for Fernhill: threads oldest first, one a system message (field 28 = 2) | V13a, spec §8.5 |
| `topics.AAAAfake02.json` | the same for Orchard Notes, the last two unread | V13a |
| `topics.AAAAfakeD1.json` | the same for the direct message with Ada | V13a |
| `signin.html` | Google's sign-in page as the adapter sees it: `qwAQke` = `AccountsSignInUi` | V0, V1 |
| `challenge.html` | A verify-it's-you page: no `WIZ_global_data` | design §3.3 item 3 |

What the fake (`tests/support/googlechat_fake.rs`) builds in code instead of reading from a file,
because it depends on the request: the `create_topic`, `mark_group_readstate`, `chooseServer` and
`refreshCreds` replies, the channel's frames (the token, a watch accepted from its field 1 or its
resume refused, watermark batches), the binary event envelopes (base64 inside the frame, payloads
at field 8 with the kind at payload field 12, V8 and V22), and the catch-up replies (`dfe.cu.cu`,
the same envelopes as positional arrays, live findings 2 V11). The live `paginated_world` reply is
`world.json` with the account revision set to now and what a test marked as missed applied; with
field 9 = 1 it also carries `registration.json` at field 10.

`ds:0` nests as live findings 3 (E2) found it: element 3 is the page's own listing request and
its `dfe.w.pw` reply, whose field 10 is `dfe.cr.rr`; `dfe.uset.gus` is element 7's second entry.

Where the capture did not show a shape, the fake's choice is marked `[U]` in its source: the body of a lost session (400 `Unknown SID`), a refused
chooseServer and a 429. As live findings 2 found, `["noop"]` is the first frame of every long poll
after the first, and an idle poll carries a watermark batch every 20 s.
