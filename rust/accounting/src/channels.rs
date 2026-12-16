//! 渠道只传入协议字段。交易日身份、余额增量与审计推进由账户管理。
use crate::{
    resident::{invalid, LedgerResult, Resident},
    WalletKey, WalletRow,
};
use std::collections::{HashMap, HashSet};

pub type Identity = (String, String, String);
pub type Price = (f64, f64, Option<String>);
pub type BalanceUpdate = (String, f64, Option<f64>);

#[derive(Default)]
pub struct Channels {
    exchange: HashMap<Identity, String>,
    ambiguous: HashSet<Identity>,
    pub restored: HashSet<String>,
    pub unresolved: HashSet<Identity>,
    wallet: HashMap<String, f64>,
    balance: f64,
    pub timestamp: i64,
    pub prices: HashMap<String, Price>,
    pub day: String,
}

impl Channels {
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
    pub fn pending(&mut self, key: Identity, pending: bool) {
        if pending {
            self.unresolved.insert(key);
        } else {
            self.unresolved.remove(&key);
        }
    }
    pub fn blocked(&self) -> bool {
        !self.restored.is_empty() || !self.ambiguous.is_empty() || !self.unresolved.is_empty()
    }
    pub fn price(
        &mut self,
        symbol: String,
        day: String,
        snapshot: Option<Price>,
        quote: Option<Price>,
        closed: bool,
        limit: f64,
        fresh: bool,
    ) -> Option<Price> {
        if self.day != day {
            self.prices.clear();
            self.day = day;
        }
        let current = self.prices.get(&symbol);
        let mut last = current;
        if !fresh {
            if let Some(base) = snapshot
                .as_ref()
                .filter(|p| p.1 <= limit && last.is_none_or(|old| p.1 > old.1))
            {
                last = Some(base)
            }
        }
        if let Some(q) = quote.as_ref().filter(|q| {
            fresh || (closed && q.1 > 0. && q.1 <= limit && last.is_none_or(|old| q.1 >= old.1))
        }) {
            last = Some(q)
        }
        let price = last.cloned()?;
        if current != Some(&price) {
            self.prices.insert(symbol, price.clone());
        }
        (closed || fresh).then_some(price)
    }
}

impl Resident {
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
            self.channels.wallet = wallet;
            self.channels.balance = balance;
            self.channels.timestamp = 0;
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
        if time < self.channels.timestamp {
            return Ok(false);
        }
        let mut balance = self.channels.balance;
        let mut wallet = self.channels.wallet.clone();
        for (asset, value, rate) in updates {
            let delta = value - wallet.get(&asset).copied().unwrap_or_default();
            if delta != 0. {
                if !matches!(asset.as_str(), "USDT" | "USDC") {
                    return Err(invalid("抵押资产变动待核对"));
                }
                balance += delta * rate.ok_or_else(|| invalid("缺少折算价格"))?;
                wallet.insert(asset, value);
            }
        }
        self.sync_wallet(balance, positions, None, order.then_some(time), None, None)?;
        self.channels.wallet = wallet;
        self.channels.balance = balance;
        self.channels.timestamp = time;
        Ok(true)
    }
}

// 审计线程可在断开后排空，保留本连接的归属。Python 仅持有对应 sink 和序号生成器。
pub type Origin = (String, i64, String, Option<String>);
#[derive(Default)]
pub struct Audit {
    pub origins: HashMap<String, Origin>,
    pub pending: HashMap<String, f64>,
    written: HashMap<String, f64>,
}
impl Audit {
    pub fn register(&mut self, id: String, origin: Origin) {
        self.written.remove(&id);
        self.origins.insert(id, origin);
    }
    pub fn discard(&mut self, id: &str) {
        self.written.remove(id);
        self.origins.remove(id);
    }
    pub fn enqueue(&mut self, id: String, symbol: &str, filled: f64) -> bool {
        let Some(origin) = self.origins.get(&id) else {
            return false;
        };
        if origin.3.as_deref().is_some_and(|s| s != symbol)
            || self.pending.get(&id).is_some_and(|q| filled <= *q)
            || self.written.get(&id).is_some_and(|q| filled <= *q)
        {
            return false;
        }
        self.pending.insert(id, filled);
        true
    }
    pub fn finish(&mut self, id: String, filled: f64, volume: f64, written: bool) -> bool {
        if self.pending.get(&id) == Some(&filled) {
            self.pending.remove(&id);
        }
        if written && filled >= volume {
            self.discard(&id);
            return true;
        }
        if written {
            self.written.insert(id, filled);
        }
        false
    }
}
