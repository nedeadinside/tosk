# Crates structure

```
src/main.rs       bin - tosk-dev, interactive CLI straight over tosk-core (runs in TOSK_HOME like toskd)
crates/
  tosk-core/      lib - harness, see docs/tosk-core/
  toskd/          bin - daemon, JSON-RPC wrapper over tosk-core, see docs/toskd/
  tosk-protocol/  lib - JSON-RPC types shared by toskd and tosk, see docs/tosk-protocol/
  tosk/           bin - TUI client of toskd, see docs/tosk/
```

![Crates component diagram](./diagrams/crates.png)