# Expected inventory: deferred

The current observer tracks actual wallet holdings, transaction movements and
request-linked trade exposure. It does not ingest canonical liquidity commands,
poll inventory targets, expose `/relay/liquidity`, or display an expected-inventory
panel. `liquidity_operations_topic` and `[relay.targets]` are rejected in runtime
configuration. No new Kafka stream is required or proposed.

Earlier accounting types and persisted event formats remain for compatibility;
they are not an active source of observer data. Any future expected-inventory
work must first verify the existing Solver liquidity CDC schema, writers and
live data, rather than assuming a custom command publisher exists.

See [the current source contract](relay-kafka.md).
