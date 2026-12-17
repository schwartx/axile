//! Owned allowlist: the writer must never retain a Python object or raw broker payload.
use super::*;
use axile_accounting::session::FillKey;
use serde::Serializer;

#[derive(Serialize)]
#[serde(untagged)]
pub(in crate::accounting) enum Fact {
    Channel(Value),
    Ledger {
        source: &'static str,
        sync_generation: u64,
        #[serde(flatten)]
        input: Input,
    },
}

#[derive(Serialize)]
#[serde(untagged)]
pub(in crate::accounting) enum Input {
    Order(Order),
    Trade(Trade),
    Orders {
        orders: Vec<Order>,
        scope_complete: bool,
        details: Coverage,
    },
    Account {
        positions: Vec<Position>,
        assets: Funds,
        scope_complete: bool,
        details: Balances,
    },
    Missing {
        symbol: String,
        order_id: String,
        status: &'static str,
        confirmed_book: bool,
        details: Coverage,
    },
}

#[derive(Serialize)]
pub(in crate::accounting) struct Coverage {
    watermark: Option<u64>,
    queried: bool,
    drop_missing: bool,
    symbol: Option<String>,
}
#[derive(Serialize)]
pub(in crate::accounting) struct Order {
    symbol: String,
    order_id: String,
    execution_id: Option<String>,
    client_order_id: String,
    direction: String,
    order_type: String,
    quantity: f64,
    price: f64,
    status: &'static str,
    filled_quantity: f64,
    remaining_quantity: f64,
    average_price: f64,
    offset: String,
    position_side: String,
    confirmed_book: bool,
    phase: &'static str,
    details: Coverage,
}
#[derive(Serialize)]
pub(in crate::accounting) struct Trade {
    #[serde(skip_serializing_if = "Option::is_none")]
    execution_id: Option<String>,
    symbol: String,
    trade_id: String,
    order_id: String,
    client_order_id: String,
    quantity: f64,
    price: f64,
    direction: String,
    position_side: String,
    offset: String,
    fee: Option<f64>,
    fee_currency: String,
    identity_quality: &'static str,
    trade_key: Option<TradeKey>,
}
struct TradeKey(FillKey);
impl Serialize for TradeKey {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let key = serde_json::to_string(&self.0).map_err(serde::ser::Error::custom)?;
        s.serialize_str(&key)
    }
}
#[derive(Serialize)]
pub(in crate::accounting) struct Position {
    symbol: String,
    position_side: &'static str,
    quantity: f64,
    available_quantity: Option<f64>,
    today_quantity: Option<f64>,
    frozen_quantity: Option<f64>,
}
#[derive(Serialize)]
pub(in crate::accounting) struct Funds {
    available_cash: Option<f64>,
}
#[derive(Serialize)]
pub(in crate::accounting) struct Balances {
    total_asset: Option<f64>,
    balances: Vec<(String, f64)>,
    revision: Option<u64>,
}

fn status(value: &str) -> &'static str {
    match value {
        activity::PENDING => "pending",
        activity::SUBMITTED => "working",
        activity::PARTIALLY_FILLED => "partially_filled",
        activity::FILLED => "filled",
        activity::CANCELED => "canceled",
        activity::REJECTED => "rejected",
        activity::EXPIRED => "expired",
        _ => "unknown",
    }
}

// Charge before copying, including collection storage. Fail only this recording.
pub(in crate::accounting) struct Snapshot<'a> {
    pub policy: &'a mut axile_replay::CapturePolicy,
    pub bytes: usize,
}
impl Snapshot<'_> {
    fn charge(&mut self, n: usize) -> Option<()> {
        self.bytes = self.bytes.checked_add(n)?;
        (self.bytes <= 8 * 1024 * 1024).then_some(())
    }
    fn text(&mut self, s: &str) -> Option<String> {
        if s.len() > 1024 {
            return None;
        }
        self.charge(s.len())?;
        Some(s.to_owned())
    }
    fn symbol(&mut self, s: &str) -> Option<String> {
        self.policy.seed(s).ok()?;
        self.text(s)
    }
    fn row(
        &mut self,
        o: &PyOrder,
        queried: bool,
        watermark: Option<u64>,
        phase: &'static str,
    ) -> Option<Order> {
        let ((symbol, id), f, info, _) = &o.row;
        Some(Order {
            symbol: self.symbol(symbol)?,
            order_id: self.text(id)?,
            execution_id: match o.execution_id.as_deref() {
                Some(id) => Some(self.text(id)?),
                None => None,
            },
            client_order_id: self.text(&info.client_order_id)?,
            direction: self.text(&f.0)?,
            order_type: self.text(&f.1)?,
            quantity: f.2,
            price: f.3,
            status: status(&f.4),
            filled_quantity: f.5,
            remaining_quantity: (f.2 - f.5).max(0.),
            average_price: f.6,
            offset: self.text(&info.offset)?,
            position_side: self.text(&info.position_side)?,
            // A ledger update alone is not proof of a live exchange book.
            confirmed_book: false,
            phase,
            details: Coverage {
                watermark,
                queried,
                drop_missing: false,
                symbol: None,
            },
        })
    }
    pub fn order(&mut self, o: &PyOrder, queried: bool, watermark: Option<u64>) -> Option<Input> {
        Some(Input::Order(self.row(o, queried, watermark, "report")?))
    }
    pub fn submitted(&mut self, o: &PyOrder) -> Option<Input> {
        Some(Input::Order(self.row(o, false, None, "submitted")?))
    }
    pub fn confirm(
        &mut self,
        key: &(String, String),
        row: Option<&PyOrder>,
        watermark: u64,
    ) -> Option<Input> {
        if let Some(o) = row {
            return self.order(o, true, Some(watermark));
        }
        Some(Input::Missing {
            symbol: self.symbol(&key.0)?,
            order_id: self.text(&key.1)?,
            status: "unknown",
            confirmed_book: false,
            details: Coverage {
                watermark: Some(watermark),
                queried: true,
                drop_missing: false,
                symbol: None,
            },
        })
    }
    pub fn orders(
        &mut self,
        rows: &[Py<PyOrder>],
        watermark: u64,
        drop_missing: bool,
        symbol: Option<&str>,
    ) -> Option<Input> {
        self.charge(rows.len().checked_mul(size_of::<Order>())?)?;
        let mut orders = Vec::with_capacity(rows.len());
        for row in rows {
            orders.push(self.row(row.get(), true, Some(watermark), "query")?);
        }
        let symbol = match symbol {
            Some(s) => Some(self.symbol(s)?),
            None => None,
        };
        // Only the request-side token can establish a complete scope.
        Some(Input::Orders {
            orders,
            scope_complete: false,
            details: Coverage {
                watermark: Some(watermark),
                queried: true,
                drop_missing,
                symbol,
            },
        })
    }
    pub fn trade(&mut self, t: &PyTrade, paired: Option<&PyOrder>) -> Option<Input> {
        let ((symbol, day, exchange, id), f, info, _) = &t.row;
        let execution_id = match paired
            .filter(|o| o.row.0 .0 == *symbol && o.row.0 .1 == f.0)
            .and_then(|o| o.execution_id.as_deref())
        {
            Some(id) => Some(self.text(id)?),
            None => None,
        };
        let id = id.trim();
        let stable = !symbol.is_empty() && !id.is_empty() && !id.starts_with("gm-fallback:");
        let key = if stable {
            Some(TradeKey((
                self.text(symbol)?,
                self.text(day)?,
                self.text(exchange)?,
                self.text(id)?,
            )))
        } else {
            None
        };
        Some(Input::Trade(Trade {
            execution_id,
            symbol: self.symbol(symbol)?,
            trade_id: self.text(id)?,
            trade_key: key,
            identity_quality: if stable { "stable" } else { "weak" },
            order_id: self.text(&f.0)?,
            client_order_id: self.text(&info.client_order_id)?,
            quantity: f.2,
            price: f.3,
            direction: self.text(&info.direction)?,
            position_side: self.text(&info.position_side)?,
            offset: self.text(&info.offset)?,
            fee: info.commission,
            fee_currency: self.text(&info.commission_asset)?,
        }))
    }
    pub fn assets(&mut self, basis: &BasisRow) -> Option<Input> {
        let (header, rows) = basis;
        self.charge(rows.len().checked_mul(size_of::<Position>())?)?;
        let mut positions = Vec::with_capacity(rows.len());
        for p in rows {
            positions.push(Position {
                symbol: self.symbol(&p.0)?,
                position_side: if p.1 { "LONG" } else { "SHORT" },
                quantity: p.2,
                available_quantity: Some(p.3),
                today_quantity: p.9 .0 .0,
                frozen_quantity: p.9 .4,
            });
        }
        Some(Input::Account {
            positions,
            scope_complete: true,
            assets: Funds {
                available_cash: Some(header.1),
            },
            details: Balances {
                total_asset: Some(header.0),
                balances: vec![],
                revision: None,
            },
        })
    }
    pub fn cash(&mut self, cash: (f64, f64), revision: u64) -> Option<Input> {
        Some(Input::Account {
            positions: vec![],
            scope_complete: false,
            assets: Funds {
                available_cash: Some(cash.1),
            },
            details: Balances {
                total_asset: Some(cash.0),
                balances: vec![],
                revision: Some(revision),
            },
        })
    }
    pub fn wallet<'a>(
        &mut self,
        funds: Option<(f64, f64)>,
        rows: impl ExactSizeIterator<Item = &'a WalletRow>,
        updates: &[(String, f64)],
    ) -> Option<Input> {
        self.charge(rows.len().checked_mul(size_of::<Position>())?)?;
        self.charge(size_of_val(updates))?;
        let mut positions = Vec::with_capacity(rows.len());
        for row in rows {
            positions.push(Position {
                symbol: self.symbol(&row.0)?,
                position_side: match row.1 {
                    Some(true) => "LONG",
                    Some(false) => "SHORT",
                    None => "NET",
                },
                quantity: row.2,
                available_quantity: None,
                today_quantity: None,
                frozen_quantity: None,
            });
        }
        let mut balances = Vec::with_capacity(updates.len());
        for (asset, value) in updates {
            balances.push((self.text(asset)?, *value));
        }
        Some(Input::Account {
            positions,
            scope_complete: false,
            assets: Funds {
                available_cash: funds.map(|f| f.1),
            },
            details: Balances {
                total_asset: funds.map(|f| f.0),
                balances,
                revision: None,
            },
        })
    }
}
impl Input {
    pub fn topic(&self) -> &'static str {
        match self {
            Self::Order(_) | Self::Missing { .. } => "/order",
            Self::Trade(_) => "/trade",
            Self::Orders { .. } => "/order_set",
            Self::Account { .. } => "/account_observation",
        }
    }
}
