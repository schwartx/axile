//! 钱包推送只替换变化的方向。用相邻观测、方向和数量核对先到的绝对持仓。
use crate::resident::{invalid, LedgerResult};
use crate::{Holding, Leg, LiveLedger, Position, Snapshot};
use std::collections::HashMap;

pub type WalletRow = (String, Option<bool>, f64, Option<f64>, String);
pub type WalletKey = (String, Option<bool>);

#[derive(Default)]
pub(crate) struct Rates {
    pub multi: bool,
    pub display: HashMap<String, f64>,
}

impl Rates {
    pub(crate) fn from_snapshot(
        multi: bool,
        indices: HashMap<String, f64>,
        ask: Option<f64>,
        equity: f64,
        available: f64,
    ) -> LedgerResult<(Self, (f64, f64))> {
        let usdt = indices.get("USDT").copied();
        if indices.values().any(|v| !v.is_finite() || *v <= 0.)
            || ask.is_some_and(|v| !v.is_finite() || v <= 0.)
        {
            return Err(invalid("钱包估值折算价格无效"));
        }
        if usdt.is_none() && (multi || !indices.is_empty()) {
            return Err(invalid("USDTUSD: missing reference valuation"));
        }
        let index = usdt.unwrap_or(1.);
        let mut display = HashMap::from([("USDT".to_owned(), 1.)]);
        for (asset, value) in indices {
            let rate = value / index;
            if !rate.is_finite() || rate <= 0. {
                return Err(invalid("钱包估值折算价格无效"));
            }
            display.insert(asset, rate);
        }
        let cash = if multi {
            // 无有效买入汇率时可用资金不可知，按零可用输出，原始值保留在观测中。
            (equity / index, ask.map_or(0., |v| available / v))
        } else {
            (equity, available)
        };
        if !cash.0.is_finite() || !cash.1.is_finite() || !available.is_finite() {
            return Err(invalid("钱包资金无效"));
        }
        Ok((Self { multi, display }, cash))
    }

    // 非联合钱包仍展示其他计价币的市值与浮盈。
    pub fn includes(&self, asset: &str) -> bool {
        self.multi || asset == "USDT"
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

    fn observe(&mut self, key: &WalletKey, through: i64, delta: f64) {
        if delta.abs() <= 1e-12 {
            return;
        }
        let after = self
            .latest
            .get(key)
            .max(self.projected_at.get(key))
            .copied()
            .unwrap_or_default();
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

    fn covered(&mut self, key: &WalletKey, time: i64, change: f64) -> bool {
        let Some(changes) = self.ahead.get_mut(key) else {
            return false;
        };
        let Some(i) = changes.iter().position(|c| {
            (time == c.through || (time > c.after && time < c.through))
                && c.remaining * change > 0.
                && change.abs() <= c.remaining.abs() + 1e-12
        }) else {
            return false;
        };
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
        self.latest.get(key).is_some_and(|last| time < *last)
            || self.projected_at.get(key).is_some_and(|last| time < *last)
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
        if !balance.is_finite() || !cash.1.is_finite() {
            return Err(invalid("钱包观测无效"));
        }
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
            } else if times.get(&key).is_none_or(|t| self.wallet.latest.get(&key) != Some(t))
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
        self.cache.clear();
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
        } else {
            self.book.legs.push(leg);
            self.index_last();
        }
        self.attach_freeze(&symbol, sign);
    }

    pub fn update_wallet(
        &mut self,
        balance: f64,
        changes: Vec<WalletRow>,
        update: Option<(i64, bool)>,
    ) {
        self.book.balance = balance;
        self.cache.clear();
        for (symbol, side, amount, entry, asset) in changes {
            let key = (symbol, side);
            let index = self.wallet_leg(&key);
            if let Some((time, order)) = update {
                let delta = amount - self.wallet_amount(index);
                if order {
                    self.wallet.observe(&key, time, delta);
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
        self.wallet.unsettled.clear();
        self.wallet.projected_at.clear();
        true
    }

    pub(crate) fn wallet_fill(
        &mut self,
        key: WalletKey,
        time: i64,
        change: f64,
        price: f64,
        asset: String,
    ) -> bool {
        if !self.wallet.rates.display.contains_key(&asset) {
            return false;
        }
        let rate = self.wallet.rates.contribution(&asset);
        if self.wallet.covered(&key, time, change) {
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
        self.cache.clear();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 归零持仓比平仓成交晚写入一毫秒。重复减仓会使账本失效并阻断其余品种。
    #[test]
    fn wallet_covers_only_unmatched_fills_since_the_previous_observation() {
        let mut wallet = Wallet::default();
        let key = ("A".to_owned(), Some(true));
        wallet.latest.insert(key.clone(), 10);
        wallet.observe(&key, 20, -3.);
        assert!(!wallet.covered(&key, 10, -3.));
        assert!(wallet.covered(&key, 19, -1.));
        assert!(!wallet.covered(&key, 19, -3.));
        assert!(wallet.covered(&key, 19, -2.));
        assert!(!wallet.covered(&key, 19, -1.));
    }
}
