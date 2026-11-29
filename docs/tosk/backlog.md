# tosk backlog

What is missing after the first version, from trying it out and from comparing with codex, opencode, pi, crush and toad (2026-11-29). Nothing here is designed yet.

## From trying it out

### Selecting text with the mouse

Mouse capture is always on, so a plain drag does not select text; it needs Shift+drag, and that selects whole screen rows across the tab row, status and input.

Ideas:

- a key that turns mouse capture off and on (wheel and clicks stop working while it is off), like the `mouse` setting in opencode;
- a config option to start without mouse capture, like codex on Linux;
- selection inside `tosk` itself: drag selects feed text only, release copies it with OSC 52 (crush and pi do their own selection).

### Telling blocks apart

Blocks run into each other: user text, assistant text and tool output look alike.

Ideas:

- a colored bar in a left gutter, one color per block kind (user, assistant, tool, notice);
- user messages on a background band across the full width;
- one blank line between blocks always, and a thin rule before each user message, so each turn starts visibly;
- tool bodies indented under their header, dim, with a gutter of their own.

### Message queue

Enter while a turn runs only flashes `agent is working`. codex, opencode, crush and pi let you send anyway:

- pi: Enter steers the running task (delivered at the next step), Alt+Enter queues a follow-up for after the turn, Alt+Up puts queued messages back into the input;
- opencode and crush: a visible queue of pending prompts that can be edited or dropped.

A client-only queue (send after `turn_finished`) needs no protocol change. Steering into a running turn needs a new method in `tosk-protocol` and support in the `tosk-core` agent loop.

### External editor

Open the input in `$VISUAL` / `$EDITOR` on a temp file, take the text back when the editor exits. `tosk` has to leave the alternate screen and raw mode while the editor runs and redraw after. pi has it on Ctrl+G, opencode on `<leader>e`.

### Colors and highlighting

Everything uses the terminal palette, only code blocks in markdown have syntax colors.

- distinct colors for user, assistant and tool blocks (see Telling blocks apart);
- syntax highlight in tool output: `read_file` content by file extension, `shell` commands as shell, `edit_file` diff lines with highlight under the red / green;
- maybe a theme setting later (opencode and crush have their own themes).

## From the comparison

- Large paste: codex shows `[Pasted Content N chars]` for pastes over 1000 characters, pi marks pastes over 10 lines. `tosk` inserts everything.
- Search in the feed (pi Ctrl+Shift+F, opencode `<leader>f`).
- A mode that draws into the normal terminal scrollback instead of the alternate screen (codex, pi, opencode `mini`, Claude Code).
- Images: paste and show (codex, pi, opencode).

## Technical debt

- Split `app.rs` (~2100 lines) and `ui.rs` (~1400 lines), popups first.
- Every frame clones and hashes all blocks to build cache keys.
- Paste is ignored while a popup is open.
- Session picker dates are computed in UTC.
- `daemon::tests::spawns_toskd_and_waits` failed once in a full workspace run, passes alone; looks timing-dependent.
- `toskd` is spawned again every 50 ms while a hung daemon holds the lock (as the spec says; the spec should decide a limit).
