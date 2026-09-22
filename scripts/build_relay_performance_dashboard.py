#!/usr/bin/env -S uv run --no-project
"""Extend the checked-in observer dashboard; no network or private configuration."""
import copy
import json
from pathlib import Path

PATH = Path(__file__).resolve().parents[1] / 'deploy/grafana/dashboards/relay-observer/performance.json'

def build():
    dashboard = json.loads(PATH.read_text())
    old = [p for p in dashboard['panels'] if p['id'] < 100]
    base = next(p for p in old if p['id'] == 14)
    panels = []
    y = 0
    next_id = 100
    def panel(title, sql, unit='ms', table=False, description='', width=24):
        nonlocal y, next_id
        p = copy.deepcopy(base)
        p.update(id=next_id, title=title, description=description, type='table' if table else 'timeseries',
                 gridPos=dict(x=0,y=y,w=width,h=9 if table else 8))
        next_id += 1; y += p['gridPos']['h']
        target = p['targets'][0]
        target.update(rawSql=sql, format=1 if table else 0, queryType='table' if table else 'timeseries')
        p['fieldConfig'] = dict(defaults=dict(unit=unit, decimals=2,
            custom={} if table else dict(lineWidth=1,fillOpacity=0,spanNulls=False)), overrides=[])
        p['options'] = dict(showHeader=True) if table else dict(legend=dict(displayMode='table',placement='right',calcs=['lastNotNull']),tooltip=dict(mode='multi',sort='desc'))
        if table:
            p['fieldConfig']['defaults'] = dict(decimals=2)
            for suffix, u in [('_ms','ms'),('_s','s'),('_bytes','bytes')]:
                p['fieldConfig']['overrides'].append(dict(matcher=dict(id='byRegexp',options=f'.*{suffix}$'),properties=[dict(id='unit',value=u)]))
        panels.append(p)
        return p
    def row(title):
        nonlocal y, next_id
        panels.append(dict(id=next_id,type='row',title=title,collapsed=False,gridPos=dict(x=0,y=y,w=24,h=1),panels=[]))
        next_id += 1; y += 1
    def histogram(title, predicate, quantiles=(.5,.9,.95,.99), chain=False):
        for q in quantiles:
            label = "concat(if(empty(n.chain_name),splitByChar('|',latency_id)[2],n.chain_name), ' / ', splitByChar('|',latency_id)[3])" if chain else 'latency_id'
            join = " LEFT JOIN (SELECT toString(chain_id) AS chain, anyLast(chain_name) AS chain_name FROM observer_balance_snapshot GROUP BY chain_id) n ON splitByChar('|',latency_id)[2]=n.chain " if chain else ' '
            panel(f'{title} — p{int(q*100)}', f"SELECT $__timeInterval(sampled_at) AS time, {label} AS stage, quantileExactWeighted({q})(upper,weight)/1000 AS ms FROM observer_latency_histogram FINAL {join} ARRAY JOIN upper_us AS upper,counts AS weight WHERE $__timeFilter(sampled_at) AND ({predicate}) GROUP BY time,stage ORDER BY time", description='Weighted operation histogram. Includes errors/cancellations. No samples means missing data. See sample counts table; percentiles are bucket upper bounds (up to 3.125% rounding).')
    def gauge(title, predicate, unit='short'):
        return panel(title, f"SELECT $__timeInterval(sampled_at) AS time,label AS stage,argMax(value,sampled_at) AS value FROM observer_monitor FINAL WHERE $__timeFilter(sampled_at) AND metric='engine_metric' AND ({predicate}) GROUP BY time,stage ORDER BY time", unit)
    def rates(title, predicate):
        return panel(title, f"SELECT $__timeInterval(sampled_at) AS time,name AS stage,sum(delta)/sum(interval_seconds) AS per_second FROM observer_counter_delta FINAL WHERE $__timeFilter(sampled_at) AND ({predicate}) GROUP BY time,stage ORDER BY time", 'ops', description='Counter deltas divided by measured collection duration. Restarts establish a new baseline; unavailable intervals are not zeros.')
    row('Chain health and balance coverage')
    panel('Per-chain balance health', """SELECT chain_name AS chain,
count() AS holdings,countIf(present) AS observed,countIf(NOT present) AS missing,
countIf(present AND dateDiff('millisecond',observed_at,now64(3))<=ttl_ms) AS fresh,
countIf(present AND NOT pinned) AS unpinned,
max(dateDiff('second',observed_at,now64(3))) AS oldest_balance_s,
dateDiff('second',max(last_sample_at),now64(3)) AS sample_age_s,
multiIf(sample_age_s>60,'unknown',missing>0,'degraded',fresh<holdings,'stale','healthy') AS status
FROM (SELECT chain_id,chain_name,wallet,asset,argMax(present,sampled_at) AS present,
argMax(pinned,sampled_at) AS pinned,argMax(tuple(observed_at),sampled_at).1 AS observed_at,
argMax(ttl_ms,sampled_at) AS ttl_ms,max(sampled_at) AS last_sample_at
FROM observer_holding_snapshot FINAL GROUP BY chain_id,chain_name,wallet,asset)
GROUP BY chain_name ORDER BY missing DESC,oldest_balance_s DESC""", table=True)
    panel('Stale or missing holdings — wallet and token', """SELECT chain_name,wallet,token_id,asset,present,pinned,
dateDiff('second',observed_at,now64(3)) AS balance_age_s,ttl_ms,
dateDiff('second',last_sample_at,now64(3)) AS sample_age_s,
multiIf(sample_age_s>60,'unknown',NOT present,'missing',balance_age_s*1000>ttl_ms,'stale','healthy') AS status
FROM (SELECT chain_name,wallet,token_id,asset,argMax(present,sampled_at) AS present,
argMax(pinned,sampled_at) AS pinned,argMax(tuple(observed_at),sampled_at).1 AS observed_at,
argMax(ttl_ms,sampled_at) AS ttl_ms,max(sampled_at) AS last_sample_at
FROM observer_holding_snapshot FINAL GROUP BY chain_name,wallet,token_id,asset)
WHERE status!='healthy' ORDER BY present,balance_age_s DESC""", table=True)
    panel('Per-chain RPC health — last 5 minutes', """SELECT n.chain_name, r.chain,
r.samples,r.p99_ms,e.error_percent,
q.pending_transactions,q.queue_sample_age_s
FROM (SELECT splitByChar('|',latency_id)[2] AS chain,sum(weight) AS samples,
quantileExactWeighted(0.99)(upper,weight)/1000 AS p99_ms
FROM observer_latency_histogram FINAL ARRAY JOIN upper_us AS upper,counts AS weight
WHERE sampled_at>now()-INTERVAL 5 MINUTE AND (endsWith(latency_id,'|multicall') OR endsWith(latency_id,'|balances')) GROUP BY chain) r
LEFT JOIN (SELECT toString(chain_id) AS chain,anyLast(chain_name) AS chain_name FROM observer_balance_snapshot GROUP BY chain_id) n USING chain
LEFT JOIN (SELECT splitByChar('|',name)[2] AS chain,
100*sumIf(delta,endsWith(name,'|error') OR endsWith(name,'|cancelled'))/nullIf(sum(delta),0) AS error_percent
FROM observer_counter_delta FINAL WHERE sampled_at>now()-INTERVAL 5 MINUTE
AND startsWith(name,'relay|') AND splitByChar('|',name)[3] IN ('multicall','balances','head_poll','execution')
AND (endsWith(name,'|ok') OR endsWith(name,'|error') OR endsWith(name,'|cancelled')) GROUP BY chain) e USING chain
LEFT JOIN (SELECT splitByChar('|',label)[3] AS chain,value AS pending_transactions,sample_age_seconds AS queue_sample_age_s
FROM observer_current WHERE metric='engine_metric' AND endsWith(label,'|fetch_pending')) q USING chain
ORDER BY p99_ms DESC SETTINGS join_use_nulls=1""",table=True,description='RPC p99 covers balance operations; error ratio covers completed/cancelled top-level RPC operations. Missing statistics are NULL, never healthy zeros. Chains without recent RPC samples remain visible in the balance-health table.')
    row('RPC producers — one line per chain')
    histogram('Multicall per chain', "startsWith(latency_id,'relay|') AND endsWith(latency_id,'|multicall')",chain=True)
    histogram('Direct balance reads per chain', "startsWith(latency_id,'relay|') AND endsWith(latency_id,'|balances')",chain=True)
    histogram('Head detection and scheduling', "endsWith(latency_id,'|block_detection') OR endsWith(latency_id,'|head_delivery_to_processing')",(.5,.99),chain=True)
    rates('RPC errors, cancellations, timeouts and rate-limit indications', "startsWith(name,'relay|') AND (endsWith(name,'|error') OR endsWith(name,'|timeout') OR endsWith(name,'|cancelled') OR endsWith(name,'|rate_limited'))")
    rates('RPC completed operations and multicall subcall outcomes', "startsWith(name,'relay|') AND (endsWith(name,'|ok') OR endsWith(name,'|error') OR endsWith(name,'|decode_error') OR endsWith(name,'|cancelled'))")
    rates('Pinned successes, fallback and retry counts' , "endsWith(name,'|pinned_ok') OR endsWith(name,'|pinned_failed') OR endsWith(name,'|unpinned_ok') OR endsWith(name,'|retry')")
    rates('Block heights skipped between processed heads', "endsWith(name,'|blocks_coalesced_or_missed')")
    row('Order and transaction producers')
    histogram('PostgreSQL query, decode and mapping', "startsWith(latency_id,'relay|postgres|') AND NOT endsWith(latency_id,'durable_receipt')",(.5,.90,.99))
    histogram('Changed order source timestamp to observation — replay excluded', "latency_id='relay|postgres|source_timestamp_to_observed'",(.5,.90,.99))
    rates('PostgreSQL rows read and changed orders' , "name IN ('relay|postgres|order_rows_read','relay|postgres|entry_rows_read','relay|postgres|changed_orders')")
    panel('Order-source observation age and last successful query', """SELECT label,
if(endsWith(label,'_unix_ms'),(toUnixTimestamp64Milli(now64(3))-value)/1000,NULL) AS age_s,
dateDiff('second',last_sample_at,now()) AS sample_age_s
FROM observer_current WHERE metric='engine_metric' AND label IN (
'gauge|relay|postgres|last_snapshot_started_unix_ms','gauge|relay|postgres|snapshot|last_ok_unix_ms')""",table=True,description='Age of the last accepted snapshot start is source freshness, not an exact database commit watermark. Last successful query excludes the subsequent durable-receipt wait.')
    histogram('Transaction network and decode per chain', "endsWith(latency_id,'|execution_network') OR endsWith(latency_id,'|execution_decode')",(.5,.90,.99),chain=True)
    gauge('Pending transaction fetches', "label='gauge|relay|fetch|pending'")
    gauge('Oldest pending transaction', "label='gauge|relay|fetch|oldest_age_ms'",'ms')
    rates('Transaction retries and terminal failures', "endsWith(name,'|fetch|retry') OR endsWith(name,'|fetch|terminal_failure')")
    row('Crank — queueing and CPU work')
    histogram('Crank queue wait and action processing', "latency_id='crank|queue_wait' OR startsWith(latency_id,'crank|apply|') OR latency_id IN ('crank_loop','state_publish')")
    rates('Crank throughput', "startsWith(name,'crank|actions') OR name='crank|batches'")
    gauge('Actions per crank batch', "label='gauge|crank|batch_actions'")
    row('Queues, durability and export')
    gauge('Queued batches', "startsWith(label,'gauge|queue|') AND endsWith(label,'|batches')")
    gauge('Oldest queued batch', "startsWith(label,'gauge|queue|') AND endsWith(label,'|oldest_age_ms')",'ms')
    gauge('Queued allocation estimate — excludes nested payloads', "startsWith(label,'gauge|queue|') AND endsWith(label,'|payload_bytes_estimate')",'bytes')
    histogram('Writer queue, encoding and database commit', "latency_id IN ('relay|persistence|queue_wait','analytics|writer|queue_wait','relay|persistence|encode','analytics|encode','relay|persistence|duckdb_transaction','relay|persistence|commit','analytics|writer|commit')",(.5,.90,.99))
    histogram('ClickHouse export per table', "startsWith(latency_id,'analytics|clickhouse|')",(.5,.90,.99))
    rates('Persisted rows and events per second', "name IN ('relay|persistence|events_committed','analytics|writer|rows_committed')")
    rates('ClickHouse exported rows per second', "startsWith(name,'analytics|exported_rows|')")
    rates('ClickHouse exported bytes per second', "startsWith(name,'analytics|exported_bytes|')")['fieldConfig']['defaults']['unit']='Bps'
    rates('Export failures', "startsWith(name,'analytics|clickhouse|') AND (endsWith(name,'|error') OR endsWith(name,'|timeout') OR endsWith(name,'|cancelled'))")
    gauge('Events per recovery commit', "label='gauge|relay|persistence|batch_events'")
    gauge('ClickHouse backlog bytes', "label='gauge|analytics|pending_bytes'",'bytes')
    panel('Free disk space', "SELECT sampled_at AS time,'free disk' AS stage,value FROM observer_monitor WHERE metric='disk_free_bytes' AND $__timeFilter(sampled_at) ORDER BY time",'bytes')
    panel('DuckDB and WAL growth', "SELECT sampled_at AS time,metric AS stage,value FROM observer_monitor WHERE endsWith(metric,'_growth_bytes_per_second') AND $__timeFilter(sampled_at) ORDER BY time",'Bps',description='Signed file-size delta per elapsed second. Negative values reflect truncation/compaction. Missing first samples are not zero.')
    row('End-to-end checkpoint observation age')
    histogram('Observation to published, durable and ClickHouse', "endsWith(latency_id,'|observation_to_publish') OR endsWith(latency_id,'|observation_to_durable') OR endsWith(latency_id,'|observation_to_clickhouse')",(.5,.90,.99),chain=True)
    row('Task liveness and runtime resources')
    panel('Producer and writer task liveness', """SELECT replaceOne(replaceOne(label,'gauge|task|',''),'|alive','') AS task,value AS alive,
dateDiff('second',last_sample_at,now()) AS sample_age_s,
multiIf(sample_age_s>60,'unknown',value=0,'stopped','running') AS status
FROM observer_current WHERE metric='engine_metric' AND startsWith(label,'gauge|task|') AND endsWith(label,'|alive') ORDER BY task""",table=True,description='Running is not proof of progress. Compare progress age below. Stopped includes cancellation and normal shutdown.')
    panel('Task progress age', """SELECT replaceOne(replaceOne(label,'gauge|task|',''),'|last_progress_unix_ms','') AS task,
(toUnixTimestamp64Milli(now64(3))-value)/1000 AS progress_age_s,
dateDiff('second',last_sample_at,now()) AS sample_age_s
FROM observer_current WHERE metric='engine_metric' AND startsWith(label,'gauge|task|') AND endsWith(label,'|last_progress_unix_ms') ORDER BY progress_age_s DESC""",table=True)
    histogram('Tokio scheduling delay', "latency_id='runtime|scheduler_delay'",(.5,.90,.99))
    rates('Data quality — no reorg monitoring', "startsWith(name,'relay|quality|')")
    row('Existing resources, API, export backlog and all-stage samples')
    for p in old:
        p['gridPos'].update(x=0,y=y,w=24)
        y += p['gridPos']['h']
        p['title']=p['title'].replace('Pipeline latency','Stage duration')
        if p['id']==12:
            p['title']='Newest stored records — not export delay'
            p['description']='Record age can increase when no events are produced. Exposure is disabled in tracking-only mode; unknown means runtime-mode telemetry is missing or stale. Use export backlog and export failures for delivery health.'
            p['targets'][0]['rawSql']="""WITH (SELECT argMax(value,sampled_at) FROM observer_monitor WHERE metric='tracking_only') AS tracking,
(SELECT max(sampled_at) FROM observer_monitor WHERE metric='tracking_only') AS mode_at
SELECT stream,latest_recorded_at,
if(stream='exposure' AND tracking=1 AND dateDiff('second',mode_at,now())<=60,NULL,f.age_seconds) AS age_seconds,
multiIf(stream!='exposure','record age only',dateDiff('second',mode_at,now())>60,'unknown',tracking=1,'disabled in tracking-only mode','enabled') AS status
FROM observer_export_freshness f"""
            p['fieldConfig']['defaults']={'decimals':1}
            p['fieldConfig']['overrides']=[dict(matcher=dict(id='byName',options='age_seconds'),properties=[dict(id='unit',value='s')])]
        panels.append(p)
    # Chain IDs are identifiers: preserve all digits without numeric abbreviations.
    chain_id_format = {'matcher': {'id': 'byRegexp', 'options': '(^|\\.)(chain_id|origin_chain_id|destination_chain_id|[Cc]hain)$'}, 'properties': [{'id': 'unit', 'value': 'string'}]}
    for p in panels:
        if p.get("type") == "table":
            overrides = p["fieldConfig"].setdefault("overrides", [])
            if chain_id_format not in overrides:
                overrides.append(chain_id_format)
    dashboard['panels']=panels
    dashboard['description']='Per-chain RPC percentiles, source and holding freshness, runtime-only queue timing, writer/export health, task liveness, and checkpoint observation-to-stage timings. Reorg monitoring excluded. Empty intervals mean unknown/no observations, never zero. All-stage table provides sample counts.'
    PATH.write_text(json.dumps(dashboard,indent=2)+'\n')
    return dashboard

if __name__=='__main__': build()
