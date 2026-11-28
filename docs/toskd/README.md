# toskd

Daemon that serves `tosk-core` over a Unix socket using the protocol from `docs/tosk-protocol/`. `tosk` starts it on demand. When no client has been connected for 60 seconds, it exits.

## Components

![toskd components](./diagrams/components.png)

| Component | Responsibility |
|---|---|
| `main` | Prepares `TOSK_HOME`, starts `Runtime` and `hub`, accepts connections, handles signals and shutdown |
| `home` | Finds and creates `TOSK_HOME`, moves the process into it, takes the single-instance lock |
| `hub` | Task that drains `Events`, keeps subscriptions and outbound queues of all connections, closes sessions nobody uses, stops the daemon when idle |
| `connection` | One per client: reads request lines, calls `Runtime`, writes responses |
| `convert` | Plain functions between `tosk-core` and `tosk-protocol` types, and `RuntimeError` to `RpcError` |

- `hub` never waits on `Runtime` or on a client socket, so the `Events` channel is always drained. It writes to connection queues with `try_send`, and it runs `Runtime::close` in spawned tasks.
- Each connection handles its requests one by one. A slow `session/history` delays only that client.
- Each connection has its own bounded outbound queue (1024 lines) and a writer task that drains it to the socket. Responses and events share this queue.
- If a client reads too slowly and its queue fills up, `hub` disconnects it. It removes the client from every session, drops its queue sender and cancels its `kill` token. The writer stops at once, without writing the rest of the queue. Dropping single events instead would leave the client with broken text.
- The reader checks `kill` only while it waits for the next line. A request that is already running finishes first, so a `Runtime` call is never cut in half.
- `Events` capacity is 256.

## TOSK_HOME

One directory holds everything the daemon needs: `TOSK_HOME` if set, otherwise `~/.tosk`. `tosk_protocol::home()` resolves it and makes a relative path absolute, so `tosk` and `toskd` agree on the path.

| File | What |
|---|---|
| `toskd.sock` | Unix socket |
| `toskd.lock` | single-instance lock |
| `toskd.log` | daemon output, appended by `tosk` when it starts the daemon |
| `config.toml`, `.env` | `tosk-core` config and the API key |
| `AGENTS.md` | global instructions added to every session (`instructions.global`) |
| `tosk.db` | sessions database |
| prompt files | optional, only if `prompts.system` / `prompts.compaction` point here |

- `toskd` creates the directory with mode `0700`, takes the lock, and then changes its working directory to it, all before `Runtime::start`. `config.toml`, `.env` and relative paths in the config therefore resolve against `TOSK_HOME`.
- `tosk` also creates the directory (mode `0700`) before it opens `toskd.log`, so the first start on a clean machine works.
- Environment variables don't override settings. Only the API key may come from the environment. A daemon started by `tosk` inherits the environment of that `tosk` process, so keep the key in `TOSK_HOME/.env` to get the same result no matter where `tosk` was started.
- `TOSK_HOME` has to be short enough for a socket path: at most 107 bytes with `/toskd.sock`.

## Start

![start](./diagrams/startup.png)

- `tosk` first tries to connect. If it can't, it runs `toskd` from the directory of its own executable, or from `PATH` if it isn't there. The daemon starts detached in its own process group, so Ctrl+C in the terminal does not reach it. `stdin` is null, and `stdout`/`stderr` are appended to `toskd.log`.
- `tosk` keeps the child process and tries to connect every 50 ms for up to 5 seconds in total. While it waits:
  - if the child exits with code 2 (another `toskd` holds the lock), `tosk` starts a new one. The other daemon may be shutting down: it has already removed its socket but still holds the lock;
  - if the child exits with any other code, `tosk` stops waiting and shows the end of `toskd.log` at once.
- If 5 seconds pass without a connection, `tosk` shows an error with the path to `toskd.log`.
- `toskd` binds the socket only after `Runtime::start` succeeds. A successful connect means the daemon is ready.
- The lock is `File::try_lock` on `toskd.lock`. If two `tosk` processes start a daemon at the same moment, the second `toskd` fails to take the lock and exits with code 2, and both clients connect to the first one.
- Once the lock is taken, any existing `toskd.sock` is left over from a crashed daemon and gets removed.
- `toskd` can also be started by hand. It runs in the foreground and logs to `stderr`.
- `toskd` takes no arguments. Exit codes: 0 after a normal shutdown, 2 if another daemon holds the lock, 1 for any other startup error. Errors go to `stderr`.

## Shutdown

![shutdown](./diagrams/shutdown.png)

- Triggers: `SIGINT`, `SIGTERM`, or no connections for 60 seconds. The idle timer starts at launch, so a daemon nobody connected to also exits.
- The listener is dropped and the socket file removed first, so no new client can connect. A client that connected right before that sees its connection close and starts a new daemon (see `tosk-protocol`, Subscriptions).
- Then `Runtime::shutdown` runs. While it does, `hub` keeps forwarding events, so subscribers get `turn_cancelled` for running turns.
- Requests that arrive in this phase are not all rejected the same way:
  - those the actor handles after its shutdown started get `ShuttingDown`;
  - `session/cancel` gets `null`;
  - `session/list` and `session/history` read the database directly and get `Internal` once its pool is closed.
- After `Runtime::shutdown` returns, `main` cancels the `root` token.
- `hub` then stops taking commands. It drains `Events` until the channel closes, which happens when the actor exits and drops its sender, and forwards every event. Only then does it drop all queue senders.
- Each connection stops reading and drops its own queue sender. The writer writes everything still queued and closes the socket when the queue closes.
- `main` waits for the connections for up to 1 second, then exits with code 0. The lock is released with the process.
- To pick up a changed config, stop the daemon (`pkill toskd`) or wait for it to go idle.

## Subscriptions

![subscriptions](./diagrams/subscriptions.png)

Session states inside `hub`:

| State | Input | Result |
|---|---|---|
| any | `Subscribe` from a connection `hub` does not know (already dropped) | reply `false` |
| - | `Subscribe` | `Open {connection}`, reply `true` |
| `Open` | `Subscribe` | connection added, reply `true` |
| `Open` | `Unsubscribe` / `Unregister` / slow client, others left | `Open` |
| `Open` | last subscriber gone | `Closing`, close task spawned |
| `Closing` | `Subscribe` | reply `false`, client gets `Busy` |
| `Closing` | close task finished | removed |
| `Open` | `Event` | line sent to every subscriber |
| `Closing` / - | `Event` | dropped |

- The close task calls `Runtime::close`. On `Busy` (the session is still loading) it tries again every 100 ms. It finishes on `Ok`, `NotActive` or `ShuttingDown`, so a session that was loading when its last subscriber left does not stay open in `tosk-core`.
- A connection subscribes before it calls `Runtime::open`. While a session is `Closing`, a new subscriber gets `Busy` and never reaches `Runtime::open`, so an `open` can't land between the decision to close and the actual `close`.
- `session/create` subscribes after `Runtime::create`. Nobody else knows the new id yet, so there is no race. If `hub` refuses that `Subscribe` (the connection was dropped meanwhile), the connection closes the new session itself with `Runtime::close`.
- If `Runtime::open` fails, the connection unsubscribes and responds with the mapped error.
- `session/close` removes the session from the connection's `opened` set, sends `Unsubscribe` and responds `null` at once. It does not wait for `Runtime::close`.
- When a connection ends (EOF, read error, or killed by `hub`), it sends `Unregister`. `hub` removes that id from every session, whether or not it still knows the connection, so a `Subscribe` that was queued before the drop can't leave a stale subscriber.
- `hub` serializes each `session/event` notification once and sends the same line to all subscribers. Queue lines carry no trailing newline; the writer adds `\n`.
- `rewound` goes the same way as every other event: `convert::event` maps `EventKind::Rewound` to `rewound`, and `hub` sends it to every subscriber of the session.
- When the idle timer fires, `hub` only cancels `stop`. It keeps running until `main` cancels `root`. The timer is armed at start and every time the last known connection leaves, and disarmed by `Register`.

## Requests

| Method | `connection` does |
|---|---|
| `session/create` | rejects a relative `workspace` with `InvalidParams`; `Runtime::create`; `Subscribe`; adds to `opened` |
| `session/open` | if already in `opened`: only `Runtime::open`; otherwise `Subscribe`, `Runtime::open`, adds to `opened` |
| `session/send` | `NotOpen` if not in `opened`; `Runtime::send` |
| `session/cancel` | `NotOpen` if not in `opened`; `Runtime::cancel` |
| `session/close` | `NotOpen` if not in `opened`; removes from `opened`; `Unsubscribe` |
| `session/rewind` | `NotOpen` if not in `opened`; `Runtime::rewind` with `convert::core_rewind_mode(mode)`; result through `convert::rewind_result` |
| `session/list` | `Runtime::list` |
| `session/history` | `Runtime::history` |

- Lines are read with `Request::parse`. A bad line gets an error response (see `tosk-protocol`, Errors), and the connection keeps going.
- `RuntimeError` maps to error codes as in the protocol docs: `NotActive` becomes `NotOpen`, `Session(SessionError::InvalidIndex)` becomes `InvalidParams`, `Session(SessionError::Io)` falls into `Internal`. After an agent dies, the session stays in `opened`, `Runtime::send` returns `NotActive`, and the client calls `session/open` again, which `Runtime::open` handles as a fresh load.

## Classes

![toskd](./classes/toskd.png)
