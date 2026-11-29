# tosk

Full-screen terminal client for `toskd`. One window holds several sessions as tabs. It talks to `toskd` over the protocol from `docs/tosk-protocol/` and starts the daemon when it isn't running.

The interaction ideas (block feed with folding tool calls, `@` file picker, `/` commands, session picker, Esc to cancel, double Ctrl+C to quit) come from looking at how toad behaves. No code, text or styles are taken from it.

## Components

![tosk components](./diagrams/components.png)

| Component | Responsibility |
|---|---|
| `main` | Resolves `TOSK_HOME` and the launch directory, connects, sets up the terminal, runs the loop, restores the terminal |
| `daemon` | Connects to `toskd.sock`, starting `toskd` if needed, as described in `docs/toskd/` (Start) |
| `client` | Reader task that turns socket lines into `AppEvent`, writer task that sends request lines |
| `app` | All client state and `App::update`: takes one `AppEvent`, changes state, returns `Effect`s |
| `tab` | One session: history, live preview, local notices, input, scroll and fold state |
| `feed` | Builds blocks from history, notices and preview; turns a block into styled text |
| `markdown` | Assistant text to styled text: `pulldown-cmark` for parsing, `syntect` for code blocks |
| `files` | File list of a workspace for the `@` picker (`ignore`), fuzzy matching (`frizbee`) |
| `keys` | Maps a key or mouse event to an `Action` for the current focus and popup |
| `popup` | State of the popups (`@` files, session picker, rewind picker), the command list and the helpers they use |
| `ui` | Draws `App` into a ratatui `Frame` |

## Main loop

- Everything goes through one `mpsc` channel of `AppEvent`: terminal input (crossterm `EventStream`), server messages from the reader task, connection changes, finished file listings and a 100 ms tick.
- The loop takes an event, calls `App::update`, runs the returned effects and redraws if `App` says something changed. The tick redraws only while a spinner or a flash message is on screen.
- `App::update` does no IO. Effects are data: `Request(Request)` (built with `ClientRequest::into_request`), `Copy(String)`, `ListFiles(PathBuf)`, `Reconnect`, `Quit`. The loop runs them: writes the request line, writes an OSC 52 sequence, spawns `ignore` in `spawn_blocking`, spawns `daemon::connect`, leaves the loop.
- `App` picks request ids itself and keeps `pending: HashMap<u64, Pending>` saying what each request was for (`Create {tab, text}`, `Open {tab, upto}`, `Send {tab, text, turns}`, `History {tab, upto}`, `Rewind {tab, mode}`, `List`, `Cancel`, `Close`). A response is matched by id and handed to the right tab. Responses for a tab that is already closed are dropped.
- `toskd` answers the requests of one connection in order, so the latest `session/history` response is always the newest data.
- Tabs have a local `TabId`, because a new tab has no session id yet. Events are routed by `session_id`. Events of sessions without a tab are ignored.

## Terminal

- Alternate screen and raw mode through `ratatui::init`, which also restores the terminal on panic.
- Bracketed paste is on. A paste goes into the input as one insert, line breaks included, and never sends the message.
- Mouse capture is on: the wheel scrolls the feed, a click on a tab switches to it, a click on a tool header folds or unfolds it. Native text selection then needs Shift+drag in most terminals. A whole block can be copied with `y` (see Keys).
- If the terminal supports it (`supports_keyboard_enhancement`), `tosk` pushes `DISAMBIGUATE_ESCAPE_CODES`, so Shift+Enter differs from Enter. Without it Shift+Enter is plain Enter, and Alt+Enter or Ctrl+J give a new line.
- Colors use the terminal palette (ANSI colors, bold, dim, reverse), so `tosk` follows the terminal theme. Only code blocks use 24-bit colors from `syntect` (`base16-ocean.dark`).
- UI text is in English.

## Screen

```text
 ⠋ add a compaction test · tosk │ ● why toskd won't start · tosk │ new session · blog
─────────────────────────────────────────────────────────────────────────────────
 › add a compaction test

 ✓ read_file crates/tosk-core/src/session.rs
 ✓ edit_file crates/tosk-core/src/session.rs
   - let tail = history.split_off(keep);
   + let summary = summarize(&history).await?;
 ✓ shell cargo test -p tosk-core compaction
   test compaction_keeps_last_user ... ok
   test compaction_replaces_history ... ok
   test result: ok. 3 passed; 0 failed

 Added `compaction_replaces_history` to session.rs. Now checking clippy.

 ⠋ shell cargo clippy -p tosk-core

 ⠋ working · 12s                                              ctx 34.2k
 ┃ also check the empty history case_
 enter send · esc cancel · alt+t new · alt+r sessions · f1 help
```

From top to bottom:

| Row | Height | What |
|---|---|---|
| tabs | 1 | one entry per tab, the current one in reverse video |
| feed | rest | blocks of the current tab |
| status | 1 | flash message if any, otherwise turn state; on the right the input tokens of the last assistant message |
| input | 1-8 | text area of the current tab, grows with its lines, then scrolls |
| hints | 1 | keys for the current focus |

Popups (`@` files, `/` commands, session picker, rewind, confirm, help) are drawn inside the feed area, right above the input or centered, so the status row stays visible.

## Tabs

![tab states](./diagrams/tab.png)

| State | Means | Icon |
|---|---|---|
| `Draft` | new tab, no session yet | |
| `Creating` | `session/create` sent | spinner |
| `Opening` | `session/open` sent, history not drawn yet | spinner |
| `Idle` | session open, no turn running | `●` if a turn ended while the tab was not current |
| `Running` | a turn is running | spinner |
| `Disconnected` | connection to `toskd` lost | `✗` |

- Start: `tosk` takes no arguments. It opens one `Draft` tab whose workspace is the canonical current directory.
- A `Draft` tab turns into a session only when the first message is sent: `session/create`, then `session/send`. Opening and closing `tosk` without typing leaves no empty sessions in the database.
- Alt+T opens a new `Draft` tab in the launch directory.
- Tab title: the first line of the first user message in the tab's history or preview, trimmed and cut to 100 characters (the same rule as `title` in `session/list`), or, until history loads, the session's `title` from the picker (`SessionInfo.title`), or `new session`. It is cut to 24 columns. If the workspace is not the launch directory, ` · <workspace dir name>` follows.
- After a failed turn the icon is `✗` until the next message is sent.
- If the tabs don't fit, the row scrolls so the current tab is visible, with `‹` / `›` at the cut sides.
- A turn that ends in a tab other than the current one sets `●` on it. Switching to the tab clears it.
- `Running` is set when any event of the session arrives other than `turn_*`, or when `session/send` succeeds. Any `turn_*` sets `Idle`.
- A turn can end before the `session/send` response arrives (responses and events are not ordered). The tab counts `turn_*` events, and `Pending::Send` keeps the count at send time. If the count changed by the time the response comes, the response does not set `Running`. A tab opened in the middle of a turn started by another client shows `Idle` until the next event of that turn.
- Closing a tab (Alt+W or `/close`): a tab without a session or a `Disconnected` tab is just removed; otherwise `session/close`. If its turn is running, `tosk` asks first (`turn is running and stops unless another client has this session open. close? y/n`), because closing the last subscription closes the session in `tosk-core` and cancels its turn.
- Closing the last tab opens a new `Draft` tab. There is always at least one tab.
- The same session never has two tabs. Opening it from the picker switches to its tab.

## Feed

A tab keeps three lists:

| List | Source | Lifetime |
|---|---|---|
| `history` | last `session/history` response | until the next reload |
| `preview` | items made from events and from the message just sent | until a reload that covers them |
| `notices` | local blocks: turn failed, turn cancelled, compaction failed, rewound | as long as the tab, not stored anywhere |

![drawing a session](./diagrams/draw.png)

- After `session/open` succeeds, the tab requests `session/history`. Events that arrive before or after are added to `preview`.
- A tab that joins a running turn can get history that already holds the start of what the preview shows, because the agent stores an assistant message before it sends `tool_started`. When a history response contains the `call_id` of a preview tool item, that item and every preview item before it are dropped. Text chunks after the last stored step can still repeat until `turn_*`, as the protocol docs allow.
- Every preview item gets a number from a counter of the tab. On a `turn_*` event the tab sends `session/history` with `upto` = the next number. When that response arrives, `history` is replaced and preview items with numbers below `upto` are dropped. Items that came later belong to a newer turn and stay. Until the response arrives, the old preview stays on screen, so the answer does not blink.
- A notice is created as a preview item, so it shows at once. When the reload that covers it arrives, it is anchored after the last message of the new history and stays there.
- A `rewound` event reloads history the same way as `turn_*`: `session/history` with `upto`, preview items below it dropped. History can get shorter. Notices anchored after a message that is gone are dropped, and so are fold states keyed by the index of a message that is gone.
- The message just sent is shown right away as a preview user item. If `session/send` fails, the item is removed, the text goes back into the input if the input is empty, and the error is flashed.
- `NotOpen` from `session/send` means the agent of the session died (see `tosk-protocol`, Subscriptions). The tab goes to `Opening`, sends `session/open`, reloads history and then sends the same text again, once. A second `NotOpen` is handled like any other error.

Blocks in order: history blocks with anchored notices in between, then preview blocks.

| Block | From | Shows |
|---|---|---|
| user | `Message::User` (with its index in `history`), preview user item (no index) | `› ` and the text |
| assistant | `Message::Assistant` text, preview `chunk`s | markdown |
| tool | each `ToolCall` with its `ToolResult` (matched by `call_id`), preview `tool_started` / `tool_finished` | see Tools |
| compaction | `Message::Compaction` | `── context compacted ──`, unfolded: the summary as markdown |
| notice | `notices` | the error or `cancelled`, in red or dim; `rewound` and its paths, dim |

- The user message right after a `Compaction` message is the repeated question and is not drawn.
- Preview `chunk`s are appended to the last preview assistant block. A chunk that comes after a tool block starts a new assistant block.
- An assistant message with empty text draws only its tool blocks.
- Markdown is parsed again on every chunk. Rendered text of each block is cached by a fingerprint of the block's content, width and fold state, so only the growing block is redone.
- Block height comes from `Paragraph::line_count` (ratatui feature `unstable-rendered-line-info`) and is cached the same way.

Scrolling:

- The feed follows the bottom while it is at the bottom.
- PageUp, the wheel or moving the block cursor up stops following. The view then stays at the same line while new output arrives, and the status row shows `↓ new output` on the right.
- PageDown or the wheel down to the bottom, or `G` in the feed, starts following again.

Folding:

- Fold state is kept per tab by block key: `call_id` for tools, message index for compaction. It survives the reload that replaces preview with history.
- The default comes from the rules in Tools. Space, Enter or a click sets an explicit state that wins over the default.

## Tools

| Tool | Header | Folded | Unfolded | Default |
|---|---|---|---|---|
| `read_file` | `path` | header only | file content | folded |
| `write_file` | `path` and line count | header only | `content` with syntax highlight by file extension | unfolded |
| `edit_file` | `path` | header only | unified diff of `old` → `new` (`similar`, 3 lines of context), `-` red, `+` green | unfolded |
| `shell` | first line of `command` | header and the last 3 lines of output once it has finished | the whole output | folded |
| `memory` | `action scope/name` (`list` shows only the scope) | header only | for `write`: description and content as markdown; otherwise the result | folded |
| `skill` | `name`, and `/file` if given | header only | the result | folded |
| other | name and args as compact JSON | header only | args as pretty JSON, then the result | folded |

- Tool output arrives only with `tool_finished`. While a tool runs, its block is the header with a spinner.
- Header: status, tool name, main argument cut to the width. Status: spinner while running, `✓` green for `ok`, `✗` red for `error` and `failed`, `⊘` dim for `cancelled`.
- `error` and `failed` unfold by default and show the result text.
- An unfolded body shows at most 200 lines, then `… N more lines`. `y` copies the whole thing.
- Arguments that don't parse as the expected shape fall back to the `other` row.

## Status row

Left side, first match wins:

1. a flash message: info in the default color, errors in red, gone after 4 seconds;
2. `⠋ compacting context…` between `compaction_started` and the next `compaction_*`;
3. `⠋ working · 12s` while `Running`, seconds since the tab became `Running`;
4. `reconnecting…` while disconnected;
5. empty.

Right side: `↓ new output` when the feed is not following, otherwise `ctx 34.2k`, the `input_tokens` of the last assistant message in history.

## Input

- Each tab has its own text area (`ratatui-textarea`), so a half-written message stays in its tab.
- Enter sends. Shift+Enter (if the terminal reports it), Alt+Enter and Ctrl+J insert a line break.
- Text that is empty after trimming is not sent.
- Enter while the tab is `Running` does not send. It flashes `agent is working, esc to cancel` and keeps the text.
- Enter while disconnected flashes `not connected` and keeps the text.
- Up in an empty input, or while the input still shows an unedited history entry, replaces the input with the previous user message of this tab. Down goes forward, past the newest entry back to empty. In any other case Up and Down move the cursor in the text area.
- The text area keeps its own emacs keys (Ctrl+A/E/K/U/W/Y, Alt+B/F, Ctrl+←/→ and others), so no `tosk` key uses them.

### `@` files

- Typing `@` at the start of the input or after a space opens the file popup. The text between `@` and the cursor is the query.
- Files and directories of the tab's workspace are listed with `ignore::WalkBuilder` (respects `.gitignore`, skips hidden files), at most 50 000 entries, paths relative to the workspace, directories with a trailing `/`. The list is rebuilt each time the popup opens. While it builds, the previous list of that workspace is used, or `indexing…` is shown. With no matches the popup shows `no matches`.
- Matching is `frizbee` with default config (no typos). The best 10 matches are shown, matched characters in bold.
- Up/Down choose, Enter or Tab replace `@query` with `@path ` (a space follows). With no matches Enter closes the popup and sends the message, Tab does nothing. Esc closes the popup and keeps the text. A space or deleting the `@` closes it too.
- The path is sent as text. The model reads the file itself if it needs to.

### `/` commands

Typing `/` as the first character of the input opens the command popup, filtered by prefix.

| Command | Same as |
|---|---|
| `/new` | Alt+T |
| `/close` | Alt+W |
| `/sessions` | Alt+R |
| `/help` | F1 |
| `/rewind` | Esc twice on an idle tab |
| `/quit` | Ctrl+C twice |

- Enter runs the chosen command and clears the input. An unknown command flashes `unknown command /x` and keeps the text.
- `//text` sends `/text` to the agent.

## Session picker

```text
 ┌ Sessions · ~/projects/tosk ─────────────────────────── tab: all folders ┐
 │ › comp_                                                                 │
 │ • add a compaction test                                       5 min ago │
 │   why compaction drops the tail                               yesterday │
 │   rework config into config.toml                                 Nov 28 │
 └ enter open · esc close ─────────────────────────────────────────────────┘
```

- Alt+R or `/sessions` opens it and sends `session/list`. Until the response comes it shows `loading…`.
- By default it lists sessions whose workspace is the launch directory or inside it (`Path::starts_with`). Tab switches to all sessions, grouped by workspace, groups ordered by their newest session, with the workspace as a group header. Tab again switches back.
- Order inside a group: as `session/list` returns them, newest activity first.
- Row: `•` if the session has a tab, the title (or `(no messages)`), the time of `updated_at`: `just now`, `N min ago`, `N h ago`, `yesterday`, then the date.
- Typing filters by title with `frizbee`, matched characters in bold, best matches first. Backspace on an empty query does nothing.
- Up/Down choose, Enter opens: switches to the session's tab if it has one, otherwise opens a new tab in `Opening` and sends `session/open`. While disconnected the new tab is `Disconnected` and opens on reconnect. Esc closes the picker.
- `/sessions` and Alt+R while disconnected flash `not connected` and open nothing.
- `session/open` errors: `NotFound` and `InvalidWorkspace` close the tab and flash the error. `Busy` (the session is loading or closing) is retried every 200 ms, at most 25 times, then handled like the other errors.

## Rewind

Rolls the session back to one of the user's messages: that message and everything after it are deleted, its text comes back into the input, and files changed by `edit_file` and `write_file` since then are restored (see `docs/tosk-core/`, Rewind). Changes made through `shell` are not restored. There is no redo.

```text
 ┌ Rewind ───────────────────────────────────────────────┐
 │   add a compaction test                                │
 │ › fix the flaky daemon test                            │
 │   now run clippy                                       │
 ├───────────────────────────────────────────────────────┤
 │ › conversation and files   conversation   files        │
 └ enter rewind · esc close ─────────────────────────────┘
```

Opening, on an `Idle` tab with a session:

- `/rewind`;
- Esc twice in input focus with no popup open: the first Esc flashes `esc again to rewind`, a second Esc within 2 seconds opens the popup;
- `r` on a user block in feed focus: the popup opens with that message chosen. `r` on a preview user block does nothing.

On other tabs:

- `Running`, `Creating`, `Opening`: `/rewind` and `r` flash `agent is working, esc to cancel`. Esc on a `Running` tab cancels the turn as before.
- `Draft`: nothing happens.
- `Disconnected`: `not connected` is flashed.
- A tab whose history has no user message flashes `nothing to rewind`.

The popup:

- One row per user message of the tab's `history`: the first line of its text, cut to the width. The repeated question after a `compaction` message is hidden, as in the feed. Preview items are not listed. Messages have no time, so rows show none.
- Oldest at the top, newest at the bottom. The newest is chosen when the popup opens. At most 10 rows are visible, and the list scrolls to keep the chosen row in view.
- Under the list is the mode row: `conversation and files`, `conversation`, `files` (`all`, `conversation`, `files` in the protocol). The chosen mode has `›` and is bold. ←/→ or Tab switch it. Each time the popup opens, the mode is `conversation and files`.
- Up/Down choose a message. Enter closes the popup and sends `session/rewind` with the message's index in `history` and the mode. Esc closes the popup.
- The popup is drawn inside the feed area, right above the input.

When the response arrives:

- In `all` and `conversation` mode the input text is replaced with `text`, the cursor goes to its end, and Up/Down input history starts over. In `files` mode the input is not touched. Focus goes to the input.
- A dim notice is added: `rewound · restored N files` (`1 file` for one) and one path per line under it, relative to the workspace when the file is inside it. With no files it is just `rewound`. The notice is a preview item, and the tab also sends `session/history` with `upto`, so the notice gets anchored even if the reload from the `rewound` event came first. Only the client that asked shows the notice.
- Every client of the session reloads history on the `rewound` event (see Feed).
- An error is flashed in red with its message. `Busy` is not retried. After `NotOpen` the next send reopens the session as described in Feed.

## Keys

Global, unless a popup is open:

| Key | Action |
|---|---|
| Alt+T | new tab |
| Alt+W | close tab |
| Alt+← / Alt+→ | previous / next tab |
| Alt+1 … Alt+9 | tab by number |
| Alt+R | session picker |
| F1 | help popup with this table |
| PageUp / PageDown | scroll the feed one screen |
| wheel | scroll the feed 3 lines |
| Ctrl+C | input not empty: clear it; otherwise first press flashes `press ctrl+c again to quit`, a second press within 2 seconds quits |

Input focus (default):

| Key | Action |
|---|---|
| Enter | send |
| Shift+Enter, Alt+Enter, Ctrl+J | new line |
| Esc | cancel the running turn (`session/cancel`, flashes `cancelling…`); on an `Idle` tab with a session, pressed twice within 2 seconds: rewind popup |
| Up / Down | input history (see Input), otherwise cursor |
| Alt+↑ | move focus to the feed, cursor on the last block |
| anything else | text area |

Feed focus:

| Key | Action |
|---|---|
| ↑ / ↓, k / j | block cursor up / down, the view follows the cursor |
| g / G, Home / End | first / last block |
| Space, Enter | fold / unfold the block |
| y | copy the block text (OSC 52): user and assistant text, tool args and full result, the summary |
| r | user block: rewind popup with this message chosen (see Rewind); nothing on other blocks |
| Esc, i, Alt+↓ | back to the input |
| other printable key | back to the input, the key is typed there |

Popups:

| Key | Action |
|---|---|
| ↑ / ↓ | choose; in the help popup, scroll |
| Enter (and Tab in `@`) | pick |
| ← / →, Tab | rewind popup: switch mode |
| Esc | close |
| y / n | confirm popup only |

- Esc checks in order: popup open → close it; feed focus → back to input; turn running → cancel; `Idle` tab with a session → first press flashes `esc again to rewind`, a second press within 2 seconds opens the rewind popup. One Esc never does two of these. Only an Esc that reached the last step counts as the first press, so the Esc that cancelled a turn or closed a popup does not.
- Ctrl+C works while a popup is open, with the same effect as without one.
- Switching tabs forgets the first Esc press.
- Some terminals take Alt+1…9 or Alt+arrows for their own tabs. Alt+R and the picker always work as a fallback.

## Connection

![connection](./diagrams/connection.png)

- `main` connects before it touches the terminal. If `daemon::connect` fails, `tosk` prints the error (with the end of `toskd.log` when the daemon exited) to `stderr` and exits with code 1.
- When the reader hits EOF or a read error, it sends `Disconnected`. `App` then:
  - marks every `Idle`, `Running` and `Opening` tab `Disconnected` and not running, keeps history, preview and input;
  - turns a `Creating` tab without a session id back into `Draft` and puts its text back into the input if the input is empty. If `session/create` had reached `toskd` and only the response was lost, an empty session stays in the database. That is rare and accepted. A `Creating` tab that already has a session id (create answered, send pending) becomes `Disconnected` and reopens like the others;
  - drops all `pending`; a pending `session/send` flashes `connection lost` and puts the text back into the input if it is empty;
  - returns `Reconnect`.
- `Reconnect` runs `daemon::connect` in a task, which starts `toskd` again if needed. On failure it waits 1 second and tries again, without a limit. The status row shows `reconnecting…`.
- On success the loop swaps in the new reader and writer, and `App` sends `session/open` for every `Disconnected` tab, then reloads history as after any open. Preview items from before the disconnect are dropped by that reload (`upto` is the tab's next preview number when `session/open` was sent). The `Busy` retry from the picker applies here too, because the old connection's sessions may still be closing in `toskd`.

## Quit

- Ctrl+C twice or `/quit`.
- If any tab is `Running`, a confirm popup comes first: `2 turns are running and stop unless another client has them open. quit? y/n` (with one turn: `1 turn is running and stops unless another client has it open. quit? y/n`).
- On quit `tosk` restores the terminal (pops keyboard flags, disables mouse capture and bracketed paste, leaves the alternate screen) and closes the socket. `toskd` treats that as `session/close` for every open session and goes idle when no client is left.
- Open tabs are not restored on the next start. Past sessions are in the picker.

## Protocol changes

### Session picker

The picker needs a title and the time of the last activity, so `SessionInfo` has two fields, in `tosk-core` and in `tosk-protocol`:

| Field | Type | Value |
|---|---|---|
| `title` | `Option<String>` | first line of the first user message, trimmed, at most 100 characters; `None` if the session has no user message |
| `updated_at` | `i64` | unix seconds of the last stored message, `created_at` if there is none |

- `sessions` has a column `updated_at INTEGER NOT NULL`. `create` sets it to `created_at`. `append` inserts the message and updates `updated_at` in one transaction.
- The schema version is `PRAGMA user_version`. At version 0 with an existing `sessions` table without the column, `SessionStore` runs `ALTER TABLE sessions ADD COLUMN updated_at INTEGER NOT NULL DEFAULT 0` and `UPDATE sessions SET updated_at = created_at`, then sets version 1. A new database gets the column in `CREATE TABLE` and version 1.
- `title` is read in the list query: `json_extract(body, '$.text')` of the first message with `kind = 'user'`, then cut in Rust.
- The list order does not change.
- `toskd` `convert::session_info` copies both fields.

### Rewind

Rewind needs one method and one event. They are described in the docs of each crate:

| Crate | What |
|---|---|
| `tosk-core` | `file_backups` table (schema version 2), backups in `edit_file` and `write_file`, `Runtime::rewind`, `RewindMode`, `Rewound`, `EventKind::Rewound` |
| `tosk-protocol` | `session/rewind {session_id, index, mode}` → `{text, files}`, event `rewound` |
| `toskd` | forwards `session/rewind`, `convert::core_rewind_mode`, `convert::rewind_result`, sends `rewound` to subscribers |

## Dependencies

| Crate | License | For |
|---|---|---|
| `ratatui` 0.30 (features `crossterm`, `unstable-rendered-line-info`) | MIT | screen |
| `crossterm` 0.29 (feature `event-stream`) | MIT | keys, mouse, terminal modes |
| `ratatui-textarea` 0.9 | MIT | input |
| `pulldown-cmark` 0.13 | MIT | markdown parsing |
| `syntect` 5 (`default-features = false`, `default-fancy`) | MIT | code highlight, pure Rust regex |
| `similar` 3 | Apache-2.0 | `edit_file` diff |
| `frizbee` 0.13 | MIT | fuzzy match in `@` and the picker |
| `ignore` 0.4 | MIT / Unlicense | workspace file list |
| `base64` 0.23 | MIT / Apache-2.0 | OSC 52 |
| `tokio`, `futures-util`, `serde_json`, `tosk-protocol` | | async, protocol |

- `syntect` syntaxes and theme load once, on the first code block (`OnceLock`).

## Tests

- `App::update` is tested without a terminal or socket: feed `AppEvent`s, check state and returned effects. Cases: draft → create → send, history reload with `upto`, notices anchoring, compaction re-ask hidden, Esc order, Ctrl+C double press, reconnect reopening tabs, `Busy` retry, picker filter and scope. Rewind: Esc double press and its 2 second window, Esc order with the double press, `/rewind` and `r` on `Running`, `Draft` and `Disconnected` tabs, `r` choosing its message, re-asks hidden in the list, mode switching, input replaced except in `files` mode, notice text, `rewound` event reloading history and dropping notices and fold states of gone messages, `Busy` flashed without retry.
- `feed`, `markdown` and `files` are plain functions with unit tests.
- `ui` is tested with ratatui `TestBackend`: draw a prepared `App`, check that the buffer has the expected rows.
- `daemon::connect` is new code in `tosk`: try to connect; spawn `toskd` from the directory of the `tosk` executable or from `PATH`, detached in its own process group, `stdin` null, `stdout`/`stderr` appended to `toskd.log` (directory created with mode `0700` first); retry every 50 ms for up to 5 seconds; exit code 2 → spawn again; any other exit → error with the last 20 lines of `toskd.log`; timeout → error with the path of `toskd.log`. Tests use a temp `TOSK_HOME` with a fake listener, and with a fake `toskd` script that exits with code 2 or 1.

## Classes

![tosk](./classes/tosk.png)
