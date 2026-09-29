"""Run with uv run --no-project scripts/test_relay_monitor.py."""
import unittest
from relay_monitor import balance_samples, histogram_deltas


class HistogramSamplesTest(unittest.TestCase):
    def test_baseline_deltas_restart_and_new_stage(self):
        def data(generation, buckets, extra=()):
            return dict(histogram_generation=generation,
                latency_histograms=[('commit', buckets), *extra])
        rows, previous = histogram_deltas(data('a', [(100, 10)]), None, 't0', 'monitor')
        self.assertEqual(rows, [])
        rows, previous = histogram_deltas(data('a', [(100, 13), (1000, 2)], [('rpc', [(10, 1)])]), previous, 't1', 'monitor')
        self.assertEqual(rows[0]['upper_us'], [100, 1000])
        self.assertEqual(rows[0]['counts'], [3, 2])
        self.assertEqual(rows[0]['samples'], 5)
        self.assertEqual(rows[0]['window_start'], 't0')
        self.assertEqual(rows[1]['samples'], 1)
        rows, previous = histogram_deltas(data('b', [(100, 1)]), previous, 't2', 'monitor')
        self.assertEqual(rows, [])
        rows, _ = histogram_deltas(data('b', [(100, 2)]), previous, 't3', 'monitor')
        self.assertEqual(rows[0]['counts'], [1])

    def test_absent_endpoint_and_unchanged_histogram_do_not_duplicate_samples(self):
        data = dict(histogram_generation='a', latency_histograms=[('commit', [(100, 10)])])
        _, previous = histogram_deltas(data, None, 't0', 'm')
        rows, retained = histogram_deltas({}, previous, 't1', 'm')
        self.assertEqual(retained, previous)
        self.assertEqual(rows, [])
        rows, _ = histogram_deltas(data, previous, 't2', 'm')
        self.assertEqual(rows, [])


class BalanceSamplesTest(unittest.TestCase):
    def setUp(self):
        self.wallets = ['0x' + 'a' * 40, '0x' + 'b' * 40]
        self.token = dict(id='eth', symbol='ETH', address='0x' + '0' * 40)
        self.inventory = dict(chains=[dict(id=1, name='Ethereum', vmType='evm',
            currency=self.token, solverCurrencies=[self.token])])
        self.config = dict(relay=dict(chains={'ethereum': dict(chain_id=1,
            wallets=self.wallets, block_time='12000ms')}))
        self.at = '2026-09-22 12:00:00.000'

    def checkpoint(self, index, balance, observed='2026-09-22T11:59:59Z'):
        return dict(key=f'1:native|{self.wallets[index]}', balance=balance,
                    observed_at=observed, at=dict(pinned=True))

    def samples(self, values):
        return balance_samples(values, self.config, self.inventory, self.at, 'test')

    def test_exact_sum_deduplicates_wallets_and_native_metadata(self):
        first = self.checkpoint(0, '0.1234567890123456789012345678')
        rows = self.samples([first, first, self.checkpoint(1, '1.0000000000000000000000000001')])
        self.assertEqual(len(rows), 1)
        self.assertEqual(rows[0]['balance'], '1.1234567890123456789012345679')
        self.assertTrue(rows[0]['complete'])
        self.assertTrue(rows[0]['fresh'])

    def test_missing_wallet_is_not_a_partial_total_or_zero(self):
        row = self.samples([self.checkpoint(0, '12')])[0]
        self.assertIsNone(row['balance'])
        self.assertFalse(row['complete'])
        self.assertEqual(row['observed_wallets'], 1)

    def test_zero_balance_and_stale_balance_are_distinct(self):
        row = self.samples([self.checkpoint(0, '0'), self.checkpoint(1, '0', '2026-09-22T11:00:00Z')])[0]
        self.assertEqual(row['balance'], '0')
        self.assertTrue(row['complete'])
        self.assertFalse(row['fresh'])




class OperationalSamplesTest(unittest.TestCase):
    def test_counter_rates_use_elapsed_interval_and_reset_baseline(self):
        from relay_monitor import counter_deltas
        data = dict(histogram_generation='a', counters={'rpc|ok': 100, 'gauge|depth': 9})
        rows, baseline = counter_deltas(data, None, '2026-09-22 10:00:00', 'm')
        self.assertEqual(rows, [])
        data['counters']['rpc|ok'] = 130
        rows, baseline = counter_deltas(data, baseline, '2026-09-22 10:00:30', 'm')
        self.assertEqual(len(rows), 1)
        self.assertEqual(rows[0]['delta']/rows[0]['interval_seconds'], 1)
        data['histogram_generation'] = 'b'
        rows, _ = counter_deltas(data, baseline, '2026-09-22 10:00:40', 'm')
        self.assertEqual(rows, [])

    def test_missing_and_stale_wallets_remain_explicit(self):
        from relay_monitor import holding_samples
        balances = [dict(chain_id=1,chain_name='Ethereum',token_id='eth',asset='1:native')]
        config = dict(relay=dict(chains={'eth':dict(chain_id=1,wallets=['0xA','0xB'],block_time='12s')}))
        cps = [dict(key='1:native|0xa',observed_at='2026-09-22T10:00:00Z',at=dict(pinned=True))]
        rows = holding_samples(cps,balances,config,'2026-09-22 10:01:00','m')
        self.assertTrue(rows[0]['present'])
        self.assertFalse(rows[0]['fresh'])
        self.assertFalse(rows[1]['present'])
        self.assertIsNone(rows[1]['observed_at'])

if __name__ == '__main__': unittest.main()
