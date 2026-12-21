use crate::{
    activity::{OrderRow, TradeRow},
    resident::{Key, LedgerResult, Resident, TradeTerms},
};

impl Resident {
    // 柜台号可能先到，客户委托号才是主键。仅在编号变化时替换原始回报。
    fn stock_alias(
        &mut self,
        symbol: &str,
        id: &str,
        client: &str,
        exchange: &str,
    ) -> LedgerResult<Option<String>> {
        if client.is_empty() && exchange.is_empty() {
            return Ok(None);
        }
        let canonical = self.client_order_id(symbol.into(), client.into(), exchange.into())?;
        Ok((canonical != id).then_some(canonical))
    }

    pub fn stock_order(
        &mut self,
        row: &OrderRow,
        sampled: Option<String>,
    ) -> LedgerResult<(Option<OrderRow>, bool)> {
        let ((symbol, id), _, info, _) = row;
        let updated = self
            .stock_alias(symbol, id, &info.client_order_id, &info.exchange_order_id)?
            .map(|id| {
                let mut order = row.clone();
                order.0 .1 = id;
                order
            });
        let accepted = match sampled {
            Some(time) => self.accept_report(
                updated.as_ref().unwrap_or(row).clone(),
                None,
                false,
                false,
                None,
                time,
            )?,
            None => false,
        };
        Ok((updated, accepted))
    }

    pub fn stock_trade(
        &mut self,
        row: &TradeRow,
        live: bool,
    ) -> LedgerResult<(Option<TradeRow>, bool)> {
        let (key, fill, info, _) = row;
        let updated = self
            .stock_alias(
                &key.0,
                &fill.0,
                &info.client_order_id,
                &info.exchange_order_id,
            )?
            .map(|id| {
                let mut trade = row.clone();
                trade.1 .0 = id;
                trade
            });
        let deliver = !live
            || self.record_trade(
                updated.as_ref().unwrap_or(row).clone(),
                TradeTerms::Instrument {
                    unit: Some(1.),
                    cash_stock: true,
                    require_close_split: false,
                },
                None,
            )?;
        Ok((updated, deliver))
    }

    // 整批查询中的别名登记完毕后，才能按委托号筛选成交。
    pub fn stock_trade_filter(
        &mut self,
        (symbol, id): Key,
    ) -> LedgerResult<impl Fn(&TradeRow) -> bool> {
        let canonical = self.client_order_id(symbol.clone(), String::new(), id)?;
        Ok(move |(key, fill, _, _): &TradeRow| key.0 == symbol && fill.0 == canonical)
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
                .brokers
                .stock_ticks
                .get(&symbol)
                .is_none_or(|t| timestamp >= t.1)
        {
            self.brokers
                .stock_ticks
                .insert(symbol, (price, timestamp, stamp));
        }
    }
}

const EXCHANGES: [(&str, &str); 3] = [("SH", "SHSE"), ("SZ", "SZSE"), ("BJ", "BJSE")];

pub struct Symbol<'a> {
    code: &'a str,
    exchange: &'static str,
    native: &'static str,
}

impl<'a> Symbol<'a> {
    pub fn parse(raw: &'a str) -> Option<Self> {
        let (left, right) = raw.split_once('.')?;
        for (exchange, native) in EXCHANGES {
            let code = if left == native {
                right
            } else if right == exchange {
                left
            } else {
                continue;
            };
            if code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit()) {
                return Some(Self {
                    code,
                    exchange,
                    native,
                });
            }
        }
        None
    }
    pub fn gm(&self) -> String {
        format!("{}.{}", self.native, self.code)
    }
    pub fn axile(&self) -> String {
        format!("{}.{}", self.code, self.exchange)
    }
}
