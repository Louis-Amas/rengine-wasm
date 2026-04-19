//! Concrete `Account`/`Instrument`/`BookKey` values the tests share.
//!
//! Strategy tests use the `hyperliquid` / `eth-usdc` pair (because strategies
//! hard-code that venue), adapter-level tests use the `mock` venue.

use mock_exchange::types::{Market as MockMarket, MarketType as MockMarketType};
use rengine_types::{
    Account, AccountId, BookKey, Instrument, InstrumentDetails, MarketType, Symbol, Venue,
    VenueBookKey,
};

// ---------- hyperliquid / eth-usdc (strategy tests) ----------

pub const HL_VENUE: &str = "hyperliquid";
pub const HL_ACCOUNT_ID: &str = "hotwallet";

pub fn hl_spot_account() -> Account {
    Account {
        venue: Venue::from(HL_VENUE),
        market_type: MarketType::Spot,
        account_id: AccountId::from(HL_ACCOUNT_ID),
    }
}

pub fn hl_perp_account() -> Account {
    Account {
        venue: Venue::from(HL_VENUE),
        market_type: MarketType::Perp,
        account_id: AccountId::from(HL_ACCOUNT_ID),
    }
}

pub fn hl_spot_instrument() -> Instrument {
    Instrument::from("eth/usdc-spot")
}

pub fn hl_perp_instrument() -> Instrument {
    Instrument::from("eth/usdc-perp")
}

fn details(base: &str, quote: &str, market_type: MarketType) -> InstrumentDetails {
    InstrumentDetails {
        base: Symbol::from(base),
        quote: Symbol::from(quote),
        market_type,
    }
}

pub fn hl_spot_instrument_key() -> Instrument {
    details("eth", "usdc", MarketType::Spot).key()
}

pub fn hl_perp_instrument_key() -> Instrument {
    details("eth", "usdc", MarketType::Perp).key()
}

pub fn hl_spot_book_key() -> BookKey {
    BookKey {
        account: hl_spot_account(),
        instrument: hl_spot_instrument_key(),
    }
}

pub fn hl_perp_book_key() -> BookKey {
    BookKey {
        account: hl_perp_account(),
        instrument: hl_perp_instrument_key(),
    }
}

pub fn hl_spot_venue_book_key() -> VenueBookKey {
    VenueBookKey {
        venue: Venue::from(HL_VENUE),
        instrument: hl_spot_instrument_key(),
    }
}

pub fn hl_perp_venue_book_key() -> VenueBookKey {
    VenueBookKey {
        venue: Venue::from(HL_VENUE),
        instrument: hl_perp_instrument_key(),
    }
}

pub fn hl_eth_usdc_spot_market() -> MockMarket {
    MockMarket {
        base: "eth".into(),
        quote: "usdc".into(),
        market_type: MockMarketType::Spot,
    }
}

pub fn hl_eth_usdc_perp_market() -> MockMarket {
    MockMarket {
        base: "eth".into(),
        quote: "usdc".into(),
        market_type: MockMarketType::Perp,
    }
}

// ---------- mock venue (adapter-level tests) ----------

pub const MOCK_VENUE: &str = "mock";
pub const MOCK_TRADER: &str = "trader";

pub fn mock_account(market_type: MarketType) -> Account {
    Account {
        venue: Venue::from(MOCK_VENUE),
        market_type,
        account_id: AccountId::from(MOCK_TRADER),
    }
}

pub fn mock_btc_usd_spot_instrument() -> Instrument {
    Instrument::from("BTC/USD-spot")
}

pub fn mock_eth_usdc_perp_instrument() -> Instrument {
    Instrument::from("ETH/USDC-perp")
}

pub fn mock_btc_usd_spot_book_key() -> BookKey {
    BookKey {
        account: mock_account(MarketType::Spot),
        instrument: details("BTC", "USD", MarketType::Spot).key(),
    }
}

pub fn mock_eth_usdc_perp_book_key() -> BookKey {
    BookKey {
        account: mock_account(MarketType::Perp),
        instrument: details("ETH", "USDC", MarketType::Perp).key(),
    }
}

pub fn mock_btc_usd_spot_market() -> MockMarket {
    MockMarket {
        base: "BTC".into(),
        quote: "USD".into(),
        market_type: MockMarketType::Spot,
    }
}

pub fn mock_eth_usdc_perp_market() -> MockMarket {
    MockMarket {
        base: "ETH".into(),
        quote: "USDC".into(),
        market_type: MockMarketType::Perp,
    }
}
