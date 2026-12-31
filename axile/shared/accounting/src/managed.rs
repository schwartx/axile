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

    // 连接恢复逐合约认领，调仓交接整户认领。范围内全部核清后才更新归属。
    pub fn preserve_exits<'a>(
        &mut self,
        symbol: Option<&str>,
        exits: impl IntoIterator<Item = (Key, &'a str, bool, f64)>,
    ) -> LedgerResult<()> {
        let mut verified = std::collections::HashSet::new();
        for (key, intent, long, quantity) in exits {
            let side = if long {
                OrderSide::SellClose
            } else {
                OrderSide::BuyClose
            };
            self.verify_account_order(&key, intent, side, quantity)?;
            if symbol.is_some_and(|s| s != key.0)
                || self.managed_owner(&key).is_some()
                || !verified.insert(key)
            {
                return Err(invalid("保护退出委托归属冲突"));
            }
        }
        for key in &verified {
            self.restore_close(key);
        }
        if let Some(symbol) = symbol {
            self.session.protected_exits.retain(|k| k.0 != symbol);
            self.session.protected_exits.extend(verified);
        } else {
            self.session.protected_exits = verified;
        }
        Ok(())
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
        if self.session.protected_exits.contains(key) {
            return Err(invalid("常驻委托与保护退出委托归属冲突"));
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

    pub(crate) fn bind_direct(
        &mut self,
        symbol: &str,
        owner: &str,
        unit_cost: f64,
        band: Option<BasePosition>,
        max_position: f64,
    ) -> LedgerResult<()> {
        let r = self
            .session
            .execution
            .reservations
            .get_mut(symbol)
            .ok_or_else(|| runtime("自主委托占用已失效"))?;
        let side = r.direct().ok_or_else(|| invalid("缺少常驻委托方向"))?;
        r.managed = Some(Managed {
            preserve: true,
            owner: owner.into(),
            side,
            unit_cost,
            band,
            max_position,
        });
        let ticket = r.token;
        self.check_reservation(symbol, ticket).map(drop)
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

    /// 已持仓保护扣除尚未成交的减仓。附单时 quantity 为零，要求本次新开全部属于增量。
    pub fn check_increment(&self, symbol: &str, target: f64, quantity: f64) -> LedgerResult<()> {
        let (net, ..) = self
            .reconciled_position(symbol)
            .ok_or_else(|| runtime("增强合约尚未核清"))?;
        let mut available = (net - target) * target.signum();
        for key in self.session.active_keys().filter(|k| k.0 == symbol) {
            let order = self
                .session
                .managed
                .get(key)
                .ok_or_else(|| runtime("同合约存在其他来源的委托"))?;
            if order.side.closing() {
                available -= self.managed_remaining(key);
            }
        }
        if available + 1e-9 < quantity {
            return Err(invalid("增强保护不能占用底仓或补回底仓的开仓单"));
        }
        Ok(())
    }

    pub fn sending_on(&self, symbol: &str) -> bool {
        self.session.execution.reservations.contains_key(symbol)
    }
}
