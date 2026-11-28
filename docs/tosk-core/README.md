# tosk-core

Agent harness library. `toskd` calls it through `API` and gets events back through `Events`.

## Components

![tosk-core components](./diagrams/core.png)

| Component | Responsibility |
|---|---|
| `runtime` | Entry point. An actor task that owns active sessions, handles API calls one at a time and forwards agent events |
| `agent` | Agent loop, one per active session |
| `session` | Shared SQLite storage, history of each session, compaction (`llm` and `prompts` are passed in as arguments) |
| `prompts` | Built-in system and compaction prompts, optional override files, `AGENTS.md` instructions; builds the system prompt of a session |
| `llm` | Requests to an OpenAI-compatible API; one client serves all sessions |
| `tools` | Tool registry; tools run in the session workspace |
| `config` | Settings from `config.toml`; the API key from the environment or `.env` |

- Only `runtime` reads `config`. Everyone else gets settings in `init` or `spawn`.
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
| `Idle` / `Running` | `close` | `Closing` (turn cancelled, handle dropped) |
| `Closing` | `Turn*` event | `Closing`, event forwarded |
| `Closing` | agent task exited | removed, `close` answered |
| `Idle` / `Running` | agent task panicked | removed, `TurnFailed` sent |
| `Loading` / `Closing` | `create` / `open` / `send` / `close` | `Busy` |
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
- `prompts.system` and `prompts.compaction` replace them. These files are read once in `Runtime::start`. A missing file is `PromptError::Missing`, and the runtime does not start.
- The system prompt names no tools. The model gets the name and description of each tool in the tool specs, and advice for a tool belongs in its description.
- `{workspace}` in the system prompt is replaced with the session workspace.
- The system prompt of a session is built once, in the load task of `create` / `open`, and kept by the agent. Every turn and every compaction send the same text, so the provider can reuse its prompt cache. Edited `AGENTS.md` files apply the next time the session is loaded.

Instructions added to the system prompt:

1. The global file `instructions.global`.
2. `AGENTS.md` files from the project root down to the workspace, root first. The project root is the nearest directory, starting from the workspace itself and going up, that contains `.git`. Without one, only the workspace is checked.

- Files that are missing or unreadable are skipped. A file found twice (same canonical path) is used once.
- Later files are more specific. The prompt tells the model that they win on conflicts.
- The files together may use `instructions.max_bytes`. The file that crosses the limit is cut at a UTF-8 character boundary, and later files are dropped.
- Without any instruction file the system prompt is only the base text.

Layout:

```text
<base system prompt, {workspace} replaced>

# Instructions

<one line saying that later files are more specific and win on conflicts>

## /home/user/.tosk/AGENTS.md

<contents>

## /home/user/project/AGENTS.md

<contents>
```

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
- `list` returns `SessionInfo` with `title` and `updated_at` for the session picker of `tosk`. `title` comes from `json_extract(body, '$.text')` of the first message with `kind = 'user'`, then its first line is trimmed and cut to 100 characters in Rust. `updated_at` is a column of `sessions`: `create` sets it to `created_at`, `append` inserts the message and updates it in one transaction. The list order stays by the last message id.
- The schema version is `PRAGMA user_version`. At version 0 with an existing `sessions` table without `updated_at`, the store runs `ALTER TABLE sessions ADD COLUMN updated_at INTEGER NOT NULL DEFAULT 0` and `UPDATE sessions SET updated_at = created_at`, then sets version 1. A new database gets the column in `CREATE TABLE` and version 1.
- `list` and `history` read the database directly, not through the actor. `history` returns every stored message of the session, including the ones before compactions, while the model only gets history from the last compaction.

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

### config

![config](./classes/config.png)

### types

Data types that several modules share.

![types](./classes/types.png)
