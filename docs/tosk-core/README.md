# tosk-core

Agent harness library. `toskd` calls it through `API` and gets events back through `Events`.

## Components

![tosk-core components](./diagrams/core.png)

| Component | Responsibility |
|---|---|
| `runtime` | Entry point. An actor task that owns active sessions, handles API calls one at a time and forwards agent events |
| `agent` | Agent loop, one per active session |
| `session` | Shared SQLite storage, history of each session, compaction (`llm` and `prompts` are passed in as arguments) |
| `prompts` | System and compaction prompts, read from files |
| `llm` | Requests to an OpenAI-compatible API; one client serves all sessions |
| `tools` | Tool registry; tools run in the session workspace |
| `config` | Settings from `tosk.toml` (or `TOSK_CONFIG`), `.env` and environment |

- Only `runtime` reads `config`. Everyone else gets settings in `init` or `spawn`.
- Settings priority: environment, then `.env`, then the config file, then defaults. See `tosk.example.toml` and `.env.example`.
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
