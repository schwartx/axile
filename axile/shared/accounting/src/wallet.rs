//! 钱包推送只替换变化的方向。用相邻观测、方向和数量核对先到的绝对持仓。
use crate::resident::{invalid, LedgerResult, Resident};
use crate::{Holding, Leg, LiveLedger, Position, Snapshot};
use std::collections::{HashMap, HashSet};

pub type WalletRow = (String, Option<bool>, f64, Option<f64>, String);
pub type WalletKey = (String, Option<bool>);

#[derive(Default)]
pub(crate) struct Rates {
    pub display: HashMap<String, f64>,
    // None 表示所有资产都影响权益，包括未取得折算价的新抵押资产。
    pub contributing: Option<HashSet<String>>,
    pub incremental: HashSet<String>,
}

impl Rates {
    pub(crate) fn validate(&self, currency: &str) -> LedgerResult<()> {
        if currency.trim().is_empty()
            || self.display.get(currency) != Some(&1.)
            || self.display.values().any(|v| !v.is_finite() || *v <= 0.)
            || self
                .incremental
                .iter()
                .any(|a| !self.display.contains_key(a))
        {
            return Err(invalid("钱包估值折算价格无效"));
        }
        Ok(())
    }

    pub fn includes(&self, asset: &str) -> bool {
        self.contributing
            .as_ref()
            .is_none_or(|assets| assets.contains(asset))
    }
    pub fn contribution(&self, asset: &str) -> f64 {
        if self.includes(asset) {
            self.display[asset]
        } else {
            0.
        }
    }
}

#[derive(Default)]
pub(crate) struct Wallet {
    pub rates: Rates,
    // 原币绝对余额与该币种最后一次推送时间。账本余额另含抵押折算。
    pub(crate) balances: HashMap<String, (f64, i64)>,
    pub(crate) latest: HashMap<WalletKey, i64>,
    // 余额按结算币种和交易时间覆盖逐笔实现盈亏。缺成本时沿用未知值直到余额确认。
    pub(crate) unsettled: HashMap<(String, i64), Option<f64>>,
    projected_at: HashMap<WalletKey, i64>,
    ahead: HashMap<WalletKey, Vec<Change>>,
    // 同一毫秒撮合的首笔可能当时入账，后续逐笔才跨到下一毫秒。
    last_covered: HashMap<WalletKey, CoveredFill>,
}

struct CoveredFill {
    order: String,
    time: i64,
    through: i64,
    buy: bool,
}

// 钱包入账时间可以晚于撮合。只核销此持仓侧两次观测间有数量证据的变化。
struct Change {
    after: i64,
    through: i64,
    remaining: f64,
}

impl Wallet {
    pub(crate) fn check_balances(
        &self,
        balances: &mut HashMap<String, (f64, i64)>,
    ) -> LedgerResult<()> {
        for (asset, (amount, at)) in balances {
            if let Some((old, last)) = self.balances.get(asset) {
                if *at < *last && *amount != *old {
                    return Err(invalid("钱包余额早于已确认的账户回报"));
                }
                *at = (*at).max(*last);
            }
        }
        Ok(())
    }

    fn last_position_time(&self, key: &WalletKey) -> Option<i64> {
        self.latest
            .get(key)
            .max(self.projected_at.get(key))
            .copied()
    }

    fn observe(&mut self, key: &WalletKey, through: i64, delta: f64) {
        if delta.abs() <= 1e-12 {
            return;
        }
        let after = self.last_position_time(key).unwrap_or_default();
        let changes = self.ahead.entry(key.clone()).or_default();
        if let Some(last) = changes
            .last_mut()
            .filter(|c| c.through == through && c.remaining * delta > 0.)
        {
            last.remaining += delta;
        } else {
            changes.push(Change {
                after,
                through,
                remaining: delta,
            });
        }
    }

    fn covered(&mut self, key: &WalletKey, order: &str, time: i64, change: f64) -> bool {
        let Some(changes) = self.ahead.get_mut(key) else {
            return false;
        };
        let previous = self
            .last_covered
            .get(key)
            .filter(|fill| fill.time == time && fill.order == order && fill.buy == (change > 0.));
        let Some(i) = changes.iter().position(|c| {
            // 同批逐笔可核销同一仓位变化的余量，或衔接下一次变化。
            // 只允许同毫秒连续推送，或从撮合当毫秒跨到下一毫秒。
            let same_batch = previous.is_some_and(|fill| {
                (fill.through == c.after || fill.through == c.through)
                    && (c.after == c.through
                        || (c.after == time && c.through == time.saturating_add(1)))
            });
            (time == c.through || (time > c.after && time < c.through) || same_batch)
                && c.remaining * change > 0.
                && change.abs() <= c.remaining.abs() + 1e-12
        }) else {
            return false;
        };
        let through = changes[i].through;
        if !order.trim().is_empty() {
            self.last_covered.insert(
                key.clone(),
                CoveredFill {
                    order: order.to_owned(),
                    time,
                    through,
                    buy: change > 0.,
                },
            );
        } else {
            self.last_covered.remove(key);
        }
        changes[i].remaining -= change;
        if changes[i].remaining.abs() <= 1e-12 {
            changes.remove(i);
            if changes.is_empty() {
                self.ahead.remove(key);
            }
        }
        true
    }

    pub(crate) fn stale(&self, key: &WalletKey, time: i64) -> bool {
        self.last_position_time(key).is_some_and(|last| time < last)
    }
}

fn wallet_position(qty: f64, sign: i8, entry: Option<f64>) -> Position {
    Position::from_snapshot(
        Snapshot {
            qty,
            today: 0.,
            cost: entry.map(|v| qty * v),
            previous_settlement: None,
            price: entry,
            profit: None,
        },
        sign,
    )
}

impl LiveLedger {
    pub(crate) fn confirm_wallet(
        &mut self,
        rows: &[WalletRow],
        times: HashMap<WalletKey, i64>,
        balance: f64,
        cash: (f64, f64),
    ) -> LedgerResult<()> {
        let mismatch = || invalid("资金观测中的持仓与实时账本不一致");
        if self.book.legs.len() != rows.len() {
            return Err(mismatch());
        }
        let mut costs = Vec::new();
        for (symbol, side, amount, entry, asset) in rows {
            let key = (symbol.clone(), *side);
            let index = self.wallet_leg(&key).ok_or_else(mismatch)?;
            let leg = &self.book.legs[index];
            if !crate::execution::same_fill(self.wallet_amount(Some(index)), *amount)
                || leg.data.wallet_asset.as_ref() != Some(asset)
            {
                return Err(mismatch());
            }
            if let Some(price) = entry {
                costs.push((index, *price));
            } else if times
                .get(&key)
                .is_none_or(|t| self.wallet.latest.get(&key) != Some(t))
                || self.wallet.projected_at.contains_key(&key)
                || leg.position.average(leg.data.unit).is_none()
            {
                return Err(invalid("无法确认钱包持仓成本与资金观测属于同一时点"));
            }
        }
        if !self.wallet_baseline(rows, &times) {
            return Err(invalid("钱包快照早于已确认的成交"));
        }
        // 全部持仓和时间核对后只校准成本，保留委托冻结和执行归属。
        for (index, entry) in costs {
            let leg = &mut self.book.legs[index];
            leg.position = wallet_position(leg.position.qty, leg.sign, Some(entry));
        }
        self.wallet.latest.extend(times);
        self.book.balance = balance;
        self.cash = cash;
        self.projected = false;
        self.reset_marks();
        Ok(())
    }

    pub(crate) fn wallet_leg(&self, key: &WalletKey) -> Option<usize> {
        self.indices(&key.0).iter().copied().find(|&i| {
            key.1
                .is_none_or(|long| long == (self.book.legs[i].sign > 0))
        })
    }

    fn wallet_amount(&self, index: Option<usize>) -> f64 {
        index.map_or(0., |i| {
            let leg = &self.book.legs[i];
            leg.position.qty * f64::from(leg.sign)
        })
    }

    fn set_wallet_leg(
        &mut self,
        index: Option<usize>,
        symbol: String,
        amount: f64,
        entry: Option<f64>,
        asset: String,
    ) {
        // 绝对钱包行不含可平冻结。保留委托侧的占用，直到相应成交或终态解除。
        let sign = if amount > 0. { 1 } else { -1 };
        let mut index = index;
        if let Some(i) = index.filter(|&i| amount == 0. || self.book.legs[i].sign != sign) {
            let old = self.book.legs[i].sign;
            let frozen = self.book.legs[i].data.frozen_volume();
            self.remove_leg(i);
            self.reset_marks();
            if frozen != 0. {
                self.freeze(&symbol, old, frozen);
            }
            index = None;
        }
        if amount == 0. {
            return;
        }
        let frozen_change = self.frozen(&symbol, sign);
        let leg = Leg {
            symbol: symbol.clone(),
            sign,
            // 风险明细缺失只影响成本、盈亏，不抹掉交易所确认的数量。
            position: wallet_position(amount.abs(), sign, entry),
            data: Holding {
                unit: Some(1.),
                wallet_asset: Some(asset),
                frozen_change,
                ..Holding::default()
            },
        };
        if let Some(i) = index {
            self.book.legs[i] = leg;
            if let Some(row) = self.cache.get_mut(i) {
                row.mark = None;
            }
        } else {
            self.book.legs.push(leg);
            self.index_last();
            self.reset_marks();
        }
        self.attach_freeze(&symbol, sign);
    }

    pub fn update_wallet(
        &mut self,
        balance: f64,
        changes: &[WalletRow],
        update: Option<(i64, bool)>,
    ) {
        self.book.balance = balance;
        for (symbol, side, amount, entry, asset) in changes.iter().cloned() {
            let key = (symbol, side);
            let index = self.wallet_leg(&key);
            if let Some((time, order)) = update {
                let delta = amount - self.wallet_amount(index);
                if order {
                    self.wallet.observe(&key, time, delta);
                } else {
                    self.wallet.last_covered.remove(&key);
                }
                self.wallet.projected_at.remove(&key);
                self.wallet.latest.insert(key.clone(), time);
            }
            self.set_wallet_leg(index, key.0, amount, entry, asset);
        }
    }

    pub(crate) fn wallet_baseline(
        &mut self,
        rows: &[WalletRow],
        times: &HashMap<WalletKey, i64>,
    ) -> bool {
        if times
            .iter()
            .any(|(key, time)| self.wallet.stale(key, *time))
        {
            return false;
        }
        for (symbol, side, amount, ..) in rows {
            let key = (symbol.clone(), *side);
            if let Some(time) = times.get(&key) {
                let delta = *amount - self.wallet_amount(self.wallet_leg(&key));
                self.wallet.observe(&key, *time, delta);
            }
        }
        self.wallet.last_covered.clear();
        self.wallet.unsettled.clear();
        self.wallet.projected_at.clear();
        true
    }

    pub(crate) fn wallet_fill(
        &mut self,
        key: WalletKey,
        order: &str,
        time: i64,
        change: f64,
        price: f64,
        asset: String,
    ) -> bool {
        if !self.wallet.rates.display.contains_key(&asset) {
            return false;
        }
        let rate = self.wallet.rates.contribution(&asset);
        if self.wallet.covered(&key, order, time, change) {
            return true;
        }
        // 较早的成交缺少同笔绝对变化证据，不能仅凭时间猜测它已被基准覆盖。
        if self
            .wallet
            .latest
            .get(&key)
            .is_some_and(|last| time <= *last)
        {
            return false;
        }
        if self
            .wallet
            .projected_at
            .get(&key)
            .is_some_and(|last| time < *last)
        {
            return false;
        }
        self.wallet.projected_at.insert(key.clone(), time);
        let index = self.wallet_leg(&key);
        let old = self.wallet_amount(index);
        let mut next = old + change;
        if next.abs() <= 1e-12 {
            next = 0.;
        }
        if next != 0. && key.1.is_some_and(|long| long != (next > 0.)) {
            return false;
        }
        let basis = index.and_then(|i| self.book.legs[i].position.average(Some(1.)));
        let entry = if old == 0. {
            Some(price)
        } else if old * change > 0. {
            basis.map(|v| (old * v + change * price) / next)
        } else {
            if rate > 0. && self.wallet.balances.get(&asset).is_none_or(|b| b.1 < time) {
                let profit = self
                    .wallet
                    .unsettled
                    .entry((asset.clone(), time))
                    .or_insert(Some(0.));
                *profit = (*profit).zip(basis).map(|(sum, v)| {
                    sum + old.signum() * old.abs().min(change.abs()) * (price - v) * rate
                });
            }
            if next * old > 0. {
                basis
            } else {
                Some(price)
            }
        };
        self.set_wallet_leg(index, key.0, next, entry, asset);
        self.projected = true;
        true
    }
}

pub type WalletSnapshot = (
    HashMap<String, (f64, i64)>,
    String,
    HashMap<String, crate::assets::Index>,
    HashMap<String, f64>,
    Option<HashSet<String>>,
    HashSet<String>,
);
pub type WalletFunds = (f64, f64, (String, f64), Option<u64>, Option<(f64, String)>);
pub type BalanceUpdate = (String, f64);
// 原生持仓、浮盈、持仓更新时间、名义金额、展示字段。
pub type WalletDetail = (WalletRow, f64, Option<i64>, f64);

impl Resident {
    pub fn wallet_snapshot(
        &mut self,
        (mut wallet, currency, indices, display, contributing, incremental): WalletSnapshot,
        (equity, available, observed, generation, native): WalletFunds,
        details: Vec<WalletDetail>,
        revision: u64,
        (execution, refresh): (Option<String>, bool),
    ) -> LedgerResult<bool> {
        if revision != self.account.revision {
            // @summary 查询期间账本版本由 {revision} 变为 {current}，未安装钱包快照，请重新核对
            trace!(revision, current = self.account.revision);
            return Ok(false);
        }
        if !refresh && self.execution().is_some() {
            // @summary 正在调仓，未安装钱包快照，请在调仓结束后核对
            trace!(revision);
            return Ok(false);
        }
        if refresh {
            self.require_execution(execution.as_deref())?;
            if !self.readable(None) || !self.has_basis() {
                return Err(invalid("账户持仓与成交尚未核清，禁止刷新钱包"));
            }
        }
        let rates = crate::wallet::Rates {
            display,
            contributing,
            incremental,
        };
        rates.validate(&currency)?;
        if !equity.is_finite()
            || !available.is_finite()
            || native.as_ref().is_some_and(|(amount, unit)| {
                !amount.is_finite() || unit.is_empty() || available != 0.
            })
        {
            return Err(invalid("钱包资金无效"));
        }
        let cash = (equity, available);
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
        for (row, pnl, time, notional) in details {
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
            metadata.push(((symbol.clone(), Some(long)), value));
            rows.push(row);
        }
        if !market.is_finite() {
            return Err(invalid("钱包估值无效"));
        }
        if !balance.is_finite() {
            return Err(invalid("钱包观测无效"));
        }
        if refresh {
            // 执行中的资金刷新不重建持仓、冻结与委托归属。整户数量必须先与实时账本对齐。
            let live = self.account.live.as_mut().unwrap();
            live.confirm_wallet(&rows, times, balance, cash)?;
        } else if !self.account.sync_wallet(cash, balance, &rows, times) {
            return Err(invalid("钱包快照早于已确认的成交"));
        }
        self.account.revision += 1;
        let live = self.account.live.as_mut().unwrap();
        live.wallet.rates = rates;
        live.wallet.balances = wallet;
        let mut positions = Vec::with_capacity(metadata.len());
        for (key, value) in metadata {
            let index = live
                .wallet_leg(&key)
                .ok_or_else(|| invalid("钱包缺少对应持仓"))?;
            let leg = &live.book.legs[index];
            positions.push((
                key.0,
                leg.sign > 0,
                leg.position.qty,
                crate::resident::quantities(leg).4,
                Some(value),
                leg.position.average(leg.data.unit),
                None,
                leg.data.wallet_asset.clone(),
                Default::default(),
            ));
        }
        let header = (
            cash.0,
            cash.1,
            Some(market),
            currency,
            observed,
            "real".into(),
            (
                String::new(),
                String::new(),
                None,
                None,
                Vec::new(),
                None,
                indices,
                generation,
                true,
                native,
            ),
        );
        let basis = (header, positions);
        if refresh {
            self.session.basis = Some(crate::assets::Basis::new(self.account.revision, basis));
        } else {
            self.install_basis(basis, execution)?;
        }
        Ok(true)
    }

    pub fn wallet_update(
        &mut self,
        updates: &mut Vec<BalanceUpdate>,
        positions: &mut Vec<WalletRow>,
        time: i64,
        order: bool,
    ) -> LedgerResult<bool> {
        let Some(live) = self.account.valid_live() else {
            // 首次同步或重连期间不能应用增量，也不能让在途快照覆盖这次回报。
            self.account.invalidate();
            return Ok(false);
        };
        let mut balance = live.book().balance;
        updates.retain(|(asset, _)| {
            live.wallet.rates.includes(asset)
                && live
                    .wallet
                    .balances
                    .get(asset)
                    .is_none_or(|(_, last)| time >= *last)
        });
        for (asset, value) in updates.iter() {
            let old = live
                .wallet
                .balances
                .get(asset)
                .copied()
                .unwrap_or_default()
                .0;
            if *value != old {
                if !live.wallet.rates.incremental.contains(asset) {
                    return Err(invalid("抵押资产变动待核对"));
                }
                balance += (value - old)
                    * live
                        .wallet
                        .rates
                        .display
                        .get(asset)
                        .ok_or_else(|| invalid("缺少折算价格"))?;
            }
        }
        // 同一个推送可以包含新余额和过时的持仓，分别按资产、品种及持仓侧判断。
        positions.retain(|(s, side, ..)| !live.wallet.stale(&(s.clone(), *side), time));
        if positions.iter().any(|(_, _, amount, _, asset)| {
            *amount != 0. && !live.wallet.rates.display.contains_key(asset)
        }) {
            return Err(invalid("持仓缺少折算价格"));
        }
        if updates.is_empty() && positions.is_empty() {
            return Ok(false);
        }
        if !balance.is_finite()
            || positions.iter().any(|(_, side, amount, price, _)| {
                !amount.is_finite()
                    || (*amount != 0. && side.is_some_and(|long| long != (*amount > 0.)))
                    || (*amount != 0. && price.is_some_and(|v| !v.is_finite() || v <= 0.))
            })
        {
            return Err(invalid("钱包观测无效"));
        }
        // 推送只替换变化行，不改变上次观测的可用资金。
        let live = self.account.live.as_mut().unwrap();
        live.update_wallet(balance, positions, Some((time, order)));
        self.account.revision += 1;
        for (asset, value) in updates.iter() {
            live.wallet
                .unsettled
                .retain(|(currency, stamp), _| currency != asset || *stamp > time);
            live.wallet.balances.insert(asset.clone(), (*value, time));
        }
        live.projected = true;
        Ok(true)
    }
}

// 归零持仓比平仓成交晚写入一毫秒。重复减仓会使账本失效并阻断其余品种。
#[test]
fn wallet_covers_only_unmatched_fills_since_the_previous_observation() {
    let mut wallet = Wallet::default();
    let key = ("A".to_owned(), Some(true));
    wallet.latest.insert(key.clone(), 10);
    wallet.observe(&key, 20, -3.);
    assert!(!wallet.covered(&key, "order", 10, -3.));
    assert!(wallet.covered(&key, "order", 19, -1.));
    assert!(!wallet.covered(&key, "order", 19, -3.));
    assert!(wallet.covered(&key, "order", 19, -2.));
    wallet.latest.insert(key.clone(), 20);
    wallet.observe(&key, 20, -1.);
    assert!(wallet.covered(&key, "order", 19, -1.));
    assert!(!wallet.covered(&key, "order", 19, -1.));
}
