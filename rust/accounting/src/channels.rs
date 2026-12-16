//! 渠道只传入协议字段。交易日身份、余额增量与审计推进由账户管理。
use crate::{
    resident::{invalid, LedgerResult, Resident},
    WalletKey, WalletRow,
};
use std::collections::{HashMap, HashSet};

pub type Payload = Box<dyn std::any::Any + Send + Sync>;
pub type Identity = (String, String, String);
pub type Price = (f64, f64, Option<String>);
pub type BalanceUpdate = (String, f64, Option<f64>);

#[derive(Default)]
pub struct Channels {
    exchange: HashMap<Identity, String>,
    ambiguous: HashSet<Identity>,
    // 按完整身份保留待关联的 SDK 行和回执，绑定层负责解释原生对象。
    // 保留首次到达顺序，重复查询不能把已有成交移到队尾。
    unresolved: Vec<(crate::session::FillKey, Identity, Payload)>,
    // 上次落盘的回执和本连接是否重新观测到它，跨连接不能沿用旧确认。
    restored: HashMap<String, (Payload, bool)>,
    pub prices: HashMap<String, crate::valuation::CtpMarket>,
    pub stock_ticks: HashMap<String, (f64, f64, String)>,
    pub marks: HashMap<String, (f64, i64)>,
    pub day: String,
}

impl Channels {
    pub fn restore(&mut self, facts: impl Iterator<Item = (String, Payload)>) {
        self.restored = facts.map(|(id, fact)| (id, (fact, false))).collect();
    }
    pub fn submission(&self, id: &str) -> Option<&Payload> {
        self.restored.get(id).map(|(fact, _)| fact)
    }
    pub fn reported(&mut self, id: &str, fact: Option<Payload>) {
        if let Some(updated) = fact {
            if let Some(entry) = self.restored.get_mut(id) {
                *entry = (updated, true);
            }
        } else {
            self.restored.remove(id);
        }
    }
    pub fn associate(&mut self, key: Identity, id: String) -> bool {
        if self.exchange.get(&key).is_some_and(|old| old != &id) {
            self.ambiguous.insert(key);
            return false;
        }
        self.exchange.insert(key, id);
        true
    }
    pub fn resolve(&self, key: &Identity) -> (Option<String>, bool) {
        (
            self.exchange.get(key).cloned(),
            self.ambiguous.contains(key),
        )
    }
    pub fn hold(&mut self, key: crate::session::FillKey, order: Identity, row: Payload) {
        if let Some((_, old, payload)) = self.unresolved.iter_mut().find(|(id, _, _)| id == &key) {
            if old.2.is_empty() && !order.2.is_empty() {
                *old = order;
                *payload = row;
            } else if !order.2.is_empty() && *old != order {
                self.ambiguous.insert(old.clone());
                self.ambiguous.insert(order);
            }
            return;
        }
        self.unresolved.push((key, order, row));
    }
    pub fn ready_trades<'a>(&'a self, day: &'a str) -> impl Iterator<Item = (&'a Payload, &'a String)> {
        self.unresolved.iter().filter_map(move |(_, order, row)| {
            self.exchange.get(order).filter(|_| order.0 == day && !self.ambiguous.contains(order)).map(|id| (row, id))
        })
    }
    pub fn release(&mut self, key: &crate::session::FillKey) {
        self.unresolved.retain(|(k, _, _)| k != key);
    }
    pub fn blocked(&self) -> bool {
        self.restored.values().any(|(_, reported)| !reported)
            || !self.ambiguous.is_empty()
            || !self.unresolved.is_empty()
    }
}

impl Resident {
    pub fn ctp_order_fields(&self, key: &crate::resident::Key) -> LedgerResult<Option<HashMap<String, String>>> {
        let Some(order) = self.session.get(key) else {
            return Ok(None);
        };
        let mut attrs = crate::activity::attributes(&order.extra.0)?;
        attrs.retain(|k, _| {
            matches!(
                k.as_str(),
                "front_id"
                    | "session_id"
                    | "order_ref"
                    | "order_sys_id"
                    | "exchange_id"
                    | "offset_flag"
            )
        });
        Ok(Some(attrs.into_iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| {
            (k, v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string()))
        }).collect()))
    }
    pub fn stock_tick(&mut self, symbol: String, price: f64, timestamp: f64, stamp: String) {
        if price.is_finite()
            && price > 0.
            && self
                .account
                .live
                .as_ref()
                .is_some_and(|live| !live.indices(&symbol).is_empty())
            && self
                .channels
                .stock_ticks
                .get(&symbol)
                .is_none_or(|t| timestamp >= t.1)
        {
            self.channels
                .stock_ticks
                .insert(symbol, (price, timestamp, stamp));
        }
    }
    pub fn wallet_snapshot(
        &mut self,
        wallet: HashMap<String, f64>,
        pnl: Vec<(f64, f64)>,
        rows: Vec<WalletRow>,
        cash: (f64, f64),
        times: HashMap<WalletKey, i64>,
        revision: u64,
    ) -> LedgerResult<Option<u64>> {
        let balance = pnl
            .into_iter()
            .fold(cash.0, |b, (profit, rate)| b - profit * rate);
        let installed =
            self.sync_wallet(balance, rows, Some(cash), None, Some(times), Some(revision))?;
        if installed.is_some() {
            let state = &mut self.account.live.as_mut().unwrap().wallet;
            state.snapshot_equity = cash.0;
            state.balances = wallet.into_iter().map(|(asset, value)| {
                let time = state.balances.get(&asset).map_or(0, |b| b.1);
                (asset, (value, time))
            }).collect();
        }
        Ok(installed)
    }
    pub fn wallet_update(
        &mut self,
        updates: Vec<BalanceUpdate>,
        positions: Vec<WalletRow>,
        time: i64,
        order: bool,
    ) -> LedgerResult<bool> {
        let live = self.account.live.as_ref().ok_or_else(|| invalid("钱包尚未同步"))?;
        let mut balance = live.book().balance;
        let mut accepted = Vec::new();
        for (asset, value, rate) in updates {
            let (old, last) = live.wallet.balances.get(&asset).copied().unwrap_or_default();
            if time < last {
                continue;
            }
            if value != old {
                if !matches!(asset.as_str(), "USDT" | "USDC") {
                    return Err(invalid("抵押资产变动待核对"));
                }
                balance += (value - old) * rate.ok_or_else(|| invalid("缺少折算价格"))?;
            }
            accepted.push((asset, value));
        }
        // 同一个推送可以包含新余额和过时的持仓，分别按资产、品种及持仓侧判断。
        let changes: Vec<_> = positions.into_iter().filter(|(s, side, ..)| {
            !live.wallet.stale(&(s.clone(), *side), time)
        }).collect();
        if accepted.is_empty() && changes.is_empty() {
            return Ok(false);
        }
        self.sync_wallet(balance, changes, None, Some((time, order)), None, None)?;
        let live = self.account.live.as_mut().unwrap();
        for (asset, value) in accepted {
            live.wallet.unsettled.retain(|(currency, stamp), _| currency != &asset || *stamp > time);
            live.wallet.balances.insert(asset, (value, time));
        }
        live.projected = true;
        Ok(true)
    }
}

// 审计线程可在断开后排空，保留本连接的归属。Python 仅持有对应 sink 和序号生成器。
pub type Origin = (String, i64, String, Option<String>);
#[derive(Default)]
pub struct Delivery {
    pending: Vec<f64>,
    written: Option<f64>,
}

impl Delivery {
    pub fn claim(&mut self, filled: f64) -> bool {
        if self.written.is_some_and(|q| q >= filled) || self.pending.iter().any(|q| *q >= filled) {
            return false;
        }
        self.pending.push(filled);
        true
    }
    pub fn finish(&mut self, filled: f64, written: bool) {
        self.pending.retain(|q| *q != filled);
        if written {
            self.written = Some(self.written.map_or(filled, |q| q.max(filled)));
        }
    }
}

#[derive(Default)]
pub struct Audit {
    pub origins: HashMap<String, Origin>,
    deliveries: HashMap<String, Delivery>,
}
impl Audit {
    pub fn register(&mut self, id: String, origin: Origin) {
        self.deliveries.remove(&id);
        self.origins.insert(id, origin);
    }
    pub fn discard(&mut self, id: &str) {
        self.deliveries.remove(id);
        self.origins.remove(id);
    }
    pub fn idle(&self) -> bool {
        self.deliveries.values().all(|delivery| delivery.pending.is_empty())
    }
    pub fn enqueue(&mut self, id: String, symbol: &str, filled: f64) -> bool {
        let Some(origin) = self.origins.get(&id) else {
            return false;
        };
        if origin.3.as_deref().is_some_and(|s| s != symbol) {
            return false;
        }
        self.deliveries.entry(id).or_default().claim(filled)
    }
    pub fn finish(&mut self, id: String, filled: f64, volume: f64, written: bool) -> bool {
        if let Some(delivery) = self.deliveries.get_mut(&id) {
            delivery.finish(filled, written);
        }
        if written && filled >= volume {
            self.discard(&id);
            return true;
        }
        false
    }
}

pub type FillSide = (bool, String);
pub type FillInput = (String, String, String, String, f64, FillSide);
pub fn side(
    exchange: &str,
    qty: f64,
    (buy, offset): FillSide,
) -> Option<(bool, bool, Option<f64>)> {
    let today = match offset.as_str() {
        "OPEN" => return Some((buy, true, None)),
        "CLOSETODAY" => Some(qty),
        "CLOSEYESTERDAY" => Some(0.),
        "CLOSE" if matches!(exchange, "SHFE" | "INE") => Some(0.),
        "CLOSE" => None,
        _ => return None,
    };
    Some((!buy, false, today))
}
pub fn confirmed(
    (symbol, order, exchange, id, qty, flags): FillInput,
) -> LedgerResult<crate::ConfirmedFill> {
    let (long, open, _) =
        side(&exchange, qty, flags).ok_or_else(|| invalid("无法核对成交的持仓方向和开平"))?;
    Ok((symbol, order, exchange, id, qty, (long, open)))
}
pub type TotalsInput = (
    String,
    bool,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
);
type TurnKey = (String, bool, bool);
pub struct Turnover {
    totals: HashMap<TurnKey, (f64, Option<f64>)>,
    pub volume: f64,
}
impl Turnover {
    pub fn new(rows: Vec<TotalsInput>) -> Option<Self> {
        let mut result = Self {
            totals: HashMap::new(),
            volume: 0.,
        };
        for (symbol, long, unit, open, open_amount, close, close_amount) in rows {
            for (opening, qty, amount) in
                [(true, open?, open_amount), (false, close?, close_amount)]
            {
                if qty == 0. {
                    continue;
                }
                result.volume += qty;
                let item = result
                    .totals
                    .entry((symbol.clone(), long, opening))
                    .or_insert((0., Some(0.)));
                item.0 += qty;
                item.1 = item
                    .1
                    .zip(amount)
                    .zip(unit.filter(|n| *n != 0.))
                    .map(|((base, v), u)| base + v / u);
            }
        }
        Some(result)
    }
    pub fn match_trades(&self, rows: Vec<(FillInput, f64)>) -> Option<Vec<crate::ConfirmedFill>> {
        let mut actual = HashMap::<TurnKey, (f64, f64)>::new();
        let mut fills = Vec::with_capacity(rows.len());
        for (row, price) in rows {
            let fill = confirmed(row).ok()?;
            if fill.2.is_empty() {
                return None;
            }
            let totals = actual
                .entry((fill.0.clone(), fill.5 .0, fill.5 .1))
                .or_default();
            totals.0 += fill.4;
            totals.1 += fill.4 * price;
            fills.push(fill);
        }
        if actual.len() != self.totals.len() {
            return None;
        }
        for (key, (volume, value)) in &self.totals {
            let (qty, amount) = actual.get(key)?;
            if volume != qty
                || value.is_some_and(|v| {
                    !((v - amount).abs() <= 1e-7_f64.max(1e-9 * v.abs().max(amount.abs())))
                })
            {
                return None;
            }
        }
        Some(fills)
    }
}
