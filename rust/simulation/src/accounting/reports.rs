//! CTP 回调只登记成交身份、累计手数与冻结差额，不接触估值账本。
use pyo3::prelude::*;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

type OrderKey = (String, String, String);
type TradeKey = (String, String, String, String, String);
type Freeze = (String, bool, f64);

#[derive(Default)]
struct Order {
    filled: f64,
    remaining: f64,
    closing: Option<(String, bool)>,
    done: bool,
    // 正数表示委托已报但缺成交明细，负数表示成交先到。
    gap: f64,
    covered: f64,
}

impl Order {
    fn missing(&self) -> f64 {
        (self.gap - self.covered).max(0.)
    }

    fn frozen(&self) -> f64 {
        (self.remaining + self.gap.min(0.)).max(0.)
    }
}

#[pyclass(name = "AccountReports", module = "axile.server._native._simulation")]
#[derive(Default)]
pub(super) struct Reports {
    orders: HashMap<Arc<OrderKey>, Order>,
    done: VecDeque<Arc<OrderKey>>,
    trades: HashSet<TradeKey>,
    #[pyo3(get)]
    missing: f64,
}

#[pymethods]
impl Reports {
    #[new]
    fn new() -> Self {
        Self::default()
    }

    // 换日时清掉旧身份，保留本交易日建账前已经收到的回报。
    fn cover(&mut self, day: &str) {
        self.trades.retain(|key| key.0 == day);
        self.done.retain(|key| key.0 == day);
        self.orders.retain(|key, order| {
            order.covered = order.gap.max(0.);
            key.0 == day
        });
        self.missing = 0.;
    }

    fn order(
        &mut self,
        key: OrderKey,
        filled: f64,
        remaining: Option<f64>,
        opening: bool,
        closing: Option<(String, bool)>,
    ) -> Option<f64> {
        let entry = self.orders.entry(Arc::new(key));
        let key = entry.key().clone();
        let order = entry.or_default();
        let delta = filled - order.filled;
        if order.done || delta < 0. {
            return None;
        }
        let before = order.frozen();
        let previous = order.remaining;
        self.missing -= order.missing();
        order.gap += delta;
        self.missing += order.missing();
        order.filled = filled;
        order.remaining = remaining.unwrap_or(0.);
        order.closing = closing;
        let change = order.frozen() - before;
        let changed = delta != 0. || !opening && previous != order.remaining;
        if remaining.is_none() {
            order.done = true;
            order.closing = None;
            self.done.push_back(key);
            // 与账户委托簿相同，防止迟到的活跃回报再次冻结。
            if self.done.len() > 4096 {
                let first = self.done.pop_front().unwrap();
                let old = self.orders.get_mut(&first).unwrap();
                if old.gap == 0. {
                    self.orders.remove(&first);
                } else {
                    old.done = false;
                    old.filled = 0.;
                }
            }
        }
        changed.then_some(change)
    }

    /// None 是重复回报。covered > 0 时这笔成交已在首次快照内，不能再次入账。
    fn trade(
        &mut self,
        key: OrderKey,
        identity: String,
        symbol: String,
        direction: String,
        qty: f64,
    ) -> Option<(f64, Option<Freeze>)> {
        let id = (key.0.clone(), key.1.clone(), symbol, identity, direction);
        if !self.trades.insert(id) {
            return None;
        }
        if key.2.is_empty() {
            return Some((0., None));
        }
        let order = self.orders.entry(Arc::new(key)).or_default();
        let covered = order.covered;
        let before = order.frozen();
        self.missing -= order.missing();
        order.gap -= qty;
        order.covered = (covered - qty).max(0.);
        self.missing += order.missing();
        let change = order.frozen() - before;
        let freeze = order
            .closing
            .as_ref()
            .filter(|_| change != 0.)
            .map(|(sym, long)| (sym.clone(), *long, change));
        Some((covered, freeze))
    }
}
