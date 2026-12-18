use crate::{
    resident::{invalid, LedgerResult, Resident},
    WalletRow,
};
use std::collections::{HashMap, HashSet};

pub type WalletSnapshot = (
    HashMap<String, (f64, i64)>,
    String,
    HashMap<String, crate::assets::Index>,
    HashMap<String, f64>,
    Option<HashSet<String>>,
    HashSet<String>,
);
pub type WalletFunds<R = crate::RawPayload> = (f64, f64, (String, f64), R, Option<u64>);
pub type BalanceUpdate = (String, f64);
// 原生持仓、浮盈、持仓更新时间、名义金额、展示字段。
pub type WalletDetail<R = crate::RawPayload> = (WalletRow, f64, Option<i64>, f64, R);

impl Resident {
    pub fn wallet_snapshot(
        &mut self,
        (mut wallet, currency, indices, display, contributing, incremental): WalletSnapshot,
        (equity, available, observed, evidence, generation): WalletFunds,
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
        let rates = crate::wallet::Rates {
            display,
            contributing,
            incremental,
        };
        rates.validate(&currency)?;
        if !equity.is_finite() || !available.is_finite() {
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
            metadata.push(((symbol.clone(), Some(long)), value, fields));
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
        } else {
            if !self.account.sync_wallet(cash, &rows, times) {
                return Err(invalid("钱包快照早于已确认的成交"));
            }
            let live = self.account.live.as_mut().unwrap();
            live.update_wallet(balance, rows, None);
        }
        self.account.revision += 1;
        let live = self.account.live.as_mut().unwrap();
        live.wallet.rates = rates;
        live.wallet.balances = wallet;
        let mut positions = Vec::with_capacity(metadata.len());
        for (key, value, fields) in metadata {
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
                fields,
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
                evidence,
                String::new(),
                String::new(),
                None,
                None,
                Vec::new(),
                None,
                indices,
                generation,
                true,
            ),
        );
        let basis = (header, positions);
        if refresh {
            self.session.basis = Some(crate::assets::Basis::new(self.account.revision, basis));
        } else {
            self.install_basis(basis, execution)?;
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
                if !live.wallet.rates.incremental.contains(&asset) {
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
        if !balance.is_finite()
            || changes.iter().any(|(_, side, amount, price, _)| {
                !amount.is_finite()
                    || (*amount != 0. && side.is_some_and(|long| long != (*amount > 0.)))
                    || (*amount != 0. && price.is_some_and(|v| !v.is_finite() || v <= 0.))
            })
        {
            return Err(invalid("钱包观测无效"));
        }
        let live = self.account.live.as_mut().unwrap();
        live.update_wallet(balance, changes, Some((time, order)));
        self.account.revision += 1;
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
