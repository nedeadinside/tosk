# tosk-protocol

JSON-RPC 2.0 types shared by `toskd` and `tosk`. The crate does no IO besides reading `TOSK_HOME` and does not depend on `tosk-core`: it has its own copies of the core types, so `tosk` does not pull in `sqlx` and `genai`.

- The copies produce the same JSON as the `tosk-core` types.
- `toskd` converts core types into protocol types with plain functions. The orphan rule forbids `impl From` there, because both types are foreign to `toskd`.
- `tosk-core` does not need `Serialize` on `Event`.

## Transport

- Unix socket `toskd.sock` in `TOSK_HOME` (see Paths). The daemon lifecycle is described in the `toskd` docs.
- One message per line: a JSON object followed by `\n`. `serde_json` escapes line breaks inside strings, so a message never spans lines.
- The client sends only requests. The server sends responses and notifications.
- Empty and whitespace-only lines are ignored.
- `id` is an unsigned integer picked by the client. Batches (JSON arrays) are not supported and get `InvalidRequest`.
- The client matches responses to requests by `id`. Responses and notifications can arrive in any order. For example, the first `chunk` of a turn can come before the response to `session/send`.

## Methods

| Method | `params` | `result` | Errors |
|---|---|---|---|
| `session/create` | `{workspace}` | `{session_id}` | `InvalidParams`, `InvalidWorkspace`, `ShuttingDown` |
| `session/open` | `{session_id}` | `null` | `NotFound`, `InvalidWorkspace`, `Busy`, `ShuttingDown` |
| `session/send` | `{session_id, text}` | `null` | `NotOpen`, `Busy`, `ShuttingDown` |
| `session/cancel` | `{session_id}` | `null` | `NotOpen`, `ShuttingDown` |
| `session/close` | `{session_id}` | `null` | `NotOpen` |
| `session/rewind` | `{session_id, index, mode}` | `{text, files}` | `NotOpen`, `Busy`, `InvalidParams`, `ShuttingDown` |
| `session/list` | omitted | `[SessionInfo]` | |
| `session/history` | `{session_id}` | `[Message]` | `NotFound` |

Any method can also return `Internal`.

- `workspace` must be an absolute path. A relative path gets `InvalidParams`, because the daemon runs in a different directory than the client.
- `session/send` returns as soon as the turn has started. The turn result comes in the event stream.
- `session/cancel` on a session with no running turn does nothing and returns `null`.
- `session/open` returns `Busy` while the session is loading or being closed. The client can retry.
- `session/open` returns `InvalidWorkspace` if the stored workspace directory no longer exists.
- `session/close` responds right away and does not wait until the session is actually closed.
- `session/list` returns sessions with the newest activity first. `title` is the first line of the first user message, trimmed, at most 100 characters, or `null` if the session has no user message. `created_at` and `updated_at` are unix seconds; `updated_at` is the time of the last stored message, or `created_at` if there is none.
- `session/history` returns every stored message, including those before compactions. After a compaction the last user message appears twice: once before `compaction` and once right after it. The client hides the repeat that follows a `compaction` message.
- `session/rewind` rolls the session back to one of the user's messages. That message and everything after it are deleted, and files that `edit_file` and `write_file` changed since then are restored. There is no redo. Details are in the `tosk-core` docs (Rewind).
- `index` is a position in the `session/history` array. It must point to a `user` message that does not directly follow a `compaction` message. Otherwise, or if it is out of range, the error is `InvalidParams`.
- `mode` is `"all"` (messages and files), `"conversation"` (messages only, files not touched) or `"files"` (files only, messages stay).
- `text` is the text of that user message, in every mode. The client puts it back into the input in `all` and `conversation` mode. `files` are the absolute paths that were written back or deleted, sorted; empty in `conversation` mode.
- `session/rewind` returns `Busy` while a turn is running, or while the session is loading, closing or being rewound. The client does not retry.
- Changes made through `shell` are never restored.
- Files are restored before messages are deleted. If writing a file fails, the error is `Internal`, no message or backup is deleted, and files written before the failure stay written. Database errors are `Internal` too.

## Subscriptions

![one session, two clients](./diagrams/session.png)

- `session/create` and `session/open` subscribe the connection to the session. Opening a session twice from the same connection still makes one subscription.
- `session/close` unsubscribes the connection. When the last subscriber leaves, `toskd` closes the session in `tosk-core`. A closed connection counts as `session/close` for every session it opened.
- `session/send`, `session/cancel`, `session/close` and `session/rewind` work only on sessions this connection has opened. Otherwise they return `NotOpen`.
- `session/list` and `session/history` work without a subscription.
- Events are sent only to subscribers and are not replayed.
- Events can arrive before the `session/open` response, and after the `session/close` response or a failed `session/open`. The client ignores events of sessions it has not opened or has already closed.
- If the connection ends (EOF, `ECONNRESET` or another read error), every subscription of that connection is gone. The client connects again, starting the daemon if needed (see `toskd` docs), calls `session/open` for its sessions and reloads `session/history`.
- If the agent of a session dies, subscribers get `turn_failed` and the session is gone from `tosk-core`. The next `session/send` returns `NotOpen`, and the client has to call `session/open` again.

## Drawing a session

- `session/history` is the source of truth. Events are only a live preview of the running turn.
- After `session/open` the client draws `session/history`. Events that arrive later are drawn below it as a preview.
- On every `turn_*` event the client drops the preview and reloads `session/history`.
- On `rewound` the client does the same. Every subscriber gets it, including the client that called `session/rewind`, so all clients of the session redraw the shorter history.
- This covers two cases. First, a client that joins in the middle of a turn misses the start of the answer, and the reload fills it in. Second, the agent stores the assistant message before `turn_finished` is sent, so a fresh `session/history` can already hold text whose chunks are still on the way. The reload removes the duplicate.

## Events

The server sends every event as a `session/event` notification. Its `params` is `Event`: `{session_id, kind}`.

| `kind.type` | Other `kind` fields |
|---|---|
| `chunk` | `text` |
| `tool_started` | `id`, `name`, `args` (`ToolCall`) |
| `tool_finished` | `call_id`, `content`, `status` (`ToolResult`) |
| `compaction_started` | |
| `compaction_finished` | |
| `compaction_failed` | `error` |
| `turn_finished` | |
| `turn_cancelled` | |
| `turn_failed` | `error` |
| `rewound` | |

- Events of one session arrive in the order `tosk-core` produced them.
- Every turn ends with exactly one `turn_*` event.
- `rewound` is sent after a successful `session/rewind`. It is not part of a turn.

## Paths

![paths](./classes/paths.png)

- `home()` returns `TOSK_HOME` if it is set and not empty, otherwise `~/.tosk`, or `None` if the home directory is unknown. A relative `TOSK_HOME` is made absolute against the current directory (`std::path::absolute`), because `toskd` changes its directory into it.
- `SOCKET` (`toskd.sock`), `LOCK` (`toskd.lock`) and `LOG` (`toskd.log`) are file names inside it.
- Both `tosk` and `toskd` use these, so they always agree on the socket path.

## Errors

| Code | Name | When |
|---|---|---|
| -32700 | `ParseError` | the line is not valid JSON |
| -32600 | `InvalidRequest` | valid JSON but not a request: missing `jsonrpc: "2.0"`, `id` or `method`, or a batch |
| -32601 | `MethodNotFound` | unknown `method` |
| -32602 | `InvalidParams` | `params` do not match the method, or `SessionError::InvalidIndex` from `session/rewind` |
| -32603 | `Internal` | any other `RuntimeError`: config, prompt, LLM, database, file IO of a rewind |
| -32001 | `NotOpen` | the connection has not opened the session, or `RuntimeError::NotActive` |
| -32002 | `Busy` | `RuntimeError::Busy`: a turn is running, or the session is loading, closing or being rewound |
| -32003 | `ShuttingDown` | `RuntimeError::ShuttingDown` |
| -32004 | `NotFound` | `SessionError::NotFound` |
| -32005 | `InvalidWorkspace` | `SessionError::InvalidWorkspace` |

`message` holds the error text. `data` is never sent.

- `Request::parse` reads the line into `serde_json::Value` first. If that fails, the error is `ParseError`. If the value is not a valid `Request`, the error is `InvalidRequest`.
- The error response echoes `id` when the line had a numeric `id`, and uses `null` otherwise. `ParseError` always has `id: null`.
- `MethodNotFound` and `InvalidParams` come from a valid `Request`, so their responses always carry its `id`.

## Examples

Client to server:

```json
{"jsonrpc":"2.0","id":1,"method":"session/create","params":{"workspace":"/home/user/project"}}
{"jsonrpc":"2.0","id":2,"method":"session/send","params":{"session_id":"7f0c…","text":"hi"}}
{"jsonrpc":"2.0","id":3,"method":"session/list"}
{"jsonrpc":"2.0","id":4,"method":"session/send","params":{"session_id":"7f0c…","text":"and now?"}}
{"jsonrpc":"2.0","id":5,"method":"session/rewind","params":{"session_id":"7f0c…","index":0,"mode":"all"}}
{"jsonrpc":"2.0","id":6,"method":"session/rewind","params":{"session_id":"7f0c…","index":1,"mode":"files"}}
```

Server to client:

```json
{"jsonrpc":"2.0","id":1,"result":{"session_id":"7f0c…"}}
{"jsonrpc":"2.0","method":"session/event","params":{"session_id":"7f0c…","kind":{"type":"chunk","text":"Hel"}}}
{"jsonrpc":"2.0","method":"session/event","params":{"session_id":"7f0c…","kind":{"type":"tool_started","id":"call_1","name":"read","args":{"path":"a.rs"}}}}
{"jsonrpc":"2.0","id":2,"result":null}
{"jsonrpc":"2.0","id":3,"result":[{"id":"7f0c…","workspace":"/home/user/project","title":"hi","created_at":1700000000,"updated_at":1700000005}]}
{"jsonrpc":"2.0","method":"session/event","params":{"session_id":"7f0c…","kind":{"type":"turn_finished"}}}
{"jsonrpc":"2.0","id":4,"error":{"code":-32002,"message":"session is busy"}}
{"jsonrpc":"2.0","method":"session/event","params":{"session_id":"7f0c…","kind":{"type":"rewound"}}}
{"jsonrpc":"2.0","id":5,"result":{"text":"hi","files":["/home/user/project/a.rs"]}}
{"jsonrpc":"2.0","id":6,"error":{"code":-32602,"message":"runtime session: invalid message index"}}
```

## Classes

### rpc

Request, response and notification envelopes.

![rpc](./classes/rpc.png)

- `toskd` reads a line with `Request::parse`, then turns it into `ClientRequest` with `from_request`. Unknown `method` gives `MethodNotFound`, and bad `params` give `InvalidParams`.
- A missing `params` reads as `null`. `into_request` leaves `params` out when it is `null` (`session/list`), because JSON-RPC 2.0 allows only an object, an array, or no `params` at all.
- `tosk` builds a request with `ClientRequest::into_request` and reads every line as `ServerMessage`.
- `Response` carries `result` as a raw `serde_json::Value`. The client knows which method it called and decodes the value itself: `CreateResult` for `session/create`, `RewindResult` for `session/rewind`, `Vec<SessionInfo>` for `session/list`, `Vec<Message>` for `session/history`, `()` for the rest.

### types

Copies of the `tosk-core` types. Enum variants and `ToolStatus` values are `snake_case`, the same as in `tosk-core`.

![types](./classes/types.png)
