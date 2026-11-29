#[macro_export]
macro_rules! place_limit {
    ($client:expr, $market:expr, $side:ident, $account:expr, $price:expr, $size:expr $(,)?) => {
        $crate::place_limit!(@build $client, $market, $side, $account, $price, $size,
            PostOnly, ::std::option::Option::None)
    };
    ($client:expr, $market:expr, $side:ident, $account:expr, $price:expr, $size:expr;
     tif = $tif:ident $(,)?) => {
        $crate::place_limit!(@build $client, $market, $side, $account, $price, $size,
            $tif, ::std::option::Option::None)
    };
    ($client:expr, $market:expr, $side:ident, $account:expr, $price:expr, $size:expr;
     cloid = $cloid:expr $(,)?) => {
        $crate::place_limit!(@build $client, $market, $side, $account, $price, $size,
            PostOnly, ::std::option::Option::Some(::std::string::ToString::to_string(&$cloid)))
    };
    ($client:expr, $market:expr, $side:ident, $account:expr, $price:expr, $size:expr;
     tif = $tif:ident, cloid = $cloid:expr $(,)?) => {
        $crate::place_limit!(@build $client, $market, $side, $account, $price, $size,
            $tif, ::std::option::Option::Some(::std::string::ToString::to_string(&$cloid)))
    };
    (@build $client:expr, $market:expr, $side:ident, $account:expr, $price:expr, $size:expr,
        $tif:ident, $cloid:expr) => {
        $client.place_order(
            $market,
            $crate::types::PlaceOrder {
                account: ::std::string::ToString::to_string(&$account),
                side: $crate::types::Side::$side,
                order_type: $crate::types::OrderType::Limit {
                    price: $price,
                    tif: $crate::types::TimeInForce::$tif,
                },
                quantity: $size,
                cloid: $cloid,
            },
        )
    };
}
