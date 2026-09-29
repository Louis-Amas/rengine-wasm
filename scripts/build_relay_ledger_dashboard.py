#!/usr/bin/env -S uv run --no-project
"""Generate the provisioned, read-only Relay ledger and orders dashboard."""
import json
from pathlib import Path

PATH = Path(__file__).resolve().parents[1] / 'deploy/grafana/dashboards/relay-observer/ledger.json'
DS = dict(type='grafana-clickhouse-datasource', uid='relay-observer')
END = 'recorded_at <= fromUnixTimestamp64Milli(${__to})'
CHAIN = "('-1' IN (${chain:sqlstring}) OR toString(chain_id) IN (${chain:sqlstring}))"
REQUEST = "(${request:sqlstring}='' OR request_id=${request:sqlstring})"
ORDER_CHAIN = "('-1' IN (${chain:sqlstring}) OR toString(origin_chain_id) IN (${chain:sqlstring}) OR toString(destination_chain_id) IN (${chain:sqlstring}))"
EXEC_REQUEST = "(${request:sqlstring}='' OR has(order_refs,${request:sqlstring}))"
NAMES = 'names AS (SELECT chain_id,anyLast(chain_name) AS chain_name FROM observer_balance_snapshot GROUP BY chain_id)'
ORDERS = f"""orders AS (
SELECT request_id,first_export,last_export,t.1 AS status,t.2 AS origin_chain_id,
t.3 AS destination_chain_id,t.4 AS legs,t.5 AS fail_reason,t.6 AS source_updated_at
FROM (SELECT request_id,min(recorded_at) AS first_export,max(recorded_at) AS last_export,
argMax(tuple(status,origin_chain_id,destination_chain_id,legs,fail_reason,source_updated_at),recorded_at) AS t
FROM relay_order WHERE {END} GROUP BY request_id)),
o AS (SELECT * FROM orders WHERE {REQUEST} AND {ORDER_CHAIN}
AND (${{request:sqlstring}}!='' OR $__timeFilter(last_export)))"""
EXECUTIONS = f"""executions AS (
SELECT chain_id,tx_id,first_export,last_export,t.1 AS status,t.2 AS finality,t.3 AS block,
t.4 AS order_refs,t.5 AS gaps,t.6 AS fee_asset,t.7 AS fee_amount,t.8 AS roles
FROM (SELECT chain_id,tx_id,min(recorded_at) AS first_export,max(recorded_at) AS last_export,
argMax(tuple(status,finality,block,order_refs,gaps,fee_asset,fee_amount,roles),recorded_at) AS t
FROM relay_execution WHERE {END} GROUP BY chain_id,tx_id)),
e AS (SELECT * FROM executions WHERE {CHAIN} AND {EXEC_REQUEST}
AND (${{request:sqlstring}}!='' OR $__timeFilter(last_export)))"""
MOVEMENTS = f"""movement_versions AS (
SELECT chain_id,tx_id,position,wallet,first_export,last_export,t.1 AS asset,t.2 AS delta,
t.3 AS kind,t.4 AS counterparty,t.5 AS block,t.6 AS pre_baseline
FROM (SELECT chain_id,tx_id,position,wallet,min(recorded_at) AS first_export,max(recorded_at) AS last_export,
argMax(tuple(asset,delta,kind,counterparty,block,pre_baseline),recorded_at) AS t
FROM relay_movement WHERE {END} GROUP BY chain_id,tx_id,position,wallet)),
invalidations AS (SELECT chain_id,tx_id,max(recorded_at) AS invalidated_at FROM relay_invalidation
WHERE {END} AND kind='movements_invalidated' GROUP BY chain_id,tx_id),
m AS (SELECT mv.* FROM movement_versions mv LEFT JOIN invalidations i USING (chain_id,tx_id)
WHERE mv.last_export>i.invalidated_at AND {CHAIN}
AND (${{wallet:sqlstring}}='' OR wallet=${{wallet:sqlstring}})
AND (${{asset:sqlstring}}='' OR asset=${{asset:sqlstring}})
AND (${{request:sqlstring}}='' OR (chain_id,tx_id) IN (SELECT chain_id,tx_id FROM executions WHERE {EXEC_REQUEST}))
AND (${{request:sqlstring}}!='' OR $__timeFilter(first_export)))"""
BASE = 'WITH '+','.join([NAMES,ORDERS,EXECUTIONS,MOVEMENTS])+'\n'
PANELS = []
Y=0

def row(title):
    global Y
    PANELS.append(dict(id=len(PANELS)+1,type='row',title=title,collapsed=False,panels=[],gridPos=dict(x=0,y=Y,w=24,h=1)))
    Y+=1

def panel(title,sql,kind='table',description='',w=24,x=0,h=8,advance=True,unit='short'):
    global Y
    defaults=dict(unit=unit,decimals=0,color=dict(mode='palette-classic'))
    options=dict(showHeader=True,cellHeight='sm',footer=dict(show=False))
    if kind=='timeseries':
        defaults['custom']=dict(drawStyle='bars',lineWidth=1,fillOpacity=25,spanNulls=False,stacking=dict(mode='none',group='A'))
        options=dict(legend=dict(displayMode='table',placement='bottom',calcs=['sum']),tooltip=dict(mode='multi',sort='desc'))
    if kind=='stat':
        options=dict(reduceOptions=dict(calcs=['lastNotNull'],fields='',values=False),orientation='auto',textMode='auto',colorMode='value',graphMode='none',justifyMode='auto')
    p=dict(id=len(PANELS)+1,title=title,type=kind,description=description,datasource=DS,
      gridPos=dict(x=x,y=Y,w=w,h=h),targets=[dict(refId='A',datasource=DS,editorType='sql',format=0 if kind=='timeseries' else 1,queryType='timeseries' if kind=='timeseries' else 'table',rawSql=BASE+sql)],
      fieldConfig=dict(defaults=defaults,overrides=[]),options=options)
    PANELS.append(p)
    if advance:Y+=h
    return p

def link_orders(p):
    p['fieldConfig']['overrides'].append(dict(matcher=dict(id='byName',options='request_id'),properties=[dict(id='links',value=[dict(title='Inspect this order',url='/d/relay-ledger?${__url_time_range}&var-chain=-1&var-request=${__value.raw}&var-wallet=&var-asset=',targetBlank=False),dict(title='Observer order JSON',url='http://localhost:5190/relay/orders/${__value.raw}',targetBlank=True)])]))

def status_colors(p):
    p['fieldConfig']['overrides'].append(dict(matcher=dict(id='byName',options='status'),properties=[dict(id='mappings',value=[dict(type='value',options={k:dict(text='refunded (fallback)' if k=='fallback' else k,color=c,index=i) for i,(k,c) in enumerate([('success','green'),('pending','yellow'),('received','blue'),('failure','red'),('failed','red'),('fallback','orange')])})]),dict(id='custom.cellOptions',value=dict(type='color-text'))]))

def build():
    global Y
    PANELS.append(dict(id=1,type='text',title='Follow an order → its transactions → wallet movements',gridPos=dict(x=0,y=Y,w=24,h=4),options=dict(mode='markdown',content='**Click an order ID to investigate**, or paste one in **Request**. Choose chains; Wallet and Asset narrow movement tables only. Clear Request to return to the overview.\n\nOrders/transactions show their latest exported state at the range end, limited to identities updated in the range. Movement totals include identities first observed in the range, counted once, with later invalidations applied. Selecting a request shows its available history up to the range end. Times are observer/export times unless labelled otherwise.\n\n**Tracking only:** this view shows observed evidence, not a reconciled balance or P&L. Internal EVM traces and balance reconciliation are disabled. Token amounts remain separate by chain and asset; positive = into a tracked wallet, negative = out.')))
    Y+=4
    row('At a glance')
    panel('Orders updated','SELECT count() AS orders FROM o','stat',w=6,x=0,h=4,advance=False)
    panel('Successful orders',"SELECT countIf(status='success') AS successful FROM o",'stat',w=6,x=6,h=4,advance=False)
    panel('Pending / received',"SELECT countIf(status IN ('pending','received')) AS pending FROM o",'stat',w=6,x=12,h=4,advance=False)
    panel('Refunded / failed',"SELECT countIf(status='fallback') AS refunded,countIf(status IN ('failure','failed')) AS failed FROM o",'stat',description='Fallback is the source status for the refund outcome; it is separate from failure.',w=6,x=18,h=4)
    status_colors(panel('Order status','SELECT status,count() AS orders FROM o GROUP BY status ORDER BY orders DESC',w=8,x=0,advance=False))
    panel('Transaction evidence','SELECT status,finality,count() AS transactions,countIf(notEmpty(gaps)) AS with_evidence_gaps FROM e GROUP BY status,finality ORDER BY transactions DESC',w=8,x=8,advance=False)
    panel('Data arriving in ClickHouse',"""SELECT source,max(at) AS latest_export,dateDiff('second',max(at),now64(3)) AS export_age_s FROM (
SELECT 'orders' AS source,max(recorded_at) AS at FROM relay_order UNION ALL
SELECT 'executions',max(recorded_at) FROM relay_execution UNION ALL
SELECT 'movements',max(recorded_at) FROM relay_movement UNION ALL
SELECT 'checkpoints',max(recorded_at) FROM relay_checkpoint) GROUP BY source""",description='Global export age, independent of filters. A quiet table can be older without an exporter failure; compare Performance & health.',w=8,x=16)
    row('Order flow')
    panel('First observed orders — latest status',"SELECT $__timeInterval(first_export) AS time,status,count() AS orders FROM o WHERE $__timeFilter(first_export) GROUP BY time,status ORDER BY time",'timeseries',description='Each request counted once at its first local export; status is the latest at the selected range end. This is not a historical status-transition chart.',w=12,x=0,advance=False)
    panel('Routes',"""SELECT if(empty(a.chain_name),toString(o.origin_chain_id),a.chain_name) AS origin,
if(empty(b.chain_name),toString(o.destination_chain_id),b.chain_name) AS destination,
count() AS orders,countIf(status='success') AS successful,countIf(status IN ('pending','received')) AS pending,
countIf(status IN ('failure','failed','fallback')) AS attention
FROM o LEFT JOIN names a ON o.origin_chain_id=a.chain_id LEFT JOIN names b ON o.destination_chain_id=b.chain_id
GROUP BY origin,destination ORDER BY orders DESC LIMIT 50""",w=12,x=12)
    p=panel('Recent orders — click request ID',"SELECT last_export,request_id,status,origin_chain_id,destination_chain_id,legs,source_updated_at,fail_reason FROM o ORDER BY last_export DESC LIMIT 100",description='Latest version per request. Click a request ID to filter transaction and ledger panels below.');link_orders(p);status_colors(p)
    p=panel('Pending, failed and refunded orders',"SELECT request_id,status,dateDiff('second',source_updated_at,now64(3)) AS source_update_age_s,origin_chain_id,destination_chain_id,legs,fail_reason FROM o WHERE status!='success' ORDER BY source_update_age_s DESC LIMIT 100",description='Source update age is not end-to-end order latency. Fallback means a refund outcome; pending/received are in-progress source states.');link_orders(p);status_colors(p)
    row('Order investigation')
    p=panel('Order status history',f"SELECT DISTINCT recorded_at,request_id,status,legs,source_updated_at,fail_reason FROM relay_order WHERE {END} AND ${{request:sqlstring}}!='' AND request_id=${{request:sqlstring}} ORDER BY recorded_at DESC LIMIT 200",description='Select a request to see its exported changes. Blank until a request is selected.');status_colors(p)
    p=panel('Latest order legs → transaction evidence',"""SELECT l.request_id,l.leg_index,l.role,l.chain_id,l.tx_id,l.status AS leg_status,
if(ex.tx_id='','not fetched',ex.status) AS execution_status,ex.finality,ex.gaps
FROM relay_order_leg l INNER JOIN o ON l.request_id=o.request_id AND l.recorded_at=o.last_export
LEFT JOIN executions ex ON l.chain_id=ex.chain_id AND l.tx_id=ex.tx_id
WHERE ('-1' IN (${chain:sqlstring}) OR toString(l.chain_id) IN (${chain:sqlstring}))
GROUP BY l.request_id,l.leg_index,l.role,l.chain_id,l.tx_id,l.status,ex.tx_id,ex.status,ex.finality,ex.gaps
ORDER BY l.request_id,l.leg_index LIMIT 200""",description='Legs come from the exact latest order emission, preventing removed legs from surviving. Missing transaction evidence may be pending fetch/export.');link_orders(p)
    panel('Transaction receipts and evidence gaps',"SELECT last_export,chain_id,tx_id,status,finality,block,order_refs,roles,gaps,fee_asset,fee_amount FROM e ORDER BY last_export DESC LIMIT 150",description='One latest execution per chain/transaction. Fee amounts are exact token units; fees may already appear in the movement ledger.')
    row('Observed wallet ledger')
    panel('New movement identities by kind',"SELECT $__timeInterval(first_export) AS time,kind,count() AS movements FROM m WHERE $__timeFilter(first_export) GROUP BY time,kind ORDER BY time",'timeseries',description='Counted once per chain/transaction/source-position/wallet, with invalidated movements removed. Observation time, not chain block time.')
    panel('Token inflows / outflows / net — exact units',"""SELECT m.chain_id,if(empty(n.chain_name),toString(m.chain_id),n.chain_name) AS chain,m.asset,
count() AS movements,uniqExact(wallet) AS wallets,
toString(sumIf(toDecimal256(delta,28),toDecimal256(delta,28)>0)) AS inflow,
toString(-sumIf(toDecimal256(delta,28),toDecimal256(delta,28)<0)) AS outflow,
toString(sum(toDecimal256(delta,28))) AS net
FROM m LEFT JOIN names n ON m.chain_id=n.chain_id GROUP BY m.chain_id,chain,m.asset ORDER BY movements DESC LIMIT 150""",description='Never sums different assets or chains. Includes fee/wrap movements. Transfers between tracked wallets contribute both an inflow and an outflow; net can cancel. This is observed flow, not profit.')
    p=panel('Wallet ledger — token amounts',"SELECT first_export,last_export,chain_id,wallet,asset,if(position(delta,'.')>0,trimRight(trimRight(delta,'0'),'.'),delta) AS amount,kind,counterparty,block,tx_id,position,pre_baseline FROM m ORDER BY first_export DESC LIMIT 200",description='Signed whole-token decimal amounts: positive enters the wallet, negative leaves it. Trailing fractional zeros are removed; small amounts retain their digits. These are movements, not wallet balances. Wallet/Asset filters apply here and to movement aggregates.')
    p['fieldConfig']['overrides'].append(dict(matcher=dict(id='byName',options='amount'),properties=[dict(id='unit',value='string')]))
    row('Evidence and source health')
    panel('Completed PostgreSQL snapshot duration',"SELECT $__timeInterval(sampled_at) AS time,'snapshot' AS stage,max(arrayMax(upper_us))/1000000 AS seconds FROM observer_latency_histogram FINAL WHERE $__timeFilter(sampled_at) AND latency_id='relay|postgres|snapshot' GROUP BY time ORDER BY time",'timeseries',description='Duration of each completed incremental read, histogram upper bound. Receipt discovery follows the durable handoff. Gaps mean no poll completed in that interval.',unit='s',w=12,x=0,advance=False)
    panel('Orders read per incremental poll',"SELECT $__timeInterval(sampled_at) AS time,'orders rescanned' AS stage,argMax(value,sampled_at) AS orders FROM observer_monitor FINAL WHERE $__timeFilter(sampled_at) AND metric='engine_metric' AND label='gauge|relay|postgres|snapshot_orders' GROUP BY time ORDER BY time",'timeseries',description='Bounded recent changes plus one rotating historical page. This count no longer represents the accumulated order history.',w=12,x=12)

    panel('Unresolved evidence gaps',f"""SELECT gap_key,t.1 AS scope_kind,t.2 AS scope,t.3 AS kind,t.4 AS detail,t.5 AS first_seen,t.6 AS last_seen,t.7 AS occurrences
FROM (SELECT gap_key,max(recorded_at) AS last_export,argMax(tuple(scope_kind,scope,kind,detail,first_seen,last_seen,occurrences),recorded_at) AS t
FROM relay_coverage WHERE {END} GROUP BY gap_key) g
LEFT JOIN (SELECT gap_key,max(recorded_at) AS resolved_at FROM relay_invalidation WHERE {END} AND kind='coverage_resolved' GROUP BY gap_key) r USING gap_key
WHERE g.last_export>r.resolved_at ORDER BY last_seen DESC LIMIT 100""",description='Global unresolved coverage gaps, independent of filters. Resolved gaps are excluded. No balance reconciliation is performed in tracking-only mode.')
    panel('Order source & persistence milestones',"""SELECT name,argMax(updated_at,recorded_at) AS last_update,dateDiff('second',last_update,now64(3)) AS age_s,
argMax(value,recorded_at) AS value FROM relay_cursor
WHERE name IN ('relay:persistence','relay:source:health')
GROUP BY name ORDER BY name""",description='Global durable cursor state. Empty source rows mean that cursor name is not emitted; use the live health table below.')
    panel('Live observer health',"SELECT metric,label,value,sample_age_seconds FROM observer_current WHERE metric IN ('orders','executions','movements','checkpoints','coverage_gaps','order_source_healthy','tracking_only','api_up') ORDER BY metric,label",description='Global live monitor samples, independent of filters. Sample age distinguishes stale monitoring from an actual zero.')
    # Chain IDs are identifiers: preserve all digits without numeric abbreviations.
    chain_id_format = {'matcher': {'id': 'byRegexp', 'options': '(^|\\.)(chain_id|origin_chain_id|destination_chain_id|[Cc]hain)$'}, 'properties': [{'id': 'unit', 'value': 'string'}]}
    for p in PANELS:
        if p.get("type") == "table":
            overrides = p["fieldConfig"].setdefault("overrides", [])
            if chain_id_format not in overrides:
                overrides.append(chain_id_format)
    d=dict(uid='relay-ledger',title='Relay · Ledger & orders',schemaVersion=39,version=1,editable=True,tags=['relay','production-observer','ledger','orders'],timezone='browser',refresh='10s',time=dict(**{'from':'now-30m','to':'now'}),panels=PANELS,
      links=[dict(title='Performance & health',type='link',url='/d/relay-performance',keepTime=True),dict(title='Balances',type='link',url='/d/relay-balances',keepTime=True)],
      templating=dict(list=[dict(name='chain',label='Chain',type='query',datasource=DS,query=dict(rawSql="SELECT anyLast(chain_name) AS __text,toString(chain_id) AS __value FROM observer_balance_snapshot GROUP BY chain_id ORDER BY __text",refId='chains'),refresh=1,multi=True,includeAll=True,allValue='-1',current=dict(text=['All'],value=['$__all']),options=[])] + [dict(name=n,label=l,type='textbox',query='',current=dict(text='',value=''),options=[]) for n,l in [('request','Request'),('wallet','Wallet'),('asset','Asset')]]))
    PATH.write_text(json.dumps(d,indent=2)+'\n')
    print(f'{PATH}: {len(PANELS)} panels')

if __name__=='__main__':build()
