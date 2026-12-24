# Threat model

Community extensions add an untrusted-code boundary. Wasmi runs without WASI or
native handles, with compilation, fuel, stack, linear-memory and output limits. The
only imports are the capability-gated `serein` host functions (preview), each declared
in the manifest and granted by the user, which copy bytes into plugin memory and never
expose host pointers. With `network` (preview) a plugin reaches only the exact HTTPS
origins it declares and the user approved, through public, pinned addresses without
cookies, proxies or Serein credentials; anything the same plugin can read, including
the `message_journal`, can therefore leave the device to those origins, and the consent
dialog says so. Plugin secrets never enter Wasm: the host fills `{{secret.<id>}}`
placeholders only for each secret's declared origins and redacts echoed values from
responses, though a declared origin that is hostile receives the value by design.
Plugins exchange data only through topics the user approved per provider, subscriber and
topic; a subscriber sees only what a provider broadcasts, but data a reading plugin
broadcasts can leave the device through a subscriber with `network`, which the
Connections list warns about. Message hooks run only in channels where the user switched
them on: a send hook reads and may rewrite drafts there, and, with automatic sending
chosen, its rewrite is sent without review; an annotating plugin reads that channel's
messages and can only add notes the host renders as plain text. A notification plugin
sees the sender and preview of every alert Serein would show and may reword or hide it,
but cannot create alerts, silence sounds or delay one past 1.5 s. Plugin pages show only
text the plugin returns, drawn by the host as plain text in bounded rows; they read nothing
from the client themselves. Histories, kept deleted rows and call captions are likewise
plugin-supplied plain text, labelled with the plugin's name and never sent to Discord. A
`files` plugin reaches only its private folder and the folders and files the user picked
for it through the system picker; paths are relative, `..` and symbolic links are refused,
and the plugin never learns full paths. A media worker stays loaded only during a call,
inside the same sandbox with a 64 MiB memory cap and per-batch fuel, and sees only what
the host puts in its batches. An archiving plugin can make the host download only signed Discord CDN attachment links
it names, without redirects or credentials, into its own folder within its data limit.
Catalog source tokens stay in the system credential store
and are sent only to the origins the user set for that source, rechecked on every
redirect; packages from any source keep their pinned hashes. With `media_packets` or `media_audio` that includes the
decrypted audio and video of everyone else in the call, which a plugin with `network` or
`files` can send away or keep; the consent dialog says so, and nothing is tapped unless
such a plugin runs. Only explicitly granted, user-selected context crosses that boundary.
The host renders validated descriptions and requires Apply for composer changes;
plugins cannot dispatch arbitrary Discord commands. Optional app snapshots have
separate grants for account/conversation context, channel directory, ordinary loaded
timeline rows, members, presence, voice state, read state and local reading settings.
The host exposes bounded data only, never credentials or raw media. Typed navigation,
clipboard, notice, existing-call and reading-setting proposals require explicit user
confirmation and revalidation in the ordinary host control path. Background handlers
cannot emit proposals. Permission/account changes invalidate copied app context;
voice actions also bind the original call request. Catalog downloads use a separate
credential-free client with bounded bodies, validated/pinned public DNS results,
redirect checks and expected hashes/lengths. Consent binds the reviewed flag and
exact artifact hash, so a cancelled local import cannot substitute for a catalog
release. Catalog review and hashes do not eliminate host/runtime vulnerabilities
or protect against a compromised catalog maintainer. Local extension data is
unencrypted; same-user filesystem tampering is outside the Wasm sandbox.

Agent access (preview, fork only) adds a second untrusted caller: local AI agents that reach
the signed-in account through an MCP server inside Serein. It is off by default, turned on
behind a warning, and runs only while an account is signed in. The listener binds
`127.0.0.1` and has no option for another address. Every request needs a paired agent's
random 256-bit bearer token, of which only a SHA-256 digest is stored. Requests with an
`Origin` header or a `Host` other than loopback are refused, so a web page cannot use it
directly or through DNS rebinding. Heads, bodies, connections, read time, queued calls,
replies and requests per agent are bounded. Tool calls run on the thread that owns the client
state, which looks the agent and its server list up again, so a revocation applies to calls
already in flight. Tools see only servers the user chose and channels the account can view;
private threads are not exposed, and private conversations only as described below. Messages are read only from channels the user turned on
for that agent one by one, with their public threads; none are on at first, and reading there
does not ask. An agent can change channels, roles and channel
permissions, server settings and invites, publish forum posts as the user, send, edit, react to,
pin and delete messages, send polls, manage threads, list members and
give or take their roles, manage emoji and stickers, manage webhooks and connected apps,
create servers, and with the Moderation area set nicknames, time out, kick, ban and prune members and
read the audit log. A prune needs a count for the same period first, which the question shows. Each of these areas is set per agent to Off, Ask or Allow, and tools of an area
that is off are not offered. An
existing message can be edited, deleted, pinned or reacted to only after an agent received it, so
the window can show its author and the start of its text as last seen. The profile area covers
the whole account: it reads and changes the user's profile and per-server profiles, sets their
status, changes notifications and reorders their server list, which tells the agent the names of every server the
user is in, shared or not. Four more areas reach beyond the
chosen servers. Friends gives the agent the user's friends, requests, notes and blocked and ignored people, and
lets it change them. Direct Messages covers only the people and groups the user picked for that
agent, none at first: it reads and writes there, and starts or changes group conversations. A
group the agent created is picked for it. Bots lists and runs slash commands and presses buttons
on messages the agent received, in chosen servers. Memberships looks invites up, joins, leaves
and deletes servers; a joined server is not shared with the agent. A challenge Discord raises
is never answered: the change fails and the user can do it themselves. An area added after an agent was paired stays Off for it; new
agents start at Ask, except for areas that reach beyond the chosen servers, which start Off. Ask shows every
value of the change in a window whose Approve button becomes active only after a short delay;
closing it declines, and an unanswered question expires after 10 minutes. Allow still asks
before deleting a channel or role, revoking an invite, clearing channel permissions, granting
moderation or admin permissions, removing a denial, opening a channel to or changing
`@everyone`, moving a role that holds such permissions, or changing verification or the
content filter, posting or editing text that mentions anyone, replying
with a ping, deleting any message or thread, a kick, ban or prune, sending or accepting a friend request, removing a friend,
blocking or unblocking, the first message of a private conversation, creating or leaving a group or changing who is in it, running a bot
command, pressing a button, joining, leaving, deleting or creating a server, creating, moving or
deleting a webhook, removing an app, resuming paused invites, deleting an emoji, sticker or
forum tag, or giving a role that holds moderation or admin permissions in the server or any
channel. It also asks after 60 unasked changes by one agent in an hour, and sooner for posts
webhooks, friends, bots and memberships (10), messages (20) and for members, moderation, the profile, emoji and stickers (30). The user's own
permissions and role rank bound every change, and access, rank and approval are checked again
immediately before sending. One request is sent to Discord at a time, reads included, at least
5 seconds apart across all agents, and changes are never retried automatically; an unconfirmed result is reported as unknown. There is no tool for
raw API requests, credentials, lifting a ban, server ownership, message requests from strangers or bot commands in private conversations, and a webhook's
address, which lets anyone post, is never returned to an agent. Under Allow, text
that misleads an agent can still cause any change that does not ask.
Pictures come only from one folder the user picks, named by plain file name: paths, links and
other streams are refused, files are bounded, and still pictures are decoded and encoded again
(an animated emoji is sent as its validated GIF), so other files cannot leave the folder this
way. The approval window shows the picture that is sent; it is read before the question, so
replacing the file afterwards changes nothing. The agent is told the folder's path. A created
server is shared with the agent that asked for it. Listing members gives an agent other
people's names, IDs and roles.
Agents get no tool that changes their own access. Not addressed: software running as the
same user can read a token from the agent's own configuration or edit Serein's local files;
loopback HTTP is unencrypted; what an agent reads, private conversations included, can leave the device through that agent;
an app's command or button can do anything the app allows, which the question cannot show;
and messages, and channel, role, member, app and server names, are other people's text that may try to instruct it.
Discord prohibits automating user accounts, and no control here removes that account risk.

Protect session credentials, private messages, draft integrity, account isolation and platform permissions. Trust Discord as the service endpoint, but validate transport origins, lengths and response shapes. Server authorization is authoritative.

Credentials are non-serializable, non-Clone, redacted, zeroized in owned Rust buffers where practical, and saved through the OS credential store by default. The explicit Storage opt-in permits bounded unencrypted login files when an OS save fails; see [storage policy](storage-policy.md). Same-user software, administrators and backups can read those files. Temporary copies exist inside HTTP/WebSocket/JS/platform engines; no universal memory-erasure claim is made. A password is never entered into a Rust form. The login bridge is limited to its own newly-created Discord webview and never searches other apps or profiles.

Threats addressed: redirected Authorization leakage, header injection, bot-session substitution, oversized REST/WebSocket input, partial-update corruption, stale session callbacks, uncontrolled queues, automatic ambiguous-write retries, disk account mixing, plaintext-token files without explicit consent and background data collection.

Open risks: unofficial Discord account policy; third-party login page or platform-engine compromise; native dependency supply chain; untested embedded challenge/QR handoff; local users/backups reading unencrypted SQLite; sophisticated permissions/event gaps; incomplete event/subscription coverage; Markdown/font/accessibility coverage; and OS keychain denial/unavailability. No encryption is downgraded for voice; voice is unavailable.

Do not report secrets or raw HTTP/Gateway payloads. Error UI uses fixed categories. Default tests use synthetic markers and local transports. No live network account testing in CI.

Dependency audit policy uses `cargo audit --deny warnings`. ZIP parsing is pinned to
9.0.5 to address RUSTSEC-2026-0367/0368/0369; updater extraction still rejects links
and special files and never invokes bulk archive extraction. Narrow informational
exceptions in `.cargo/audit.toml` cover `ttf-parser` and the standalone `zvariant`,
`zvariant_derive` and `zbus_names` crates. The latter were folded into zbus 6; our
pinned zbus 5 and upstream portal, accessibility, tray and Secret Service dependencies
still require them. These are maintenance warnings, not ignored vulnerabilities.
Reassess these exceptions when the upstream dependency stack migrates to zbus 6.
The audit configuration ignores `RUSTSEC-2026-0387`, which currently affects `crypto-bigint` 0.5.5
(timing variability in operations intended to be constant-time). The affected paths are DAVE
P-256 signing-key generation and MLS key-package validation in `crates/discord-voice`. The DAVE
path arrives via `davey` -> `p256 0.13` -> `elliptic-curve` -> `crypto-bigint`; the MLS path arrives
via `openmls` -> `openmls_rust_crypto` -> `hpke-rs-rust-crypto` -> `p256 0.13` / `p384 0.13`. The upstream
dependencies have not yet migrated to `crypto-bigint >=0.7.6`. The voice subsystem owner maintains
this acceptance until both paths use compatible patched releases. It also ignores
`RUSTSEC-2026-0620`, an arithmetic bug in the AVX-512 backend of `curve25519-dalek` 4.1.3
(via `openmls` -> `ed25519-dalek` / `x25519-dalek`). Version 4.x enables that backend only on
nightly; Serein builds on the pinned stable toolchain, so the affected code is not compiled. The
fix is 5.1.0, which the dalek 2.x crates do not accept yet. These are the only vulnerability
exceptions. The other ignores in `.cargo/audit.toml` are informational "unmaintained" notices for
transitive crates without an independent update path: `ttf-parser` (RUSTSEC-2026-0192, via
`winit` -> `sctk-adwaita` -> `ab_glyph` -> `owned_ttf_parser`, so a newer egui pin does not remove
it) and `zvariant`, `zbus_names` and `zvariant_derive` (RUSTSEC-2026-0370 to -0372, via zbus 5). The audit also reports yanked crates, so a withdrawn release shows up as a warning.

The direct `pulldown-cmark` pin is now 0.13.6, addressing RUSTSEC-2026-0433's quadratic
nested-image wikilink parsing. Serein uses the default parser or enables only strikethrough;
it does not enable the affected `ENABLE_WIKILINKS` option. The patched release is used
without adding an advisory exception. See the [upstream fix](https://github.com/pulldown-cmark/pulldown-cmark/pull/1186).

Explicit public attachment hosting adds Catbox as a third-party recipient of one
user-selected file only after per-file consent. Anyone with its returned link can
read the unchanged file and embedded metadata; there is no private-hosting or remote
erasure guarantee. The independent fixed-origin credential-free transport refuses
redirects/retries, bounds streams/responses and validates returned file URLs. Consent
binds the stable selection key, filename/size and original session/conversation;
replaced selections and stale sessions cannot silently upload another file or
insert into another draft.
A concurrent writer restoring identical metadata remains outside observable file
change detection. The dialog offers explicit Copy/Add actions and never sends a
Discord message automatically. Cancellation can leave remote bytes without a link.
