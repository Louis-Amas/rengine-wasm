use rengine_types::{
    Account, BookKey, ExecutionRequest, ExecutionType, Instrument, Order, OrderActions, OrderInfo,
    OrderReference, Side,
};
use std::collections::{BTreeMap, HashMap, HashSet};

pub fn reconcile_orders(
    key: &BookKey,
    asks: Vec<Order>,
    bids: Vec<Order>,
    current_orders: &HashMap<String, OrderInfo>,
    posts: &mut BTreeMap<Account, Vec<(Instrument, OrderInfo)>>,
    cancels: &mut BTreeMap<Account, Vec<(Instrument, OrderReference)>>,
) {
    let mut expected_orders: HashSet<OrderInfo> = HashSet::new();
    for order in asks {
        expected_orders.insert(OrderInfo::new(
            Side::Ask,
            order.price,
            order.size,
            order.tif,
        ));
    }
    for order in bids {
        expected_orders.insert(OrderInfo::new(
            Side::Bid,
            order.price,
            order.size,
            order.tif,
        ));
    }

    let mut current_orders_by_value: HashMap<_, _> = HashMap::new();
    for (id, open_order) in current_orders {
        current_orders_by_value.insert(open_order.clone(), id.clone());
    }

    for (id, open_order) in current_orders {
        if !expected_orders.contains(open_order) {
            let cancels = cancels.entry(key.account.clone()).or_default();
            cancels.push((
                key.instrument.clone(),
                OrderReference::ExternalOrderId(id.clone().into()),
            ));
        }
    }

    for expected in expected_orders {
        if !current_orders_by_value.contains_key(&expected) {
            let posts = posts.entry(key.account.clone()).or_default();
            posts.push((key.instrument.clone(), expected));
        }
    }
}

pub fn orders(
    posts: BTreeMap<Account, Vec<(Instrument, OrderInfo)>>,
    cancels: BTreeMap<Account, Vec<(Instrument, OrderReference)>>,
) -> Vec<ExecutionRequest> {
    posts
        .into_iter()
        .map(|(key, posts)| {
            ExecutionRequest::Orderbook(OrderActions::BulkPost((
                key,
                posts,
                ExecutionType::Managed,
            )))
        })
        .chain(cancels.into_iter().map(|(key, cancels)| {
            ExecutionRequest::Orderbook(OrderActions::BulkCancel((
                key,
                cancels,
                ExecutionType::Managed,
            )))
        }))
        .collect()
}
