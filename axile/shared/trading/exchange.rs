use crate::{market::sweep, Quote, Side, SCALE};
use anyhow::{ensure, Context, Result};
use serde::Serialize;
use std::collections::BTreeMap;
/// 虚拟交易所委托。账户账本通过回报独立核对交易所事实。
#[derive(Clone, Debug, Serialize)]
pub struct Order {
    pub id: String,
    pub price: i64,
    pub quantity: i64,
    pub remaining: i64,
    pub filled_value: i64,
    #[serde(skip)]
    remainder: i64,
    pub status: String,
    pub created_at_us: i64,
    pub updated_at_us: i64,
}

impl Order {
    /// 原始价量积，均价只在除以实际成交量时换算精度。
    pub fn filled_product(&self) -> i128 {
        i128::from(self.filled_value) * i128::from(SCALE) + i128::from(self.remainder)
    }

    // 现金和费用按订单累计结算。本次只记与上次的差额，冻结剩量也走同一计算。
    fn settlement(&self, price: i64, quantity: i64, ppm: u32) -> Result<(i64, i64, i64)> {
        let product = self.filled_product() + i128::from(price) * i128::from(quantity);
        let total = i64::try_from(product / i128::from(SCALE)).context("订单金额溢出")?;
        let fees = fee(total, ppm)? - fee(self.filled_value, ppm)?;
        Ok((
            total - self.filled_value,
            fees,
            (product % i128::from(SCALE)) as i64,
        ))
    }

    fn reserve(&self, ppm: u32) -> Result<i128> {
        let (amount, fees, _) = self.settlement(self.price, self.remaining, ppm)?;
        Ok(i128::from(amount) + i128::from(fees))
    }
}

pub struct Fill {
    pub order: Order,
    pub price: i64,
    pub quantity: i64,
    pub fee: i64,
    pub cash: i64,
    pub position: i64,
}

/// 单品种现金账户，金额、价格与数量以 SCALE 定点表示。
pub struct Exchange {
    side: Side,
    tick: i64,
    step: i64,
    fee_ppm: u32,
    pub cash: i64,
    pub position: i64,
    pub filled: i64,
    pub fees: i64,
    quote: Option<Quote>,
    orders: BTreeMap<String, Order>,
    history: BTreeMap<String, Order>,
    next_order: u64,
}
impl Exchange {
    pub fn new(
        side: Side,
        tick: i64,
        step: i64,
        fee_ppm: u32,
        cash: i64,
        position: i64,
    ) -> Result<Self> {
        ensure!(tick > 0 && step > 0, "无效最小价位或数量步长");
        ensure!(
            cash >= 0 && position >= 0 && fee_ppm <= 100_000,
            "现金账户或费用配置无效"
        );
        ensure!(
            [tick, step, cash, position]
                .into_iter()
                .all(|v| v <= 9_007_199_254_740_991),
            "配置数值超出安全整数范围"
        );
        Ok(Self {
            side,
            tick,
            step,
            fee_ppm,
            cash,
            position,
            filled: 0,
            fees: 0,
            quote: None,
            orders: BTreeMap::new(),
            history: BTreeMap::new(),
            next_order: 0,
        })
    }
    pub fn update(&mut self, quote: Quote) {
        self.quote = Some(quote);
    }
    pub fn pending(&self) -> i64 {
        self.orders.values().map(|o| o.remaining).sum()
    }
    pub fn order(&self, id: &str) -> Option<&Order> {
        self.orders.get(id).or_else(|| self.history.get(id))
    }
    pub fn pending_orders(&self) -> Vec<Order> {
        self.orders.values().cloned().collect()
    }
    pub fn available_position(&self) -> i64 {
        if self.side == Side::Sell {
            self.position - self.pending()
        } else {
            self.position
        }
    }
    pub fn available_cash(&self) -> Result<i64> {
        if self.side == Side::Sell {
            return Ok(self.cash);
        }
        let reserved = self
            .orders
            .values()
            .try_fold(0i128, |sum, o| -> Result<i128> {
                Ok(sum + o.reserve(self.fee_ppm)?)
            })?;
        Ok((i128::from(self.cash) - reserved).max(0) as i64)
    }

    pub fn submit(
        &mut self,
        now: i64,
        quantity: i64,
        price: i64,
        fresh: bool,
    ) -> Result<(Order, Option<&'static str>)> {
        ensure!(
            quantity > 0 && quantity % self.step == 0,
            "委托数量不符合步长"
        );
        ensure!(
            price > 0 && price <= 9_007_199_254_740_991 && price % self.tick == 0,
            "委托价格不符合精度或范围"
        );
        self.next_order += 1;
        let id = format!("order-{:010}", self.next_order);
        let mut order = Order {
            id: id.clone(),
            price,
            quantity,
            remaining: quantity,
            filled_value: 0,
            remainder: 0,
            status: "PENDING".into(),
            created_at_us: now,
            updated_at_us: now,
        };
        let cost = order.reserve(self.fee_ppm)?;

        let rejected = if !fresh || self.quote.is_none() {
            Some("报价缺失或过期")
        } else if self.side == Side::Sell && quantity > self.available_position() {
            Some("可平持仓不足")
        } else if self.side == Side::Buy && cost > i128::from(self.available_cash()?) {
            Some("可用现金不足")
        } else {
            None
        };
        if rejected.is_some() {
            order.status = "REJECTED".into();
            self.history.insert(id, order.clone());
        } else {
            self.orders.insert(id, order.clone());
        }
        Ok((order, rejected))
    }
    pub fn cancel(&mut self, id: &str, now: i64) -> Option<Order> {
        let mut order = self.orders.remove(id)?;
        order.status = "CANCELED".into();
        order.updated_at_us = now;
        self.history.insert(id.into(), order.clone());
        Some(order)
    }
    pub fn match_orders(&mut self, now: i64) -> Result<Vec<Fill>> {
        let mut fills = Vec::new();
        let Some(quote) = self.quote.as_mut() else {
            return Ok(fills);
        };
        let buy = self.side == Side::Buy;
        let mut ids = self.orders.keys().cloned().collect::<Vec<_>>();
        ids.sort_by(|a, b| {
            let p = self.orders[a].price.cmp(&self.orders[b].price);
            (if buy { p.reverse() } else { p }).then(a.cmp(b))
        });
        for id in ids {
            let order = self.orders.get_mut(&id).unwrap();
            let levels = if buy {
                &mut quote.asks
            } else {
                &mut quote.bids
            };

            let depth = levels.iter().map(|[p, q]| (*p, *q / self.step));
            let plan = sweep(
                depth,
                order.remaining / self.step,
                (!buy).then_some(order.price),
                buy.then_some(order.price),
            );
            for (i, n) in plan {
                let level = &mut levels[i];
                let price = level[0];
                // 报单时已足额冻结全部剩量，成交价不高于买入限价。
                let quantity = n * self.step;
                if quantity == 0 {
                    continue;
                }
                ensure!(value(price, quantity)? > 0, "成交金额低于现金精度");
                let (amount, fees, remainder) = order.settlement(price, quantity, self.fee_ppm)?;
                let cash = i64::try_from(if buy {
                    i128::from(self.cash) - i128::from(amount) - i128::from(fees)
                } else {
                    i128::from(self.cash) + i128::from(amount) - i128::from(fees)
                })?;
                let position = if buy {
                    self.position.checked_add(quantity)
                } else {
                    self.position.checked_sub(quantity)
                }
                .context("持仓溢出")?;
                ensure!(
                    (0..=9_007_199_254_740_991).contains(&cash)
                        && (0..=9_007_199_254_740_991).contains(&position),
                    "现金账户或安全整数约束失败"
                );
                self.cash = cash;
                self.position = position;
                level[1] -= quantity;
                order.remaining -= quantity;
                order.updated_at_us = now;
                order.filled_value += amount;
                order.remainder = remainder;
                order.status = if order.remaining == 0 {
                    "FILLED"
                } else {
                    "PARTIALLY_FILLED"
                }
                .into();
                self.filled += quantity;
                self.fees = self.fees.checked_add(fees).context("费用溢出")?;

                fills.push(Fill {
                    order: order.clone(),
                    price,
                    quantity,
                    fee: fees,
                    cash: self.cash,
                    position: self.position,
                });
            }
            if order.remaining == 0 {
                self.history
                    .insert(id.clone(), self.orders.remove(&id).unwrap());
            }
        }
        Ok(fills)
    }
}
pub(crate) fn value(price: i64, quantity: i64) -> Result<i64> {
    Ok(i64::try_from(
        i128::from(price) * i128::from(quantity) / i128::from(SCALE),
    )?)
}
fn fee(amount: i64, ppm: u32) -> Result<i64> {
    Ok(i64::try_from(
        (i128::from(amount) * i128::from(ppm) + 999_999) / 1_000_000,
    )?)
}
