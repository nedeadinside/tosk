# tosk-core

Agent harness library. `toskd` calls it through `API` and gets events back through `Events`.

## Components

![tosk-core components](./diagrams/core.png)

| Component | Responsibility |
|---|---|
| `runtime` | Entry point. An actor task that owns active sessions, handles API calls one at a time and forwards agent events |
| `agent` | Agent loop, one per active session |
| `session` | Shared SQLite storage, history of each session, compaction (`llm` and `prompts` are passed in as arguments), file backups and rewind |
| `prompts` | Built-in system and compaction prompts, optional override files, `AGENTS.md` instructions; builds the system prompt of a session |
| `llm` | Requests to an OpenAI-compatible API; one client serves all sessions |
| `tools` | Tool registry; tools run in the session workspace; `edit_file` and `write_file` back up a file before they change it |
| `memory` | Notes the agent saves for later sessions: global and per project, one Markdown file per note |
| `skills` | Finds skills in `.agents/skills` directories and reads their files |
| `config` | Settings from `config.toml`; the API key from the environment or `.env` |

- Only `runtime` reads `config`. Everyone else gets settings in `init` or `spawn`.
- `Runtime::start` builds `Dirs`: `tosk_home` is the absolute working directory (`std::env::current_dir()`), `user_home` is `std::env::home_dir()`. It passes them to `Runtime::start_with(settings, dirs, events)`, which hands them to `prompts` and `tools`. Tests, including the `toskd` ones, call `start_with` with temp directories, so they never read the real `~/.agents/skills` or write notes into the crate.
- All sessions share one SQLite database: WAL mode, `busy_timeout`, and a writer pool with a single connection.
- Several sessions may share one workspace, for example subagents.
- `Events` is a bounded channel owned by `toskd`. `toskd` has to drain it in a separate task that never waits on `Runtime`, otherwise the actor stalls.
- The `runtime` actor reads two channels and always takes API commands before agent events.

Session states inside `runtime`:

| State | Input | Result |
|---|---|---|
| - | `create` / `open` | `Loading` |
| `Loading` | load succeeded / failed / finished during shutdown | `Idle` / removed / removed, `ShuttingDown` |
| `Idle` | `send` | `Running`; if the agent is gone: removed, `NotActive` |
| `Running` | `Turn*` event | `Idle` |
| `Idle` | `rewind` | `Rewinding`; if the agent is gone: removed, `NotActive` |
| `Rewinding` | `Rewound` command | `Idle`, `rewind` answered |
| `Idle` / `Running` / `Rewinding` | `close` | `Closing` (turn cancelled, handle dropped) |
| `Closing` | `Turn*` event | `Closing`, event forwarded |
| `Closing` | `Rewound` command | `Closing`, `rewind` answered |
| `Closing` | agent task exited | removed, `close` answered |
| `Idle` / `Running` / `Rewinding` | agent task panicked | removed, `TurnFailed` sent |
| `Loading` / `Closing` | `create` / `open` / `send` / `close` | `Busy` |
| `Running` / `Rewinding` | `send` | `Busy` |
| `Loading` / `Running` / `Rewinding` / `Closing` | `rewind` | `Busy` |
| - | `send` / `cancel` / `close` / `rewind` | `NotActive` |
| not `Running` | `cancel` | nothing happens |

## Configuration

`Settings::load` reads `config.toml` from the working directory. Both `toskd` and `tosk-dev` change into `TOSK_HOME` (default `~/.tosk`) before they start the runtime, so all settings, the API key, `AGENTS.md` and the database live there. Examples: `config.example.toml` and `.env.example` in the repository root.

For development, point `TOSK_HOME` at a separate directory so test sessions don't mix with real ones: `TOSK_HOME=$PWD/.tosk-dev cargo run`. `.tosk-dev/` is ignored by git.

- A missing `config.toml` is `ConfigError::Missing("config.toml")`. Unknown keys are rejected.
- Environment variables don't override settings. The only value taken from the environment is the API key.
- `llm.api_key_env` names the variable that holds the key. It is read from the process environment, otherwise from `.env` in the working directory. `.env` is not loaded into the process environment. A missing or empty key is `ConfigError::Missing(<variable name>)`.
- Relative paths in the config resolve against the working directory.

| Key | Default | Meaning |
|---|---|---|
| `llm.endpoint` | required | OpenAI-compatible API base URL |
| `llm.model` | required | model name |
| `llm.api_key_env` | `LLM_API_KEY` | name of the variable with the API key |
| `llm.temperature` | not sent | |
| `llm.max_tokens` | not sent | |
| `llm.context_window` | `128000` | tokens, used for compaction |
| `prompts.system` | built-in | file that replaces the built-in system prompt |
| `prompts.compaction` | built-in | file that replaces the built-in compaction prompt |
| `instructions.global` | `AGENTS.md` | global instructions file, added to every session |
| `instructions.max_bytes` | `32768` | limit for all instruction files together |
| `session.db_path` | `tosk.db` | SQLite database |
| `session.busy_timeout_ms` | `5000` | SQLite `busy_timeout` |
| `session.compaction_threshold` | `0.8` | share of `context_window` that starts compaction, in (0, 1] |
| `agent.max_steps` | `50` | LLM requests per turn |
| `tools.command_timeout_secs` | `120` | `shell` tool timeout |

## System prompt

- The built-in prompts live in `crates/tosk-core/prompts/` (`system.md`, `compaction.md`) and are compiled into the binary with `include_str!`.
- `prompts.system` and `prompts.compaction` replace them. These files are read once in `Runtime::start_with`. A missing file is `PromptError::Missing`, and the runtime does not start.
- The system prompt names no tools. The model gets the name and description of each tool in the tool specs, and advice for a tool belongs in its description.
- `{workspace}` in the system prompt is replaced with the session workspace.
- The system prompt of a session is built once, in the load task of `create` / `open`, and kept by the agent. Every turn and every compaction send the same text, so the provider can reuse its prompt cache. Edited `AGENTS.md` files apply the next time the session is loaded.

Instructions added to the system prompt:

1. The global file `instructions.global`.
2. `AGENTS.md` files from the project root down to the workspace, root first. The project root is the nearest directory, starting from the workspace itself and going up, that contains `.git`. Without one, only the workspace is checked.

- Files that are missing or unreadable are skipped. A file found twice (same canonical path) is used once.
- Later files are more specific. The prompt tells the model that they win on conflicts.
- The files together may use `instructions.max_bytes`. The file that crosses the limit is cut at a UTF-8 character boundary, and later files are dropped.
- Without any instruction file there is no `# Instructions` section.

Layout:

```text
<base system prompt, {workspace} replaced>

# Instructions

<one line saying that later files are more specific and win on conflicts>

## /home/user/.tosk/AGENTS.md

<contents>

## /home/user/project/AGENTS.md

<contents>

# Skills

Skills available in this session. Load a skill before doing the task it describes.

- git-release: Prepare release notes, version bumps and tags
- pdf: Read, fill and merge PDF files

# Memory

Notes saved in earlier sessions. Read the full note when its description is relevant.

## Global

- code-comments: only one-sentence doc comments on functions

## Project /home/user/project

(no notes)
```

- `# Instructions` is left out when there are no instruction files, `# Skills` when there are no skills.
- `# Memory` is always there, with `(no notes)` under an empty scope, so the model knows both scopes exist. A `prompts.system` override gets the same sections; the system prompt is never only the base text.
- Neither section names a tool. How to use the tools is in their descriptions.
- There is no size limit for skills and memory.
- Skills and notes are read in the load task, like `AGENTS.md`. A note saved or a skill added during a session shows up in the system prompt of the next load.

## Memory

The agent saves facts that should outlive a session and reads them back later.

| Scope | Directory | Seen by |
|---|---|---|
| `global` | `<tosk_home>/memory/` | every session |
| `project` | `<tosk_home>/projects/<project>/memory/` | sessions whose workspace has the same project root |

- The project root is found the same way as for `AGENTS.md`: the nearest directory with `.git`, starting from the workspace and going up, otherwise the workspace itself. Sessions in different subdirectories of one repository share project notes.
- `<project>` is the canonical project root with every `/` replaced by `-`: `/home/user/project` becomes `-home-user-project`.
- Directories are created on the first `write`.
- One note is one file `<name>.md`:

```markdown
---
name: code-comments
description: only one-sentence doc comments on functions
---

<text>
```

- `name` is 1 to 64 characters from `a-z`, `0-9` and `-`. Anything else is `ToolError::InvalidArgs`, so a name never leaves the directory.
- Front matter of notes and of `SKILL.md` is read and written with `serde_yaml_ng` (MIT), so a description with `:` or quotes stays valid. Line breaks in `description` are replaced with spaces.
- `write` goes to a temp file in the same directory and renames it over `<name>.md`, so a reader never sees half a note. Two sessions writing the same note: the last one wins.
- There is no index file. The prompt section and `list` are built from the `*.md` files in the directory, sorted by name. The file name without `.md` is the note name; `name` in the front matter is written for people and ignored on reading. A file whose stem is not a valid name, or whose front matter doesn't parse or has no `description`, is skipped.
- The user can edit or delete note files by hand.

`memory` tool:

| `action` | Other args | Result |
|---|---|---|
| `write` | `scope`, `name`, `description`, `content` | `saved <scope>/<name>`; replaces a note with the same name |
| `read` | `scope`, `name` | `description` line, blank line, text |
| `list` | `scope` (optional, both if omitted) | one line per note: `<scope>/<name>: <description>` |
| `delete` | `scope`, `name` | `deleted <scope>/<name>` |

- `read` and `delete` of a missing note are `ToolError::InvalidArgs` (`no note <scope>/<name>`).
- Tool description, the advice the model gets: save facts that will matter in later sessions, such as user preferences and corrections (`global`) or project decisions and context not visible in the code (`project`); don't save what the repository or the conversation already holds; update an existing note instead of adding a near duplicate; delete a note that turned out wrong.

## Skills

A skill is a directory with `SKILL.md` and any other files it refers to (references, scripts, templates).

Roots, from lowest to highest priority:

1. `<user_home>/.agents/skills/`
2. `.agents/skills/` in each directory from the project root down to the workspace, root first.

- A root is used once by canonical path. If the project root is the user home, `~/.agents/skills` counts at its place in the project list.

- Every direct subdirectory of a root that holds `SKILL.md` is one skill. Deeper directories are not searched.
- `SKILL.md` starts with YAML front matter. `name` is the skill name; without it the directory name is used. `description` is required: a skill without it, or with front matter that doesn't parse, is skipped. Other keys are ignored.
- Two skills with the same name: the one from the higher-priority root wins.
- No other directories are searched.

`skill` tool:

| Args | Result |
|---|---|
| `name` | `Skill directory: <absolute path>`, blank line, `SKILL.md` without front matter, blank line, `Files:` and one line per other file of the skill (relative paths, sorted, hidden files and directories skipped) |
| `name`, `file` | contents of `<skill directory>/<file>` |

- Skills are found again on every call, with the same rules, from the workspace of the session.
- An unknown name is `ToolError::InvalidArgs` (`no skill <name>`).
- `file` is relative to the skill directory. The canonical path must stay inside the canonical skill directory, otherwise `ToolError::InvalidArgs`. A file that is not UTF-8 text is `ToolError::InvalidArgs` (`not a text file`).
- `memory` and `skills` don't depend on `tools`: they return `io::Error`, with `ErrorKind::InvalidInput` for a bad name, a path outside the skill or a file that is not text, and the tools map that kind to `ToolError::InvalidArgs`.
- Scripts of a skill are run with `shell`, using the path from `Skill directory`.
- Tool description: load a skill listed in the system prompt before doing the task it describes; without `file` you get its instructions and the list of its files, with `file` one of those files.

## Startup / shutdown

![startup](./diagrams/startup.png)

## Session lifecycle

![session lifecycle](./diagrams/session-lifecycle.png)

## Agent turn

![agent turn](./diagrams/agent-turn.png)

- `send` while a turn is running returns `Busy`.
- Hitting `max_steps` ends the turn as finished, not failed.
- On cancel or error the partial assistant message is kept, and every pending tool call gets a `Cancelled` or `Failed` result.
- If the cancel token fired, the turn is `Cancelled`; any other error makes it `Failed`.
- If compaction fails, the turn ends right after `CompactionFailed`: `Cancelled` if the cancel token fired, otherwise `Failed`.

## Compaction

![compaction](./diagrams/compaction.png)

- The compaction request is the normal turn request (same system prompt, tool specs and history) plus the compaction prompt as a last user message, so the provider can reuse its prompt cache.
- After compaction history is the summary followed by the last user message asked again. New messages follow them.
- Compaction does nothing if history has only the last user message (after an optional summary) or no user message at all.
- Token count of a session is the last `usage` reported by `llm` plus a rough estimate (chars / 4) for messages after it. It is recalculated on `load` and after compaction.
- Old messages stay in the database, but history is read starting from the last compaction.
- `list` returns `SessionInfo` with `title` and `updated_at` for the session picker of `tosk`. `title` comes from `json_extract(body, '$.text')` of the first message with `kind = 'user'`, then its first line is trimmed and cut to 100 characters in Rust. `updated_at` is a column of `sessions`: `create` sets it to `created_at`, `append` inserts the message and updates it in one transaction, compaction updates it in the transaction that stores the summary. The list order stays by the last message id.
- The schema version is `PRAGMA user_version`, the current one is 2. At version 0 with an existing `sessions` table without `updated_at`, the store runs `ALTER TABLE sessions ADD COLUMN updated_at INTEGER NOT NULL DEFAULT 0` and `UPDATE sessions SET updated_at = created_at`. Then it runs every statement of `SCHEMA` (all `CREATE ... IF NOT EXISTS`), which adds `file_backups` to a version 1 database, and sets version 2. A new database gets all tables from `SCHEMA` and version 2.
- `list` and `history` read the database directly, not through the actor. `history` returns every stored message of the session, including the ones before compactions, while the model only gets history from the last compaction.

## Rewind

The user rolls a session back to one of their earlier messages. That message and everything after it are deleted, its text goes back to the client for editing, and files that `edit_file` and `write_file` changed since then are restored. There is no redo: what is deleted is gone.

![rewind](./diagrams/rewind.png)

`Runtime::rewind(id, index, mode) -> Result<Rewound, RuntimeError>`:

| `mode` | Files | Database |
|---|---|---|
| `RewindMode::All` | restored | messages with `id >=` target and backups with `message_id >=` target deleted |
| `RewindMode::Conversation` | not touched | same as `All` |
| `RewindMode::Files` | restored | backups with `message_id >=` target deleted, messages stay |

- `index` is a position in `Runtime::history`, the list clients draw. It must point to a `Message::User`. An index out of range, a message of another kind, or the user message right after a `Compaction` (the repeated question) is `SessionError::InvalidIndex` (`invalid message index`). The repeated question is rejected because the backups of its turn belong to the original message.
- The target is the `messages.id` of that message.
- The session must be active and idle. Not active is `NotActive`. Loading, running a turn, closing or another rewind is `Busy`. During shutdown it is `ShuttingDown`.
- `Rewound.text` is the text of the target message, in every mode. `Rewound.files` are the restored or deleted paths, sorted; empty in `Conversation` mode.
- After a successful rewind the agent sends `EventKind::Rewound`, and the runtime forwards it like any other event. Clients reload history on it.
- `index` refers to the stored messages at the moment of the call. Appending messages does not move earlier positions, so a client hits another message only if another client rewound the same session after this one last loaded history.
- `tosk-dev` prints `[rewound]` for the event and has no rewind command.

### Backups

```text
CREATE TABLE IF NOT EXISTS file_backups (session_id TEXT NOT NULL REFERENCES sessions(id), message_id INTEGER NOT NULL, path TEXT NOT NULL, content BLOB, PRIMARY KEY (session_id, message_id, path))
```

| Column | Value |
|---|---|
| `session_id` | session of the turn |
| `message_id` | `messages.id` of the user message that started the turn |
| `path` | absolute path as `resolve` returned it, UTF-8 text |
| `content` | the file before its first change in that turn, raw bytes; `NULL` if the file did not exist |

- `Session::append` returns the `messages.id` of the stored message. The agent keeps the id of the turn's user message and passes `Session::backups(id)` to the tools in `ToolContext.backups`. A compaction inside the turn does not change the id.
- `Backups::save(path)` reads the file (`NotFound` gives `NULL`) and runs `INSERT OR IGNORE` on the writer pool. Only the first backup of a path per turn is kept.
- `edit_file` calls `save` after `old` matched exactly once, right before the write. `write_file` calls it before it creates parent directories.
- If `save` fails, the tool returns `ToolError::Backup` (`backup failed: <error>`) and does not touch the file. The model gets an `error` result. A path that is not valid UTF-8 fails the backup.
- There is no size limit.
- `ToolContext.backups` is `Option<Backups>`. The agent always sets it. `None` skips backups and is used only in tool unit tests.
- No other tool backs up. Changes made through `shell` (and anything it runs) are not restored, and neither are `memory` notes or directories created by `write_file`. Git is not needed.
- A backup without a change (the tool was cancelled or failed after `save`) does no harm: restoring it writes the same content back.

### Restore

`Session::rewind(index, mode)` runs in the agent task:

1. Read `id` and `kind` of all messages of the session, find the target, read its text.
2. In `All` and `Files` mode, read the earliest backup of every path from the target on: `SELECT path, content, MIN(message_id) FROM file_backups WHERE session_id = ? AND message_id >= ? GROUP BY path ORDER BY path`. SQLite takes the bare columns from the row with the minimum. That is each file as it was before its first change at or after the target.
3. For each path in that order: with `content`, create the parent directories and write the bytes; with `NULL`, remove the file. A file that is already missing is fine.
4. One transaction: in `All` and `Conversation` mode `DELETE FROM messages WHERE session_id = ? AND id >= ?` and `UPDATE sessions SET updated_at = ? WHERE id = ?` with now; in every mode `DELETE FROM file_backups WHERE session_id = ? AND message_id >= ?`.
5. In `All` and `Conversation` mode the session recounts its tokens from `history()`.

- Files come first, then the database. If a file fails, `rewind` returns `SessionError::Io` (`session io: <error>`) and the database is not touched. Files written before the failure stay written. The backups are still there, so the same rewind can be run again.
- A restore writes over the current file. Changes made to it after the backup, by the user, by `shell` or by another session in the same workspace, are lost.
- The agent reads history from the database on every step, so the token count is the only state it has to reload. If a `Compaction` message was deleted, the model again sees history from the previous compaction, or from the start. Rewinding past a compaction is allowed.
- Rewinding to the first message leaves a session without messages. It stays in the database, and its `title` becomes `None`.

### Rewind in the actor

- `Command::Rewind` on an `Idle` session sends `AgentRequest::Rewind` to the agent and sets `Rewinding`. A task waits for the agent's reply and sends `Command::Rewound` back to the actor through the same weak sender as the load task. The actor sets `Idle` and answers the caller.
- The agent runs `Session::rewind`, sends `EventKind::Rewound` if it succeeded, then replies.
- Errors of `Session::rewind` reach the caller as `RuntimeError::Session`, so `InvalidIndex` is `RuntimeError::Session(SessionError::InvalidIndex)`.
- If the reply sender is dropped (the agent panicked), the result is `NotActive`.
- `close` during a rewind drops the handle. The agent still gets the queued rewind, finishes it, exits, and then `close` is answered.
- Shutdown treats `Rewinding` like `Idle`: `Closing`, handle dropped. The agent finishes the rewind before it exits.

## Classes

### runtime

![runtime](./classes/runtime.png)

### agent

![agent](./classes/agent.png)

### session

![session](./classes/session.png)

### prompts

![prompts](./classes/prompts.png)

### llm

![llm](./classes/llm.png)

### tools

![tools](./classes/tools.png)

### memory

![memory](./classes/memory.png)

### skills

![skills](./classes/skills.png)

### config

![config](./classes/config.png)

### types

Data types that several modules share.

![types](./classes/types.png)
