use borsh::{BorshDeserialize, BorshSerialize};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

#[derive(
    Clone, Debug, Default, Serialize, Deserialize, BorshSerialize, BorshDeserialize, PartialEq, Eq,
)]
pub struct PerpPosition {

    pub size: Decimal,

    pub entry_price: Decimal,


    pub mark_price: Decimal,


    pub leverage: Decimal,


    pub liquidation_price: Decimal,

    pub unrealized_pnl: Decimal,
}
