#!/usr/bin/env -S uv run --no-project
"""Observe a local relay-observer and persist operational samples in ClickHouse.

No production database queries or RPC calls. Credentials stay in the private
observer TOML. Run one instance; pending samples are spooled locally on failure.
"""
import argparse
import concurrent.futures
import datetime as dt
from decimal import Decimal, localcontext
import json
import os
from pathlib import Path
import shutil
import subprocess
import time
import tomllib
import urllib.parse
import urllib.request
import uuid

DDL = """
CREATE TABLE IF NOT EXISTS observer_monitor (
 sampled_at DateTime64(3, 'UTC'), run_id String, metric LowCardinality(String),
 chain_id UInt64, label String, value Float64
) ENGINE = ReplacingMergeTree ORDER BY (metric, chain_id, label, sampled_at, run_id)
PARTITION BY toDate(sampled_at) TTL toDateTime(sampled_at) + INTERVAL 30 DAY
"""

BALANCE_DDL = """
CREATE TABLE IF NOT EXISTS observer_balance_snapshot (
 sampled_at DateTime64(3, 'UTC'), run_id String, chain_id UInt64,
 chain_name LowCardinality(String), token_id LowCardinality(String),
 symbol LowCardinality(String), asset String, balance Nullable(String),
 expected_wallets UInt32, observed_wallets UInt32, complete Bool, fresh Bool,
 oldest_observed_at Nullable(DateTime64(3, 'UTC')), pinned Bool
) ENGINE = ReplacingMergeTree ORDER BY (token_id, chain_id, sampled_at, run_id)
PARTITION BY toDate(sampled_at) TTL toDateTime(sampled_at) + INTERVAL 30 DAY
"""

HISTOGRAM_DDL = """
CREATE TABLE IF NOT EXISTS observer_latency_histogram (
 sampled_at DateTime64(3, 'UTC'), window_start DateTime64(3, 'UTC'),
 run_id String, generation String, latency_id LowCardinality(String),
 upper_us Array(UInt64), counts Array(UInt64), samples UInt64
) ENGINE = ReplacingMergeTree
ORDER BY (latency_id, sampled_at, run_id)
PARTITION BY toDate(sampled_at) TTL toDateTime(sampled_at) + INTERVAL 30 DAY
"""


COUNTER_DDL = """
CREATE TABLE IF NOT EXISTS observer_counter_delta (
 sampled_at DateTime64(3, 'UTC'), window_start DateTime64(3, 'UTC'),
 run_id String, generation String, name LowCardinality(String),
 delta UInt64, interval_seconds Float64
) ENGINE = ReplacingMergeTree ORDER BY (name, sampled_at, run_id)
PARTITION BY toDate(sampled_at) TTL toDateTime(sampled_at) + INTERVAL 30 DAY
"""
HOLDING_DDL = """
CREATE TABLE IF NOT EXISTS observer_holding_snapshot (
 sampled_at DateTime64(3, 'UTC'), run_id String, chain_id UInt64,
 chain_name LowCardinality(String), token_id LowCardinality(String),
 wallet String, asset String, present Bool, fresh Bool, pinned Bool,
 observed_at Nullable(DateTime64(3, 'UTC')), ttl_ms Float64
) ENGINE = ReplacingMergeTree ORDER BY (chain_id, wallet, asset, sampled_at, run_id)
PARTITION BY toDate(sampled_at) TTL toDateTime(sampled_at) + INTERVAL 7 DAY
"""


def counter_deltas(data, previous, timestamp, run_id):
    generation = data.get('histogram_generation')
    if not generation: return [], previous
    current = {k:v for k,v in data['counters'].items() if not k.startswith('gauge|')}
    state = generation, timestamp, current
    if previous is None or previous[0] != generation: return [], state
    seconds = (dt.datetime.fromisoformat(timestamp) - dt.datetime.fromisoformat(previous[1])).total_seconds()
    if seconds <= 0: return [], previous
    return [dict(sampled_at=timestamp, window_start=previous[1], run_id=run_id,
                 generation=generation, name=name, delta=value-previous[2].get(name, 0),
                 interval_seconds=seconds)
            for name,value in current.items() if value >= previous[2].get(name, 0)], state


def holding_samples(checkpoints, balances, config, timestamp, run_id):
    by_key = {c['key']: c for c in checkpoints}
    chains = {c['chain_id']: c for c in config['relay']['chains'].values()}
    now = dt.datetime.fromisoformat(timestamp).replace(tzinfo=dt.timezone.utc)
    rows = []
    for balance in balances:
        settings = chains[balance['chain_id']]
        cadence = settings['block_time']
        ttl = float(cadence[:-2])*3 if cadence.endswith('ms') else float(cadence[:-1])*3000
        for wallet in settings['wallets']:
            wallet = wallet.lower() if wallet.startswith('0x') else wallet
            cp = by_key.get(f"{balance['asset']}|{wallet}")
            at = dt.datetime.fromisoformat(cp['observed_at'].replace('Z', '+00:00')) if cp else None
            rows.append(dict(sampled_at=timestamp, run_id=run_id, chain_id=balance['chain_id'],
                chain_name=balance['chain_name'], token_id=balance['token_id'], wallet=wallet,
                asset=balance['asset'], present=cp is not None,
                fresh=at is not None and (now-at).total_seconds()*1000 <= ttl,
                pinned=bool(cp and cp['at']['pinned']), ttl_ms=ttl,
                observed_at=at.strftime('%Y-%m-%d %H:%M:%S.%f')[:-3] if at else None))
    return rows


def histogram_deltas(data, previous, timestamp, run_id):
    """Difference cumulative disjoint buckets, never average percentiles.

    First samples and process restarts establish a baseline. Failed API polls
    leave the previous baseline intact, so the next interval includes the gap.
    """
    generation = data.get('histogram_generation')
    if not generation: return [], previous
    current = {name: dict(buckets) for name, buckets in data['latency_histograms']}
    state = (generation, timestamp, current)
    if previous is None or previous[0] != generation: return [], state
    rows = []
    for name, buckets in current.items():
        old = previous[2].get(name, {})
        counts = {upper: count - old.get(upper, 0) for upper, count in buckets.items()}
        if any(value < 0 for value in counts.values()): continue
        counts = {upper: count for upper, count in sorted(counts.items()) if count}
        if counts:
            rows.append(dict(sampled_at=timestamp, window_start=previous[1],
                run_id=run_id, generation=generation, latency_id=name,
                upper_us=list(counts), counts=list(counts.values()),
                samples=sum(counts.values())))
    return rows, state


def balance_samples(checkpoints, config, inventory, timestamp, run_id):
    """Sum each configured wallet once, preserving exact decimals and missing data."""
    by_key = {c['key']: c for c in checkpoints}
    configured = {c['chain_id']: c for c in config['relay']['chains'].values()}
    rows = []
    now = dt.datetime.fromisoformat(timestamp).replace(tzinfo=dt.timezone.utc)
    for chain in inventory['chains']:
        if chain['id'] not in configured: continue
        settings = configured[chain['id']]
        wallets = settings['wallets']
        assets = {}
        for token in [chain['currency']] + chain['solverCurrencies']:
            address = token['address']
            if address in ('0x0000000000000000000000000000000000000000', '11111111111111111111111111111111'):
                address = 'native'
            elif chain['vmType'] == 'evm': address = address.lower()
            assets[f"{chain['id']}:{address}"] = token
        for asset, token in assets.items():
            found = [by_key[f'{asset}|{wallet.lower() if chain["vmType"] == "evm" else wallet}']
                     for wallet in wallets
                     if f'{asset}|{wallet.lower() if chain["vmType"] == "evm" else wallet}' in by_key]
            complete = len(found) == len(wallets) and len(wallets) > 0
            dates = [dt.datetime.fromisoformat(c['observed_at'].replace('Z', '+00:00')) for c in found]
            oldest = min(dates) if dates else None
            cadence = settings['block_time']
            ttl = float(cadence[:-2]) * 3 if cadence.endswith('ms') else float(cadence[:-1]) * 3000
            with localcontext() as ctx:
                ctx.prec = 80
                balance = str(sum((Decimal(c['balance']) for c in found), Decimal(0))) if complete else None
            rows.append(dict(sampled_at=timestamp, run_id=run_id, chain_id=chain['id'],
                chain_name=chain.get('displayName') or chain['name'], token_id=token['id'],
                symbol=token['symbol'], asset=asset, balance=balance,
                expected_wallets=len(wallets), observed_wallets=len(found), complete=complete,
                fresh=complete and (now - oldest).total_seconds() * 1000 <= ttl,
                oldest_observed_at=oldest.strftime('%Y-%m-%d %H:%M:%S.%f')[:-3] if oldest else None,
                pinned=complete and all(c['at']['pinned'] for c in found)))
    return rows


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--config', type=Path, required=True)
    parser.add_argument('--pid-file', type=Path, required=True)
    parser.add_argument('--chains', type=Path, help='Private /api/relay/chains response for canonical token IDs')
    parser.add_argument('--interval', type=float, default=10)
    parser.add_argument('--once', action='store_true')
    args = parser.parse_args()
    config = tomllib.loads(args.config.read_text())
    ch = config['db']['clickhouse']
    assert urllib.parse.urlparse(ch['url']).hostname in ('localhost', '127.0.0.1', '::1')
    assert args.interval >= 5
    root = args.pid_file.parent
    spool = root / 'monitor-pending.jsonl'
    balance_spool = root / 'monitor-balances-pending.jsonl'
    histogram_spool = root / 'monitor-histograms-pending.jsonl'
    histogram_previous = None
    counter_previous = None
    counter_spool = root / "monitor-counters-pending.jsonl"
    holding_spool = root / "monitor-holdings-pending.jsonl"
    inventory = json.loads(args.chains.read_text()) if args.chains else None
    run_id = str(uuid.uuid4())
    api = f"http://127.0.0.1:{config['http_api_port']}"

    def sql(query, rows=None):
        payload = query
        if rows is not None:
            payload += '\n' + rows
        url = ch['url'].rstrip('/') + '/?' + urllib.parse.urlencode({'database': ch['db_name']})
        request = urllib.request.Request(url, payload.encode(), {
            'X-ClickHouse-User': ch['user'], 'X-ClickHouse-Key': ch['password']})
        with urllib.request.urlopen(request, timeout=10) as response:
            return response.read().decode()

    def get(path):
        started = time.monotonic()
        try:
            with urllib.request.urlopen(api + path, timeout=5) as response:
                data = json.load(response)
            return path, (time.monotonic() - started) * 1000, data, None
        except Exception as error:
            return path, (time.monotonic() - started) * 1000, None, type(error).__name__

    initialized = False
    resource_previous = {}
    with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
        while True:
            started = time.monotonic()
            timestamp = dt.datetime.now(dt.timezone.utc).strftime('%Y-%m-%d %H:%M:%S.%f')[:-3]
            rows = []

            def sample(metric, value, chain_id=0, label=''):
                rows.append(dict(sampled_at=timestamp, run_id=run_id, metric=metric,
                                 chain_id=chain_id, label=label, value=value))

            status = dict(sampled_at=timestamp, run_id=run_id, errors=[])
            try:
                pid = int(args.pid_file.read_text().strip())
                proc = subprocess.run(['ps', '-p', str(pid), '-o', '%cpu=,rss='],
                                      capture_output=True, text=True, timeout=2)
                cpu, rss = map(float, proc.stdout.split())
                sample('process_up', 1)
                sample('process_cpu_percent', cpu)
                sample('process_rss_bytes', rss * 1024)
            except (ValueError, OSError, subprocess.TimeoutExpired):
                sample('process_up', 0)
            db = Path(config['db']['duckDbPath'])
            sample('duckdb_bytes', db.stat().st_size if db.exists() else 0)
            wal = Path(str(db) + '.wal')
            sample('duckdb_wal_bytes', wal.stat().st_size if wal.exists() else 0)
            sample('disk_free_bytes', shutil.disk_usage(root).free)
            for metric, value in [('duckdb',db.stat().st_size if db.exists() else 0),
                                  ('duckdb_wal',wal.stat().st_size if wal.exists() else 0)]:
                previous = resource_previous.get(metric)
                if previous and started > previous[0]:
                    sample(metric+'_growth_bytes_per_second',(value-previous[1])/(started-previous[0]))
                resource_previous[metric] = started,value
            balance_rows = []
            histogram_rows = []
            counter_rows = []
            holding_rows = []
            paths = ['/observer/health', '/observer/metrics', '/relay/targets']
            if inventory: paths.append('/observer/checkpoints')
            for path, elapsed, data, error in pool.map(get, paths):
                sample('api_latency_ms', elapsed, label=path)
                sample('api_up', int(error is None), label=path)
                if error:
                    status['errors'].append(dict(route=path, error=error))
                    continue
                if path == '/observer/health':
                    status['health'] = data
                    sample('tracking_only', int(data.get('tracking_only', False)))
                    sample('order_source_healthy', int(data.get('order_source_healthy', False)))
                    for key in ('orders', 'executions', 'movements', 'checkpoints', 'coverage_gaps'):
                        sample(key, data[key])
                    for chain in data['chains']:
                        for key in ('fresh', 'expected_holdings', 'observed_holdings', 'ttl_ms'):
                            sample('chain_' + key, int(chain[key]), chain['chain_id'])
                elif path == '/observer/metrics':
                    counter_rows, counter_previous = counter_deltas(data, counter_previous, timestamp, run_id)
                    histogram_rows, histogram_previous = histogram_deltas(
                        data, histogram_previous, timestamp, run_id)
                    status['latency_histograms'] = dict(stages=len(histogram_rows),
                        samples=sum(row['samples'] for row in histogram_rows))
                    for key, value in data['counters'].items():
                        sample('engine_metric', value, label=key)
                    status['engine_metrics'] = data['counters']
                elif path == '/relay/targets':
                    status['targets'] = {key: data.get(key) for key in ('enabled', 'fresh', 'complete', 'last_poll_succeeded')}
                    for key in ('fresh', 'complete', 'last_poll_succeeded'):
                        if isinstance(data.get(key), bool): sample('targets_' + key, int(data[key]))
                elif path == '/observer/checkpoints':
                    balance_rows = balance_samples(data['checkpoints'], config, inventory, timestamp, run_id)
                    holding_rows = holding_samples(data['checkpoints'], balance_rows, config, timestamp, run_id)
                    status['balances'] = dict(pairs=len(balance_rows), complete=sum(r['complete'] for r in balance_rows), fresh=sum(r['fresh'] for r in balance_rows))
            try:
                if not initialized:
                    sql(DDL)
                    sql(BALANCE_DDL)
                    sql(HISTOGRAM_DDL)
                    sql(COUNTER_DDL)
                    sql(HOLDING_DDL)
                    initialized = True
                stats = json.loads(sql("""SELECT
                    (SELECT count() FROM system.parts WHERE active AND database=currentDatabase()) AS active_parts,
                    (SELECT sum(bytes_on_disk) FROM system.parts WHERE active AND database=currentDatabase()) AS data_bytes,
                    (SELECT count() FROM system.merges WHERE database=currentDatabase()) AS active_merges,
                    (SELECT value FROM system.metrics WHERE metric='MemoryTracking') AS memory_bytes
                    FORMAT JSONEachRow"""))
                for key, value in stats.items(): sample('clickhouse_' + key, float(value or 0))
                sample('clickhouse_up', 1)
            except Exception as error:
                sample('clickhouse_up', 0)
                status['errors'].append(dict(stage='clickhouse_probe', error=type(error).__name__))
            with spool.open('a') as stream:
                for row in rows: stream.write(json.dumps(row) + '\n')
                stream.flush()
                os.fsync(stream.fileno())
            try:
                sql('INSERT INTO observer_monitor FORMAT JSONEachRow', spool.read_text())
                spool.write_text('')
            except Exception as error:
                status['errors'].append(dict(stage='clickhouse_insert', error=type(error).__name__))
            if inventory:
                with balance_spool.open('a') as stream:
                    for row in balance_rows: stream.write(json.dumps(row) + '\n')
                    stream.flush()
                    os.fsync(stream.fileno())
                if balance_spool.stat().st_size:
                    try:
                        sql('INSERT INTO observer_balance_snapshot FORMAT JSONEachRow', balance_spool.read_text())
                        balance_spool.write_text('')
                    except Exception as error:
                        status['errors'].append(dict(stage='balance_insert', error=type(error).__name__))
            with histogram_spool.open('a') as stream:
                for row in histogram_rows: stream.write(json.dumps(row) + '\n')
                stream.flush()
                os.fsync(stream.fileno())
            if histogram_spool.stat().st_size:
                try:
                    sql('INSERT INTO observer_latency_histogram FORMAT JSONEachRow', histogram_spool.read_text())
                    histogram_spool.write_text('')
                except Exception as error:
                    status['errors'].append(dict(stage='histogram_insert', error=type(error).__name__))
            for pending_file, table, samples in (
                (counter_spool, 'observer_counter_delta', counter_rows),
                (holding_spool, 'observer_holding_snapshot', holding_rows),
            ):
                with pending_file.open('a') as stream:
                    for row in samples: stream.write(json.dumps(row) + '\n')
                    stream.flush()
                    os.fsync(stream.fileno())
                if pending_file.stat().st_size:
                    try:
                        sql(f'INSERT INTO {table} FORMAT JSONEachRow', pending_file.read_text())
                        pending_file.write_text('')
                    except Exception as error:
                        status['errors'].append(dict(stage=table+'_insert', error=type(error).__name__))
            status['pending_monitor_bytes'] = sum(file.stat().st_size for file in
                (spool, balance_spool, histogram_spool, counter_spool, holding_spool) if file.exists())
            temporary = root / 'monitor-status.tmp'
            temporary.write_text(json.dumps(status, indent=2))
            temporary.replace(root / 'monitor-status.json')
            print(json.dumps({k:v for k,v in status.items() if k not in ('health','engine_metrics')}), flush=True)
            if args.once: return
            time.sleep(max(0, args.interval - (time.monotonic() - started)))


if __name__ == '__main__':
    main()
