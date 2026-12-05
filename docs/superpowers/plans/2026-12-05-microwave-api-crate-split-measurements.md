# Microwave API crate split — measurements

Machine: macOS, local workspace, `KACHE_DISABLED=1`, best of the runs below.
Timing is wall-clock from `/usr/bin/time -p`.

| Scenario | Before | After |
|---|---:|---:|
| cold `cargo check -p microwave-api --tests` (after `cargo clean`) | 52.65 s | 58.09 s |
| incremental touch MCP (`src/mcp/tools.rs` → `crates/microwave-mcp/src/tools.rs`) | 7.85 s | 7.75 s |
| incremental touch search (`src/search/query.rs` → `crates/microwave-search/src/query.rs`) | 7.63 s | 7.58 s |
| incremental touch limits (`src/limits/bucket.rs` → `crates/microwave-limits/src/bucket.rs`) | 7.40 s | 6.69 s |
| incremental touch a handler (`src/nodes.rs`) | 6.91 s | 7.01 s |
| `cargo build -p microwave-server` | 38.78 s | 48.41 s |

## Result

The split did **not** produce a meaningful incremental-build win. The touch
scenarios moved by less than a second in both directions, which is inside the
noise of this machine; the cold API check and a server build got slower. The
reason is visible in the numbers: the `microwave-api` library and its 69-file
integration-test target still dominate every check, and a touched extracted
crate still rebuilds its dependent API crate. Splitting the library moved the
compilation boundaries, not the expensive units.

The reviewability goal did land: `microwave-api/src` fell from 24,979 to 17,313
lines (about 31% smaller), and the search, limits and MCP internals now live in
4,656 / 979 / 2,042-line crates with their own tests and no router or `AppState`
dependency. `microwave-api` no longer has a direct `rmcp` or `schemars`
dependency.

Recommendation: keep the split for the review and dependency story, and do not
add more crates for build speed. The next build-time lever, if it is worth one,
is splitting the 35k-line integration-test target, not the library.
