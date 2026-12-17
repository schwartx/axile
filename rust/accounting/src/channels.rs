//! 渠道只传入协议字段。交易日身份、余额增量与审计推进由账户管理。
use crate::{
    resident::{invalid, LedgerResult, Resident},
    WalletRow,
};
use std::collections::{HashMap, HashSet};

pub type Payload = Box<dyn std::any::Any + Send + Sync>;
pub type Identity = (String, String, String);
pub type Price = (f64, f64, Option<String>);
pub type WalletSnapshot = (
    HashMap<String, (f64, i64)>,
    bool,
    HashMap<String, f64>,
    Option<f64>,
);
pub type WalletFunds = (f64, f64, (String, f64), String);
pub type BalanceUpdate = (String, f64);
// 原生持仓、浮盈、持仓更新时间、名义金额、展示字段。
pub type WalletDetail = (WalletRow, f64, Option<i64>, f64, String);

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
    pub fn ready_trades<'a>(
        &'a self,
        day: &'a str,
    ) -> impl Iterator<Item = (&'a Payload, &'a String)> {
        self.unresolved.iter().filter_map(move |(_, order, row)| {
            self.exchange
                .get(order)
                .filter(|_| order.0 == day && !self.ambiguous.contains(order))
                .map(|id| (row, id))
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
    pub fn ctp_order_fields(
        &self,
        key: &crate::resident::Key,
    ) -> LedgerResult<Option<HashMap<String, String>>> {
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
        Ok(Some(
            attrs
                .into_iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| {
                    (
                        k,
                        v.as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| v.to_string()),
                    )
                })
                .collect(),
        ))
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
        (mut wallet, multi, indices, ask): WalletSnapshot,
        (equity, available, observed, evidence): WalletFunds,
        details: Vec<WalletDetail>,
        revision: u64,
        (execution, refresh): (Option<String>, bool),
    ) -> LedgerResult<Option<crate::resident::AssetView<'_>>> {
        if revision != self.account.revision || (!refresh && self.execution().is_some()) {
            return Ok(None);
        }
        if refresh {
            self.require_execution(execution.as_deref())?;
            if !self.readable(None) || !self.has_basis() {
                return Err(invalid("账户持仓与成交尚未核清，禁止刷新钱包"));
            }
        }
        let (rates, cash) = crate::wallet::Rates::from_snapshot(multi, indices, ask, equity, available)?;
        if let Some(live) = &self.account.live {
            live.wallet.check_balances(&mut wallet)?;
        }
        let mut balance = cash.0;
        let mut market = 0.;
        let mut rows = Vec::with_capacity(details.len());
        let mut metadata = Vec::with_capacity(details.len());
        let mut times = HashMap::new();
        let mut seen = HashSet::new();
        let hedge = details.first().map(|v| v.0 .1.is_some());
        for (row, pnl, time, notional, fields) in details {
            let (symbol, side, qty, entry, asset) = &row;
            let long = *qty > 0.;
            if !qty.is_finite() || *qty == 0. || entry.is_some_and(|p| !p.is_finite() || p <= 0.) {
                return Err(invalid("钱包持仓数量或成本无效"));
            }
            if !seen.insert((symbol.clone(), long))
                || side.is_some_and(|s| s != long)
                || hedge != Some(side.is_some())
            {
                return Err(invalid("钱包持仓方向重复或不一致"));
            }
            let rate = rates
                .display
                .get(asset)
                .ok_or_else(|| invalid("持仓缺少折算价格"))?;
            let value = notional.abs() * rate;
            market += value;
            balance -= pnl * rates.contribution(asset);
            if let Some(time) = time {
                times.insert((symbol.clone(), *side), time);
            }
            let attrs = crate::activity::attributes(&fields)?;
            metadata.push(((symbol.clone(), Some(long)), value, attrs));
            rows.push(row);
        }
        if !market.is_finite() {
            return Err(invalid("钱包估值无效"));
        }
        if refresh {
            // 执行中的资金刷新不重建持仓、冻结与委托归属。整户数量必须先与实时账本对齐。
            let live = self.account.live.as_mut().unwrap();
            live.confirm_wallet(&rows, times, balance, cash)?;
            self.account.revision += 1;
        } else {
            self.sync_wallet(balance, rows, Some((cash, times)), None)?;
        }
        let live = self.account.live.as_mut().unwrap();
        live.wallet.rates = rates;
        live.wallet.balances = wallet;
        let mut positions = Vec::with_capacity(metadata.len());
        for (key, value, mut attrs) in metadata {
            let index = live
                .wallet_leg(&key)
                .ok_or_else(|| invalid("钱包缺少对应持仓"))?;
            let leg = &live.book.legs[index];
            let average = leg.position.average(leg.data.unit);
            // 快照中的展示字段与执行均价只取一次成本。
            if let Some(price) = average {
                attrs.insert("open_price".into(), price.into());
            }
            let extra = serde_json::json!({
                "quote_asset": leg.data.wallet_asset,
                "position_attributes": attrs,
            });
            positions.push((
                key.0,
                leg.sign > 0,
                leg.position.qty,
                crate::resident::quantities(leg).4,
                Some(value),
                average,
                extra.to_string(),
                None,
            ));
        }
        let header = (
            cash.0,
            cash.1,
            Some(market),
            "USDT".into(),
            observed,
            "real".into(),
            evidence,
        );
        let basis = (header, positions);
        if refresh {
            self.session.basis = Some(crate::assets::Basis::new(
                self.account.revision,
                false,
                basis,
            ));
        } else {
            self.install_basis(basis, false, execution)?;
        }
        self.read_assets(None, None).map(Some)
    }

    pub fn wallet_update(
        &mut self,
        updates: Vec<BalanceUpdate>,
        positions: Vec<WalletRow>,
        time: i64,
        order: bool,
    ) -> LedgerResult<bool> {
        let Some(live) = self.account.valid_live() else {
            // 首次同步或重连期间不能应用增量，也不能让在途快照覆盖这次回报。
            self.account.invalidate();
            return Ok(false);
        };
        let mut balance = live.book().balance;
        let mut accepted = Vec::new();
        for (asset, value) in updates {
            if !live.wallet.rates.includes(&asset) {
                continue;
            }
            let (old, last) = live
                .wallet
                .balances
                .get(&asset)
                .copied()
                .unwrap_or_default();
            if time < last {
                continue;
            }
            if value != old {
                if !matches!(asset.as_str(), "USDT" | "USDC") {
                    return Err(invalid("抵押资产变动待核对"));
                }
                balance += (value - old)
                    * live
                        .wallet
                        .rates
                        .display
                        .get(&asset)
                        .ok_or_else(|| invalid("缺少折算价格"))?;
            }
            accepted.push((asset, value));
        }
        // 同一个推送可以包含新余额和过时的持仓，分别按资产、品种及持仓侧判断。
        let changes: Vec<_> = positions
            .into_iter()
            .filter(|(s, side, ..)| !live.wallet.stale(&(s.clone(), *side), time))
            .collect();
        if changes.iter().any(|(_, _, amount, _, asset)| {
            *amount != 0. && !live.wallet.rates.display.contains_key(asset)
        }) {
            return Err(invalid("持仓缺少折算价格"));
        }
        if accepted.is_empty() && changes.is_empty() {
            return Ok(false);
        }
        self.sync_wallet(balance, changes, None, Some((time, order)))?;
        let live = self.account.live.as_mut().unwrap();
        for (asset, value) in accepted {
            live.wallet
                .unsettled
                .retain(|(currency, stamp), _| currency != &asset || *stamp > time);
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
    pub(crate) fn is_empty(&self) -> bool {
        self.pending.is_empty() && self.written.is_none()
    }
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
        self.deliveries
            .values()
            .all(|delivery| delivery.pending.is_empty())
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
pub type FillInput = (crate::activity::TradeRow, FillSide);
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
pub fn confirmed((mut row, flags): FillInput) -> LedgerResult<crate::ConfirmedFill> {
    let (key, fields, _) = &mut row;
    key.3 = key.3.trim().to_owned();
    let (long, open, _) =
        side(&key.2, fields.2, flags).ok_or_else(|| invalid("无法核对成交的持仓方向和开平"))?;
    Ok((row, (long, open)))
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
    pub fn match_trades(&self, rows: Vec<FillInput>) -> Option<Vec<crate::ConfirmedFill>> {
        let mut actual = HashMap::<TurnKey, (f64, f64)>::new();
        let mut fills = Vec::with_capacity(rows.len());
        for row in rows {
            let fill = confirmed(row).ok()?;
            let ((key, fields, _), (long, open)) = &fill;
            if key.2.is_empty() {
                return None;
            }
            let totals = actual.entry((key.0.clone(), *long, *open)).or_default();
            totals.0 += fields.2;
            totals.1 += fields.2 * fields.3;
            fills.push(fill);
        }
        if actual.len() != self.totals.len() {
            return None;
        }
        for (key, (volume, value)) in &self.totals {
            let (qty, amount) = actual.get(key)?;
            if volume != qty
                || value.is_some_and(|v| {
                    !v.is_finite()
                        || !amount.is_finite()
                        || (v - amount).abs() > 1e-7_f64.max(1e-9 * v.abs().max(amount.abs()))
                })
            {
                return None;
            }
        }
        Some(fills)
    }
}
