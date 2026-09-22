# USD valuation for the Relay ledger dashboard

Status: proposal only. No pricing collector, schema, API, or dashboard changes are implemented by this document.

## Recommendation

Add **“Observed token flows — USD at selected end time”** alongside the existing exact-unit table. Keep the original amounts and attach a USD reference price to each chain/asset. For the first version, value all inflows and outflows using one price per asset at a common valuation time: the dashboard range end. For a live range, that means the latest sufficiently fresh price.

Reuse the solver’s existing pricing sources through a read-only, timestamped price interface, and save the observations locally in ClickHouse. Grafana should read the local prices; dashboard refreshes should not trigger production queries or upstream price requests.

Do not call this P&L. It values the movements this observer recorded. Missing evidence, refunds, gas, internal transfers and the selected wallet scope all affect the result.

## Define the number before choosing the price

For each chain/asset, retain the existing deduplicated movement selection and invalidation handling. Let `delta` be a movement’s signed amount in whole-token units and `P(asset, T)` its USD reference price at valuation time `T`:

- Inflow USD = sum of positive token deltas × P(asset, T).
- Outflow USD = absolute sum of negative token deltas × P(asset, T).
- Net USD = inflow USD − outflow USD.
- Portfolio net USD = sum of the asset-level net USD amounts, only when price coverage is complete for the selected nonzero movements.

Example: +1 ETH and −2,000 USDC, with ETH at $3,000 and USDC at $0.999, give $3,000 inflow, $1,998 outflow, and **+$1,002 net observed flow**. That is not proof of $1,002 profit.

The chosen reference price applies to both signs. A +1 ETH transfer into one tracked wallet and −1 ETH from another on the same chain therefore cancel at the combined-wallet level. Gross inflow/outflow still include both sides. Cross-chain representations retain separate identities and may have different valid prices.

This definition mirrors the existing token table directly. Its USD values can change when prices move even if the selected token movements do not. Display the valuation timestamp so that behavior is understandable.

A later, separately labelled view could value each movement at its execution time: `sum(delta × price_at_execution)`. That requires historical prices and trustworthy execution timestamps. It must not be silently mixed with end-time valuation; the two calculations can produce different results.

## What is already available

These findings come from local source inspection, not an audit of the deployed pricing service or live price-table coverage.

| Existing component | Useful property | Limitation |
| --- | --- | --- |
| Solver `usd_prices` table | Chain + address + timestamp identity; stores integer-scaled USD values; existing nearest-prior lookup | Mixes day-bucketed historical prices with minute-bucketed samples. The inspected schema does not identify provider or granularity. Coverage/freshness must be measured. |
| Solver major-token price aggregation | Combines configured provider feeds per chain/address | The inspected job runs every 500 ms and writes Redis values with a one-second TTL. The value alone lacks a source-market timestamp and provenance. It is not a historical archive. |
| Solver `realTimeUsdPrice` | Uses configured provider metadata; has a 60-second cache | Can return zero for missing mappings. Cache writes and provider calls make it unsuitable to import directly into a strictly read-only observer. |
| Pricing service `/price` client | Carries provider, timestamp, scaling and spread information | Returns pair/executable pricing. A token/USDC execution quote is not automatically a neutral token/USD reference price. |
| Existing chains inventory | Provides chain, address/mint, currency ID, symbol and decimals | Contains no USD price field in the inspected inventory. Symbols are display labels, not price identities. |

The inspected solver defines USD reference-price scale as **10^6**, independently of token decimals. This must be verified against the actual source contract before implementation. The separate pair-pricing service uses its own rate/output-decimal convention; those values must not be decoded with the USD-cache rule.

## How I would obtain prices

### First choice: reuse the existing feeds, with an explicit contract

Identify an existing read-only spot-price interface that can return the requested chain/assets in batches. If none exists, propose a small read-only adapter over the already-produced price data rather than importing solver conversion helpers into this observer.

Required response information:

- Exact asset identity and price identifier.
- Positive USD price as decimal text, with an explicit scale if integer encoded.
- Market/source timestamp, retrieval timestamp, and provider or aggregation identity.
- Quote currency and any conversion used to reach USD.
- Freshness/quality status and, where available, provider confidence or spread.

A Redis key being alive proves that the cache was refreshed recently; it does not by itself prove the underlying market quote is fresh. If only cache retrieval time is available, preserve that limitation explicitly and treat the quote as approximate rather than inventing a source timestamp.

Reference prices should be independent of the amount being valued. Executable quotes embed trade size, route, spread and liquidity effects. They belong in a separate liquidation-value view if wanted later.

### Existing PostgreSQL cache: useful for validation and limited historical coverage

Use SELECT-only reads of `usd_prices` for the actual assets and time range needed. Batch requests and cache the results locally. Do not scan the whole currency registry on each refresh, and do not poll production once per movement.

Before using this as the primary source, measure asset coverage, sample spacing, price age and scale against known tokens. Minute-truncated timestamps can also predate the actual quote within that minute; they do not establish exact point-in-time availability. Daily prices should be labelled daily estimates, not minute-accurate historical observations.

Do not call `getAvailableUsdPrice` directly: the inspected helper can fetch upstream prices and write to the production cache. Its missing-price and staleness behavior is also too permissive for an honest dashboard total.

### Additional providers only for explicit coverage gaps

If the existing feeds cannot price some assets, add a documented secondary provider mapping for those identities. Store its provenance and quality separately. Do not silently substitute a symbol match, a similarly named token, or a dollar peg.

Provider choice, credentials, coverage and current API limits remain implementation questions. No new subscription or external integration is assumed here.

## Identity, timing and quality rules

Price identity starts with **chain ID + canonical token address/mint**, including an explicit native-asset representation. Preserve the chain’s address semantics; do not lowercase case-sensitive mint identifiers. Resolve native/wrapped equivalents through a reviewed mapping, while keeping their ledger rows separate. Derivative and receipt tokens need their own rate; an ETH-like name is insufficient.

Stablecoins use observed USD prices. Do not hardcode USDC/USDT to $1. A token quoted in USDC needs a contemporaneous USDC/USD conversion before being labelled USD.

For end-time valuation, select the most recent acceptable quote whose actual source timestamp is at or before `T`. A newly fetched quote after a historical range end cannot fill that historical price. Preserve missing history instead. Label bucketed historical approximations separately.

Proposed initial live policy, subject to checking actual feed cadence:

- Collect active asset prices in batches every 30 seconds.
- Accept source age up to 60 seconds for the standard live view.
- Show older available prices as stale; do not silently extend the threshold for illiquid assets.
- Reject missing, zero, negative, non-finite, malformed and unscaled prices.
- Distinguish fresh, stale, missing mapping, missing historical sample, approximate and provider error.

Keep price freshness and ledger freshness separate. A fresh price cannot make delayed orders current. The present order observer rescans its growing startup window and can publish movements in minute-scale bursts; pricing must not hide or add to that delay.

## Proposed local data path

An independent collector reads prices for assets actually present in observed movements, stores snapshots in local ClickHouse, and exposes collection health. It does not run inside the crank, block order ingestion, execute swaps, or write production data.

For each snapshot, retain chain/asset, canonical price mapping, decimal USD price, source time, retrieval time, provider, source granularity, quality and a mapping/policy version. Repeated collection of the same source quote must not make it appear newer.

Start with prices captured from deployment onward. Historical ranges with no suitable price remain unpriced; backfill only from a verified historical source and retain its resolution. New provider data should not overwrite the audit trail of an earlier valuation silently.

Reuse the ledger’s movement identity `(chain, transaction, source position, wallet)` and its invalidation rules. Select one movement version and one price per identity; joins must never multiply movements. Preserve decimal arithmetic through multiplication and summation, check overflow and choose an explicit rounding rule. Token deltas are already whole-token decimals—do not divide them by token decimals again. Round to cents only for display.

Do not add execution fee amounts separately when those fees already exist as ledger movements.

## Dashboard presentation

Add these fields beside the existing token totals:

| Identity and amounts | Price evidence | USD values |
| --- | --- | --- |
| Exact chain ID, chain name, asset, token inflow/outflow/net | USD price, valuation time, source time, age, provider, quality | Inflow USD, outflow USD, net USD |

Also show a net-USD summary and a price-coverage summary. Missing prices produce NULL, never zero. If any selected nonzero movement lacks an acceptable price, the complete total is unavailable; a separate **priced subtotal — partial** can remain visible. Show unpriced movement/asset counts and token amounts grouped by asset. Do not report a USD-weighted coverage percentage when the unknown portion has no known USD value.

“Complete price coverage” only means every selected movement was priced. It does not mean transaction evidence or observed ledger coverage is complete. Keep the existing source-health and evidence-gap indicators visible.

## Validation before implementation is considered done

1. Compare known ETH, SOL and stablecoin quotes with the solver source at matching timestamps; verify the 10^6 scale and provider-specific exceptions.
2. Check native assets, different chain token decimals, case-sensitive mints, missing mappings and a stablecoin depeg example.
3. Confirm a same-asset tracked-wallet transfer cancels in net USD at a common mark and that gas is not counted twice.
4. Verify duplicate exports, removed movements and late metadata do not inflate totals.
5. Verify stale/missing prices produce partial coverage and historical ranges never silently use present-day quotes.
6. Confirm changing prices changes reference-time valuation without changing exact token amounts.
7. Measure collector load and verify price-source failures leave observer ingestion unaffected.

## Source references and open checks

Observer sources: [ledger dashboard generator](../scripts/build_relay_ledger_dashboard.py), [typed exported rows](../crates/types/src/db/relay.rs), and [movement schema](../crates/db/clickhouse_migrations/0041_relay_movement.sql).

Solver source inspected in the local `/tmp/pr13182` checkout:

- `packages/cross-chain-solver/src/common/prices.ts`: cache reads, upstream fallback, daily/minute writes, real-time cache.
- `packages/cross-chain-solver/src/services/pricing/convert.ts`: USD price scale.
- `packages/cross-chain-solver/src/jobs/misc/major-token-prices.ts`: provider aggregation and short-lived Redis values.
- `packages/cross-chain-solver/src/services/pricing/index.ts`: pair-pricing response contract.
- `packages/cross-chain-solver/src/migrations/1705923857695_usd-prices.sql` and `1710699002295_usd-prices-chain-id.sql`: historical price storage identity and numeric representation.

Before coding, verify the deployed source version, a permitted read-only access path, actual token coverage, timestamp semantics and acceptable historical resolution. The recommendation is to reuse existing prices, make their quality explicit, and keep valuation independent of ledger ingestion.
