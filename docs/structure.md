# Crates structure

```
crates/
  tosk-core/      lib - harness: loop, session, tools, llm, config
  toskd/          bin - daemon, JSON-RPC wrapper on tosk-core
  tosk-protocol/  lib - types JSON-RPC, common for toskd and tosk
  tosk/           bin - TUI
```

![Crates component diagram](./diagrams/crates.png)