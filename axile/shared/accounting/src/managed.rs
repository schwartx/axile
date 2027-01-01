//! 常驻订单跨越一次执行的起止。只豁免已经核清身份的具体订单，不能豁免整个合约。
use crate::{
    activity::{OrderOffset, BUY, SELL},
    engine::OrderSide,
    execution::BasePosition,
    resident::{invalid, runtime, Key, LedgerResult, Resident},
};
#[derive(Clone)]
pub(crate) struct Managed {
    pub owner: String,
    pub preserve: bool,
    pub side: OrderSide,
    pub unit_cost: f64,
    pub band: Option<BasePosition>,
    pub max_position: f64,
}

// 已发送但尚未进入可用资金快照的开仓。部分成交把占用从挂单转为成交，
// 只有同一账本接受了新的绝对资金快照，成交部分才可以释放。
pub(crate) struct CashHold {
    pub unit_cost: f64,
    pub covered: f64,
}

impl Resident {
    pub(crate) fn cover_fills(&mut self) {
        self.session.cash_holds.retain(|key, hold| {
            let Some(entity) = self.account.orders.get(key) else {
                return true;
            };
            let row = entity.read();
            hold.covered = row.effective();
            !row.terminal()
        });
    }

    pub fn needs_cash_refresh(&self) -> bool {
        self.session.cash_holds.iter().any(|(key, hold)| {
            self.account
                .orders
                .get(key)
                .is_some_and(|e| e.read().effective() > hold.covered)
        })
    }

    pub(crate) fn managed_remaining(&self, key: &Key) -> f64 {
        self.account.orders.get(key).map_or(0., |entity| {
            let o = entity.read();
            if o.terminal() {
                0.
            } else {
                o.remaining()
            }
        })
    }

    pub fn preserve_managed(&mut self, owners: &[String]) {
        for order in self.session.managed.values_mut() {
            order.preserve = owners.contains(&order.owner);
        }
    }

    pub fn managed_owner(&self, key: &Key) -> Option<&str> {
        self.session.managed.get(key).map(|r| r.owner.as_str())
    }

    // 现货柜台可能只报告买卖。核清原指令后把平仓方向补回同一委托实体，
    // 沿用首次查单的冻结差额，后续成交和撤单仍由回报释放。
    fn restore_close(&mut self, key: &Key) {
        let mut order = self.account.orders[key].write();
        if order.terminal() || order.close.is_some() {
            return;
        }
        let sign = crate::resident::sign(order.info.direction == SELL);
        order.close = Some(sign);
        let frozen = order.frozen();
        drop(order);
        self.account.adjust_frozen(&key.0, sign, frozen, true);
        self.account.revision += 1;
    }

    fn verify_account_order(
        &self,
        key: &Key,
        owner: &str,
        side: OrderSide,
        quantity: f64,
    ) -> LedgerResult<crate::activity::OrderRow> {
        let row = self
            .order(key)
            .ok_or_else(|| runtime("待恢复的账户委托尚未核清"))?;
        let long = side.buy() != side.closing();
        if row.info.direction != if side.buy() { BUY } else { SELL }
            || row
                .info
                .position_side
                .eq_ignore_ascii_case(if long { "SHORT" } else { "LONG" })
            || !crate::execution::same_fill(row.info.volume, quantity)
            || match row.info.order_offset() {
                OrderOffset::Open => side.closing(),
                OrderOffset::Close { .. } => !side.closing(),
                OrderOffset::Unspecified => false,
                OrderOffset::Unknown => true,
            }
            || self.order_execution(key).is_some_and(|id| id != owner)
        {
            return Err(invalid("账户委托身份、方向或数量不符"));
        }
        Ok(row)
    }

    /// 与重连认领使用同一份身份验证。累计量、成交明细或委托回报有缺口时不能分配成交。
    pub fn confirmed_order(
        &self,
        key: &Key,
        owner: &str,
        side: OrderSide,
        quantity: f64,
    ) -> LedgerResult<Option<(&'static str, Vec<crate::activity::TradeRow>)>> {
        let Some(order) = self.session.present(key) else {
            return Ok(None);
        };
        if !order.aligned() {
            return Ok(None);
        }
        let status = order.status();
        let trades = order.trades();
        drop(order);
        let row = self.verify_account_order(key, owner, side, quantity)?;
        if trades.iter().any(|((_, _, _, id), (order, ..), info)| {
            order != &key.1
                || id.trim().is_empty()
                || info.weak_identity
                || !info.direction.is_empty() && info.direction != row.info.direction
        }) {
            return Err(invalid("成交归属或方向未核清"));
        }
        Ok(Some((status, trades)))
    }

    pub fn restore_managed(
        &mut self,
        key: &Key,
        owner: &str,
        side: OrderSide,
        quantity: f64,
        unit_cost: f64,
    ) -> LedgerResult<()> {
        let row = self.verify_account_order(key, owner, side, quantity)?;
        if !unit_cost.is_finite() || unit_cost < 0. {
            return Err(invalid("常驻订单单位成本无效"));
        }
        if side.closing() {
            self.restore_close(key);
        } else if !crate::activity::terminal(&row.status) {
            self.session
                .cash_holds
                .entry(key.clone())
                .or_insert(CashHold {
                    unit_cost,
                    covered: row.filled,
                });
        }
        self.session.managed.insert(
            key.clone(),
            Managed {
                preserve: true,
                owner: owner.into(),
                side,
                unit_cost,
                band: None,
                max_position: 0.,
            },
        );
        Ok(())
    }

    // 限制增强腿只在基准方向内变动。反向锁仓不计作可挪用的底仓。
    pub(crate) fn check_managed(
        &self,
        symbol: &str,
        qty: f64,
        ticket: Option<u64>,
        order: &Managed,
    ) -> LedgerResult<()> {
        let opening = !order.side.closing();
        let buy = order.side.buy();
        let (_, long, short, ..) = self
            .reconciled_position(symbol)
            .ok_or_else(|| runtime("常驻合约尚未核清"))?;
        let mut closing = 0.;
        let mut pending = 0.;
        for key in self.session.active_keys().filter(|k| k.0 == symbol) {
            let old = self
                .session
                .managed
                .get(key)
                .filter(|o| o.owner == order.owner)
                .ok_or_else(|| runtime("同合约存在其他来源的委托"))?;
            if old.side == order.side && !opening {
                closing += self.managed_remaining(key);
            } else if !old.side.closing() {
                pending += self.managed_remaining(key);
            }
        }
        if let Some(base) = order.band {
            let positive = base.net > 0.;
            let inverse = if positive { short } else { long };
            let held = if positive { long } else { short };
            if (buy == opening) != positive
                || !crate::execution::same(inverse, base.opposite)
                || !opening
                    && held - inverse - closing - qty + 1e-9
                        < (base.net.abs() - base.max_reduce).max(0.)
            {
                return Err(runtime("增强委托超出底仓方向或可减仓上限"));
            }
        } else if opening && long + short + pending + qty > order.max_position + 1e-9 {
            return Err(runtime("多空持仓与未成交开仓合计超过策略上限"));
        }
        if opening {
            let cost = order.unit_cost * qty;
            if !cost.is_finite() || cost <= 0. {
                return Err(runtime("无法确认开仓所需资金或保证金"));
            }
            let available = self.cash().ok_or_else(|| runtime("缺少可用资金"))?.1;
            let mut used = cost;
            for (key, hold) in &self.session.cash_holds {
                let o = self
                    .account
                    .orders
                    .get(key)
                    .ok_or_else(|| runtime("在途开仓尚未核清"))?
                    .read();
                let unfilled = if o.terminal() { 0. } else { o.remaining() };
                used += ((o.effective() - hold.covered).max(0.) + unfilled) * hold.unit_cost;
            }
            for p in self.session.execution.reservations.values() {
                if Some(p.token) != ticket
                    && p.opening
                    && !matches!(p.state, crate::execution::SendState::Registered(_))
                {
                    let m = p
                        .managed
                        .as_ref()
                        .ok_or_else(|| runtime("调仓正在报送开仓单，等待资金占用确认"))?;
                    used += m.unit_cost * p.qty;
                }
            }
            if !available.is_finite() || !used.is_finite() || used > available + 1e-9 {
                return Err(runtime("可用资金不足以覆盖在途开仓与本笔保证金"));
            }
        }
        Ok(())
    }
}
