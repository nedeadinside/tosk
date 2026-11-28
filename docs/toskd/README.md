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
| `convert` | Plain functions from `tosk-core` types to `tosk-protocol` types, and `RuntimeError` to `RpcError` |

- `hub` never waits on `Runtime` or on a client socket, so the `Events` channel is always drained. It writes to connection queues with `try_send` and runs `Runtime::close` in spawned tasks.
- Each connection handles its requests one by one. A slow `session/history` delays only that client.
- Each connection has its own bounded outbound queue (1024 lines) and a writer task that drains it to the socket. Responses and events share this queue.
- If a client reads too slowly and its queue fills up, `hub` disconnects it. Dropping individual events would leave the client with broken text.
- `Events` capacity is 256.

## TOSK_HOME

One directory holds everything the daemon needs: `TOSK_HOME` if set, otherwise `~/.tosk`. `tosk-protocol::home()` resolves it, so `tosk` and `toskd` agree on the path.

| File | What |
|---|---|
| `toskd.sock` | Unix socket |
| `toskd.lock` | single-instance lock |
| `toskd.log` | daemon output, appended by `tosk` when it starts the daemon |
| `tosk.toml`, `.env`, `prompts/`, `tosk.db` | `tosk-core` config, prompts and database |

- `toskd` creates the directory with mode `0700` and changes its working directory to it before `Runtime::start`. Relative paths in `tosk.toml` and `.env` therefore resolve against `TOSK_HOME`, and `tosk-core` stays unchanged.
- Environment variables still override the files. A daemon started by `tosk` inherits the environment of that `tosk` process.
- `TOSK_HOME` has to be short enough for a socket path: at most 107 bytes with `/toskd.sock`.

## Start

![start](./diagrams/startup.png)

- `tosk` first tries to connect. If it can't, it runs `toskd` from the directory of its own executable, or from `PATH` if it isn't there. The daemon starts detached in its own process group, so Ctrl+C in the terminal does not reach it. `stdin` is null, and `stdout`/`stderr` are appended to `toskd.log`.
- `tosk` then tries to connect every 50 ms for up to 5 seconds. If that fails, it shows an error with the path to `toskd.log`.
- `toskd` binds the socket only after `Runtime::start` succeeds. A successful connect means the daemon is ready.
- The lock is `File::try_lock` on `toskd.lock`. If two `tosk` processes start a daemon at the same moment, the second `toskd` fails to take the lock and exits with code 1, and both clients connect to the first one.
- Once the lock is taken, any existing `toskd.sock` is left over from a crashed daemon and gets removed.
- `toskd` can also be started by hand. It runs in the foreground and logs to `stderr`.
- `toskd` takes no arguments. Startup errors go to `stderr` and exit with code 1.

## Shutdown

![shutdown](./diagrams/shutdown.png)

- Triggers: `SIGINT`, `SIGTERM`, or no connections for 60 seconds. The idle timer starts at launch, so a daemon nobody connected to also exits.
- The socket file is removed first, so no new client can connect.
- Then `Runtime::shutdown` runs. While it does, `hub` keeps forwarding events, so subscribers get `turn_cancelled` for running turns. Requests arriving in this phase get `ShuttingDown`.
- After that, every connection writes out what is already queued and closes. The lock is released when the process exits.
- To pick up a changed config, stop the daemon (`pkill toskd`) or wait for it to go idle.

## Subscriptions

![subscriptions](./diagrams/subscriptions.png)

Session states inside `hub`:

| State | Input | Result |
|---|---|---|
| - | `Subscribe` | `Open {connection}`, reply `true` |
| `Open` | `Subscribe` | connection added, reply `true` |
| `Open` | `Unsubscribe` / `Unregister` / slow client, others left | `Open` |
| `Open` | last subscriber gone | `Closing`, `Runtime::close` spawned |
| `Closing` | `Subscribe` | reply `false`, client gets `Busy` |
| `Closing` | close task finished | removed |
| `Open` | `Event` | line sent to every subscriber |
| `Closing` / - | `Event` | dropped |

- A connection subscribes before it calls `Runtime::open`. While a session is `Closing`, a new subscriber gets `Busy` and never reaches `Runtime::open`, so an `open` can't land between the decision to close and the actual `close`.
- `session/create` subscribes after `Runtime::create`. Nobody else knows the new id yet, so there is no race.
- If `Runtime::open` fails, the connection unsubscribes and responds with the mapped error.
- `session/close` removes the session from the connection's `opened` set, sends `Unsubscribe` and responds `null` at once. It does not wait for `Runtime::close`.
- When a connection ends (EOF, read error, or cancelled by `hub`), it sends `Unregister`. `hub` removes it from every session and ignores ids it no longer knows.
- `hub` serializes each `session/event` notification once and sends the same line to all subscribers.

## Requests

| Method | `connection` does |
|---|---|
| `session/create` | rejects a relative `workspace` with `InvalidParams`; `Runtime::create`; `Subscribe`; adds to `opened` |
| `session/open` | if already in `opened`: only `Runtime::open`; otherwise `Subscribe`, `Runtime::open`, adds to `opened` |
| `session/send` | `NotOpen` if not in `opened`; `Runtime::send` |
| `session/cancel` | `NotOpen` if not in `opened`; `Runtime::cancel` |
| `session/close` | `NotOpen` if not in `opened`; removes from `opened`; `Unsubscribe` |
| `session/list` | `Runtime::list` |
| `session/history` | `Runtime::history` |

- A line that is not JSON gets `ParseError` with `id: null`. The connection keeps going.
- `RuntimeError` maps to error codes as in the protocol docs: `NotActive` becomes `NotOpen`. After an agent dies, the session stays in `opened`, `Runtime::send` returns `NotActive`, and the client calls `session/open` again, which `Runtime::open` handles as a fresh load.

## Classes

![toskd](./classes/toskd.png)
