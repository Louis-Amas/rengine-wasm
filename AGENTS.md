# AGENTS.md

## Rules

1. **No code comments.** Keep names, types, and control flow self-explanatory.
2. **No unit tests (`#[cfg(test)]`).** Do not add unit test modules or mocks for internal functions.
3. **Verify with Deterministic Simulation Tests (DST).** Add and run seeded simulation scenarios in `crates/integration-tests/tests/paper_trading_dst.rs` using `mock_exchange::synthetic` and loopback stubs. Never require live networks or chain forks.
4. **Encode state machines in the type system.** Use explicit enums and typed transitions instead of boolean flags or sentinel strings.
5. **Lock-free actor hot paths.** Prefer single-owner actor loops, `watch` channels, and bounded `mpsc` queues over shared `Mutex`/`RwLock` on market data and execution paths. Minimize cloning and allocations.
6. **TigerStyle invariants.** Bound every queue, history buffer, and retry loop. Fail closed on corrupt persisted state. Assert critical financial and state invariants directly.
7. **Minimal, audited dependencies.** Keep workspace dependencies lean and up to date; consume `nanocode` directly as a Rust workspace dependency.
8. **No `docs/`, `.skills/`, or `.github/workflows/`.** Keep this repository a clean monorepo (engine, WASM strategies/transformers, embedded agent, mock exchange, UI, supervisor scripts).

## Verification Commands

```bash
DUCKDB_LIB_DIR=/opt/homebrew/lib DUCKDB_INCLUDE_DIR=/opt/homebrew/include DYLD_LIBRARY_PATH=/opt/homebrew/lib \
  cargo +1.99.0 check --workspace --tests
DUCKDB_LIB_DIR=/opt/homebrew/lib DUCKDB_INCLUDE_DIR=/opt/homebrew/include DYLD_LIBRARY_PATH=/opt/homebrew/lib \
  cargo +1.99.0 check -p trader --features nanocode
DUCKDB_LIB_DIR=/opt/homebrew/lib DUCKDB_INCLUDE_DIR=/opt/homebrew/include DYLD_LIBRARY_PATH=/opt/homebrew/lib \
  cargo +1.99.0 test -p integration-tests --test paper_trading_dst
python3 -B -m py_compile scripts/*.py
```
