use crate::{
    exchange::Exchange,
    live_replay::{LiveBookEvent, LiveBookFeed},
    types::{BookLevel, Market, MarketType, Side},
};
use rust_decimal::Decimal;
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{mpsc, RwLock},
    task::JoinHandle,
};

#[derive(Debug, Clone, Copy)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    pub const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    pub const fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub fn next_f64(&mut self) -> f64 {
        let bits = self.next_u64() >> 11;
        (bits as f64) * (1.0 / ((1u64 << 53) as f64))
    }

    pub fn next_signed_unit(&mut self) -> f64 {
        self.next_f64() * 2.0 - 1.0
    }

    pub fn next_range_u64(&mut self, bound: u64) -> u64 {
        if bound <= 1 {
            return 0;
        }
        self.next_u64() % bound
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyntheticRegime {
    Normal,
    TrendingUp,
    TrendingDown,
    Volatile,
    FlashCrash,
    LiquidityGap,
    MeanReverting,
}

#[derive(Debug, Clone)]
pub struct SyntheticMarketConfig {
    pub market: Market,
    pub initial_price: Decimal,
    pub tick_size: Decimal,
    pub lot_size: Decimal,
    pub base_spread_bps: u32,
    pub levels_per_side: usize,
    pub volatility_bps: u32,
    pub funding_rate_bps: i32,
}

impl SyntheticMarketConfig {
    pub fn default_perps() -> Vec<Self> {
        vec![
            Self {
                market: Market {
                    base: "btc".into(),
                    quote: "usdc".into(),
                    market_type: MarketType::Perp,
                },
                initial_price: Decimal::from(65_000),
                tick_size: Decimal::new(1, 0),
                lot_size: Decimal::new(1, 3),
                base_spread_bps: 3,
                levels_per_side: 8,
                volatility_bps: 18,
                funding_rate_bps: 1,
            },
            Self {
                market: Market {
                    base: "eth".into(),
                    quote: "usdc".into(),
                    market_type: MarketType::Perp,
                },
                initial_price: Decimal::from(3_500),
                tick_size: Decimal::new(1, 1),
                lot_size: Decimal::new(1, 2),
                base_spread_bps: 4,
                levels_per_side: 8,
                volatility_bps: 22,
                funding_rate_bps: 1,
            },
            Self {
                market: Market {
                    base: "sol".into(),
                    quote: "usdc".into(),
                    market_type: MarketType::Perp,
                },
                initial_price: Decimal::from(150),
                tick_size: Decimal::new(1, 2),
                lot_size: Decimal::new(1, 1),
                base_spread_bps: 6,
                levels_per_side: 8,
                volatility_bps: 30,
                funding_rate_bps: 2,
            },
        ]
    }
}

#[derive(Debug, Clone)]
pub struct SyntheticTick {
    pub market: Market,
    pub mid_price: Decimal,
    pub regime: SyntheticRegime,
    pub events: Vec<LiveBookEvent>,
}

struct MarketSimState {
    config: SyntheticMarketConfig,
    anchor_price: Decimal,
    mid_price: Decimal,
    regime: SyntheticRegime,
    ticks_in_regime: u64,
    regime_duration: u64,
    next_trade_id: u64,
    sim_time_ms: u64,
}

pub struct SyntheticMarketGenerator {
    rng: SplitMix64,
    markets: Vec<MarketSimState>,
    step_ms: u64,
    tick_count: u64,
}

impl SyntheticMarketGenerator {
    pub fn new(seed: u64, configs: Vec<SyntheticMarketConfig>, step_ms: u64) -> Self {
        let mut rng = SplitMix64::new(seed);
        let base_time_ms = 1_700_000_000_000u64.saturating_add(seed.wrapping_mul(10_000));
        let markets = configs
            .into_iter()
            .enumerate()
            .map(|(idx, config)| {
                let dur = 12 + rng.next_range_u64(25);
                let anchor_price = config.initial_price;
                let mid_price = config.initial_price;
                MarketSimState {
                    config,
                    anchor_price,
                    mid_price,
                    regime: SyntheticRegime::Normal,
                    ticks_in_regime: 0,
                    regime_duration: dur,
                    next_trade_id: 1_000_000u64
                        .saturating_add((idx as u64 + 1).saturating_mul(100_000)),
                    sim_time_ms: base_time_ms,
                }
            })
            .collect();
        Self {
            rng,
            markets,
            step_ms: step_ms.max(1),
            tick_count: 0,
        }
    }

    pub fn set_regime_all(&mut self, regime: SyntheticRegime, duration: u64) {
        for m in &mut self.markets {
            m.regime = regime;
            m.ticks_in_regime = 0;
            m.regime_duration = duration.max(1);
        }
    }

    pub fn current_mid(&self, market: &Market) -> Option<Decimal> {
        self.markets
            .iter()
            .find(|m| &m.config.market == market)
            .map(|m| m.mid_price)
    }

    pub fn step(&mut self) -> Vec<SyntheticTick> {
        self.tick_count += 1;
        let mut out = Vec::with_capacity(self.markets.len());

        for idx in 0..self.markets.len() {
            let tick = self.step_market(idx);
            out.push(tick);
        }
        out
    }

    fn pick_next_regime(&mut self) -> (SyntheticRegime, u64) {
        let roll = self.rng.next_range_u64(100);
        let regime = match roll {
            0..=34 => SyntheticRegime::Normal,
            35..=52 => SyntheticRegime::TrendingUp,
            53..=69 => SyntheticRegime::TrendingDown,
            70..=81 => SyntheticRegime::MeanReverting,
            82..=91 => SyntheticRegime::Volatile,
            92..=96 => SyntheticRegime::LiquidityGap,
            _ => SyntheticRegime::FlashCrash,
        };
        let duration = match regime {
            SyntheticRegime::FlashCrash => 3 + self.rng.next_range_u64(4),
            SyntheticRegime::LiquidityGap => 4 + self.rng.next_range_u64(6),
            _ => 10 + self.rng.next_range_u64(25),
        };
        (regime, duration)
    }

    fn step_market(&mut self, idx: usize) -> SyntheticTick {
        let should_rotate = {
            let m = &mut self.markets[idx];
            m.ticks_in_regime += 1;
            m.sim_time_ms = m.sim_time_ms.saturating_add(self.step_ms);
            m.ticks_in_regime >= m.regime_duration
        };
        if should_rotate {
            let (next_regime, dur) = self.pick_next_regime();
            let m = &mut self.markets[idx];
            m.regime = next_regime;
            m.ticks_in_regime = 0;
            m.regime_duration = dur;
        }

        let u1 = self.rng.next_signed_unit();
        let u2 = self.rng.next_signed_unit();
        let approx_normal = (u1 + u2) * 0.5;
        let depth_jitter = 0.6 + self.rng.next_f64() * 0.8;
        let trade_roll = self.rng.next_f64();
        let trade_size_mult = 1 + self.rng.next_range_u64(8);

        let m = &mut self.markets[idx];
        let vol = f64::from(m.config.volatility_bps) / 10_000.0;
        let (drift, vol_mult, spread_mult, depth_mult) = match m.regime {
            SyntheticRegime::Normal => (0.0, 1.0, 1.0, 1.0),
            SyntheticRegime::TrendingUp => (vol * 0.65, 1.1, 1.1, 0.9),
            SyntheticRegime::TrendingDown => (-vol * 0.65, 1.1, 1.1, 0.9),
            SyntheticRegime::Volatile => (0.0, 2.4, 2.0, 0.55),
            SyntheticRegime::FlashCrash => (-vol * 3.5, 2.8, 3.5, 0.25),
            SyntheticRegime::LiquidityGap => (0.0, 1.4, 5.0, 0.15),
            SyntheticRegime::MeanReverting => {
                let ratio = decimal_to_f64(m.anchor_price) / decimal_to_f64(m.mid_price).max(1e-9);
                ((ratio - 1.0) * 0.25, 0.9, 1.0, 1.1)
            }
        };

        let ret = (drift + approx_normal * vol * vol_mult).clamp(-0.08, 0.08);
        let raw_mid = (decimal_to_f64(m.mid_price) * (1.0 + ret)).max(decimal_to_f64(m.config.tick_size) * 10.0);
        let mid = quantize_price(raw_mid, m.config.tick_size);
        m.mid_price = mid;

        let spread_bps = (f64::from(m.config.base_spread_bps) * spread_mult).max(1.0);
        let half_spread = quantize_price(
            (decimal_to_f64(mid) * (spread_bps / 20_000.0)).max(decimal_to_f64(m.config.tick_size)),
            m.config.tick_size,
        );
        let best_bid = (mid - half_spread).max(m.config.tick_size);
        let best_ask = (mid + half_spread).max(best_bid + m.config.tick_size);

        let levels = m.config.levels_per_side.max(1);
        let mut bids = Vec::with_capacity(levels);
        let mut asks = Vec::with_capacity(levels);
        let step_px = half_spread.max(m.config.tick_size);

        for level_idx in 0..levels {
            let offset = step_px * Decimal::from(level_idx as u64);
            let bid_px = best_bid - offset;
            let ask_px = best_ask + offset;
            let base_qty_units = ((level_idx as u64 + 2) as f64 * 12.0 * depth_mult * depth_jitter)
                .round()
                .max(1.0) as u64;
            let size = m.config.lot_size * Decimal::from(base_qty_units);
            if bid_px > Decimal::ZERO {
                bids.push(BookLevel {
                    price: bid_px,
                    size,
                });
            }
            asks.push(BookLevel {
                price: ask_px,
                size,
            });
        }

        let mut events = Vec::with_capacity(3);
        events.push(LiveBookEvent::Snapshot { bids, asks });

        if m.config.market.market_type == MarketType::Perp && self.tick_count % 5 == 1 {
            let regime_bias = match m.regime {
                SyntheticRegime::TrendingUp => 2,
                SyntheticRegime::TrendingDown | SyntheticRegime::FlashCrash => -2,
                _ => 0,
            };
            let rate = Decimal::new(i64::from(m.config.funding_rate_bps + regime_bias), 4);
            events.push(LiveBookEvent::FundingRate { rate });
        }

        if trade_roll < 0.75 {
            let side = if ret >= 0.0 { Side::Buy } else { Side::Sell };
            let px = if side == Side::Buy { best_ask } else { best_bid };
            let sz = m.config.lot_size * Decimal::from(trade_size_mult);
            let tid = m.next_trade_id;
            m.next_trade_id += 1;
            events.push(LiveBookEvent::Trade {
                side,
                price: px,
                size: sz,
                time_ms: m.sim_time_ms,
                trade_id: tid,
            });
        }

        SyntheticTick {
            market: m.config.market.clone(),
            mid_price: mid,
            regime: m.regime,
            events,
        }
    }
}

pub fn apply_synthetic_tick(exchange: &mut Exchange, tick: &SyntheticTick) -> anyhow::Result<()> {
    for event in &tick.events {
        match event {
            LiveBookEvent::Snapshot { bids, asks } => {
                exchange.resync_live_market(&tick.market, bids, asks)?;
            }
            LiveBookEvent::Depth { side, price, size } => {
                exchange.replay_depth(&tick.market, *side, *price, *size)?;
            }
            LiveBookEvent::FundingRate { rate } => {
                if tick.market.market_type == MarketType::Perp {
                    exchange.set_funding(tick.market.clone(), *rate)?;
                }
            }
            LiveBookEvent::Trade {
                side,
                price,
                size,
                time_ms,
                trade_id,
            } => {
                let ts = chrono::DateTime::from_timestamp_millis(*time_ms as i64)
                    .unwrap_or_else(chrono::Utc::now);
                exchange.publish_public_trade(&tick.market, *side, *price, *size, ts, *trade_id);
            }
        }
    }
    Ok(())
}

pub fn build_synthetic_feeds(
    seed: u64,
    configs: Vec<SyntheticMarketConfig>,
    tick_interval: Duration,
) -> (Vec<LiveBookFeed>, JoinHandle<anyhow::Result<()>>) {
    let mut senders = Vec::with_capacity(configs.len());
    let mut feeds = Vec::with_capacity(configs.len());
    for cfg in &configs {
        let (tx, rx) = mpsc::unbounded_channel();
        feeds.push(LiveBookFeed::new(cfg.market.clone(), rx));
        senders.push(tx);
    }

    let step_ms = tick_interval.as_millis().max(1) as u64;
    let mut generator = SyntheticMarketGenerator::new(seed, configs, step_ms);
    let initial = generator.step();
    for (tx, tick) in senders.iter().zip(initial.into_iter()) {
        for ev in tick.events {
            let _ = tx.send(ev);
        }
    }

    let handle = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(tick_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticker.tick().await;
        loop {
            ticker.tick().await;
            let ticks = generator.step();
            let mut any_open = false;
            for (tx, tick) in senders.iter().zip(ticks.into_iter()) {
                for ev in tick.events {
                    if tx.send(ev).is_ok() {
                        any_open = true;
                    }
                }
            }
            if !any_open {
                break;
            }
        }
        Ok(())
    });

    (feeds, handle)
}

pub async fn drive_synthetic_steps(
    exchange: &Arc<RwLock<Exchange>>,
    generator: &mut SyntheticMarketGenerator,
    steps: usize,
) -> anyhow::Result<Vec<SyntheticTick>> {
    let mut last = Vec::new();
    for _ in 0..steps {
        let ticks = generator.step();
        {
            let mut ex = exchange.write().await;
            for tick in &ticks {
                apply_synthetic_tick(&mut ex, tick)?;
            }
        }
        last = ticks;
    }
    Ok(last)
}

fn decimal_to_f64(d: Decimal) -> f64 {
    d.to_string().parse::<f64>().unwrap_or(0.0)
}

fn quantize_price(value: f64, tick: Decimal) -> Decimal {
    let tick_f = decimal_to_f64(tick);
    if tick_f <= 0.0 {
        return Decimal::from(1);
    }
    let steps = (value / tick_f).round().max(1.0) as i64;
    (tick * Decimal::from(steps)).normalize()
}
