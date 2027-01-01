//! 常驻订单跨越一次执行的起止。只豁免已经核清身份的具体订单，不能豁免整个合约。
use crate::{
    activity::{Order, OrderOffset, Shared, BUY, SELL},
    engine::OrderSide,
    execution::BasePosition,
    order_state::{FinishReason, OrderState},
    resident::{invalid, runtime, Key, LedgerResult, Resident},
    session::Fill,
};
// 同一委托实体只追加已去重的成交。替换实体、重启或补查缺口后按身份重核。
#[derive(Clone)]
pub struct FillCursor {
    order: Shared<Order>,
    count: usize,
    traded: f64,
}

impl PartialEq for FillCursor {
    fn eq(&self, other: &Self) -> bool {
        self.count == other.count && self.order.same(&other.order)
    }
}

// 只交付已核清的增量。仍有占用时即使余量为零也必须等待终态。
pub struct Settlement {
    pub fills: Vec<(String, Fill)>,
    pub outstanding: Option<f64>,
    pub failed: bool,
}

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
        row: &Order,
        owner: &str,
        side: OrderSide,
        quantity: f64,
    ) -> LedgerResult<()> {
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
        Ok(())
    }

    /// 与重连认领使用同一份身份验证。累计量、成交明细或委托回报有缺口时不能分配成交。
    pub fn confirmed_order<'a>(
        &self,
        key: &Key,
        owner: &str,
        side: OrderSide,
        quantity: f64,
        cursor: &mut Option<FillCursor>,
        credited: impl Iterator<Item = (&'a str, f64, f64)>,
    ) -> LedgerResult<Option<Settlement>> {
        let previous = cursor.take();
        let Some(entity) = self.session.present_order(key) else {
            return Ok(None);
        };
        let order = entity.read();
        let mut prior = std::collections::HashMap::new();
        let (start, mut traded) = match previous {
            Some(c) if c.order.same(entity) && c.count <= order.fills.len() => (c.count, c.traded),
            _ => {
                prior.extend(credited.map(|(id, n, p)| (id, (n, p))));
                (0, 0.)
            }
        };
        // 主单用原始授权量。退出仅保留未核销份额，需加回已核销的逐笔。
        let applied = if !side.closing() {
            0.
        } else if start == 0 {
            prior.values().map(|v| v.0).sum()
        } else {
            traded
        };
        let fresh = &order.fills[start..];
        for (_, trade) in fresh {
            traded += trade.read().fields.2;
        }
        let view = order.state.view(order.info.volume, traded);
        if view.gap.is_some() {
            return Ok(None);
        }
        self.verify_account_order(key, &order, owner, side, quantity + applied)?;
        let mut delta = Vec::new();
        for ((_, day, exchange, id), entity) in fresh {
            let trade = entity.read();
            let info = &trade.info;
            if trade.fields.0 != key.1
                || id.trim().is_empty()
                || info.weak_identity
                || !info.direction.is_empty() && info.direction != order.info.direction
            {
                return Err(invalid("成交归属或方向未核清"));
            }
            let id = format!("{day}/{exchange}/{id}");
            match prior.remove(id.as_str()) {
                Some(old) if old != (trade.fields.2, trade.fields.3) => {
                    return Err(invalid("同一成交回报内容冲突"))
                }
                Some(_) => (),
                None => delta.push((id, trade.fields.clone())),
            }
        }
        if !prior.is_empty() {
            if !order.terminal() {
                return Ok(None);
            }
            return Err(invalid("核销过的成交不在账户逐笔中"));
        }
        if !order.terminal() && !order.fills.is_empty() {
            *cursor = Some(FillCursor {
                order: entity.clone(),
                count: order.fills.len(),
                traded,
            });
        }
        Ok(Some(Settlement {
            fills: delta,
            outstanding: (!order.terminal()).then_some(view.remaining),
            failed: matches!(
                order.state,
                OrderState::Finished(FinishReason::Rejected | FinishReason::Expired, _)
            ),
        }))
    }

    pub fn restore_managed(
        &mut self,
        key: &Key,
        owner: &str,
        side: OrderSide,
        quantity: f64,
        unit_cost: f64,
    ) -> LedgerResult<()> {
        let row = self
            .session
            .present(key)
            .ok_or_else(|| runtime("待恢复的账户委托尚未核清"))?;
        self.verify_account_order(key, &row, owner, side, quantity)?;
        let live = !row.terminal();
        let covered = row.effective();
        drop(row);
        if !unit_cost.is_finite() || unit_cost < 0. {
            return Err(invalid("常驻订单单位成本无效"));
        }
        if side.closing() {
            self.restore_close(key);
        } else if live {
            self.session
                .cash_holds
                .entry(key.clone())
                .or_insert(CashHold { unit_cost, covered });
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
                .filter(|o| {
                    o.owner == order.owner
                        || order.band.is_none() && o.side.closing() && o.owner.starts_with("exit:")
                })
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
