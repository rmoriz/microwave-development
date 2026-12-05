# Microwave API crate split — measurements

Machine: macOS, local workspace, `KACHE_DISABLED=1`, best of the runs below.
Timing is wall-clock from `/usr/bin/time -p`.

| Scenario | Before | After |
|---|---:|---:|
| cold `cargo check -p microwave-api --tests` (after `cargo clean`) | 52.65 s | |
| incremental touch MCP (`src/mcp/tools.rs`) | 7.85 s | |
| incremental touch search (`src/search/query.rs`) | 7.63 s | |
| incremental touch limits (`src/limits/bucket.rs`) | 7.40 s | |
| incremental touch a handler (`src/nodes.rs`) | 6.91 s | |
| `cargo build -p microwave-server` | 38.78 s | |

Baseline note: the cold run rebuilt every workspace dependency after `cargo clean`
(80.0 GiB removed), so the API crate's own time is smaller than the total.
Incremental runs were all warm.
