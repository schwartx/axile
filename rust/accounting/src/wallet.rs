//! 钱包推送只替换变化的方向。用同一交易时间、方向和数量核对先到的绝对持仓。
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
    ahead: HashMap<(WalletKey, i64), f64>,
}

impl Wallet {
    pub(crate) fn stale(&self, key: &WalletKey, time: i64) -> bool {
        self.latest.get(key).is_some_and(|last| time < *last)
            || self.projected_at.get(key).is_some_and(|last| time < *last)
    }
}

impl LiveLedger {
    fn wallet_leg(&self, key: &WalletKey) -> Option<usize> {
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
            position: Position::from_snapshot(
                Snapshot {
                    qty: amount.abs(),
                    today: 0.,
                    cost: entry.map(|v| amount.abs() * v),
                    previous_settlement: None,
                    price: entry,
                    profit: None,
                },
                sign,
            ),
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
                if order && delta.abs() > 1e-12 {
                    *self.wallet.ahead.entry((key.clone(), time)).or_default() += delta;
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
                if delta.abs() > 1e-12 {
                    *self.wallet.ahead.entry((key, *time)).or_default() += delta;
                }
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
        let stamp = (key.clone(), time);
        if let Some(ahead) = self.wallet.ahead.get_mut(&stamp) {
            if *ahead * change <= 0. || change.abs() > ahead.abs() + 1e-12 {
                return false;
            }
            *ahead -= change;
            if ahead.abs() <= 1e-12 {
                self.wallet.ahead.remove(&stamp);
            }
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
