//! Owned allowlist: the writer must never retain a Python object or raw broker payload.
use super::*;
use axile_accounting::session::FillKey;
use serde::Serializer;

pub(super) fn quote(q: &crate::runtime::price::PriceData, received: i64) -> Option<Value> {
    use crate::runtime::price::validation::MAX_AGE;
    let (symbol, last, bids, asks, ..) = q.row.as_ref();
    let volume = q.known_volume();
    let source = if q.source.is_empty() {
        "executor"
    } else {
        &q.source
    };
    let kind = if q.price_basis.is_empty() {
        "trade"
    } else {
        &q.price_basis
    };
    let volume_kind = if q.volume_is_cumulative {
        "cumulative"
    } else {
        "delta"
    };
    let stamp = q.timestamp.checked_mul(1000)?;
    let until = match q.valid_until_us {
        None | Some(0) => received.checked_add((MAX_AGE * 1e6) as i64)?,
        Some(t) => t,
    };
    // 行情快照预算，固定字段 21 节点、451 字节，每档 3 节点、73 字节。
    let depth = bids.len() + asks.len();
    let bytes = 451
        + depth * 73
        + symbol.len()
        + source.len()
        + kind.len()
        + volume_kind.len()
        + 24 * (usize::from(stamp != 0) + usize::from(volume.is_some()));
    if symbol.is_empty()
        || symbol.ends_with('/')
        || symbol.len() > 1024
        || 21 + depth * 3 > 16_384
        || bytes > 512 * 1024
        || [received, stamp, until]
            .iter()
            .any(|t| t.unsigned_abs() >= 1 << 53)
        || !last.is_finite()
        || volume.is_some_and(|v| !v.is_finite())
        || bids
            .iter()
            .chain(asks)
            .any(|(p, q)| !p.is_finite() || !q.is_finite())
    {
        return None;
    }
    let levels = |side: &[(f64, f64)]| {
        Value::Array(
            side.iter()
                .map(|(p, q)| json!({"price": p, "quantity": q}))
                .collect(),
        )
    };
    let mut value = json!({
        "symbol": symbol, "source": source, "source_time_us": (stamp != 0).then_some(stamp),
        "bids": null, "asks": null,
        "available_depth": {"bid": bids.len(), "ask": asks.len()},
        "depth_coverage": {"kind": "top_n", "bid": bids.len(), "ask": asks.len(), "unlisted": "unknown"},
        "book_valid": q.book_valid(), "received_time_us": received, "valid_until_us": until,
        "last_price": last, "last_price_kind": kind, "volume": volume, "volume_kind": volume_kind,
    });
    value["bids"] = levels(bids);
    value["asks"] = levels(asks);
    Some(value)
}

#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum Fact {
    Broker(Value),
    Ledger {
        source: &'static str,
        sync_generation: u64,
        #[serde(flatten)]
        input: Input,
    },
}

#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum Input {
    Order(Order),
    Trade(Trade),
    Missing {
        symbol: String,
        order_id: String,
        status: &'static str,
        confirmed_book: bool,
    },
    Account {
        positions: Vec<Position>,
        assets: Funds,
        scope_complete: bool,
        details: Balances,
    },
}
#[derive(Serialize)]
pub(super) struct Order {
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
}
#[derive(Serialize)]
pub(super) struct Trade {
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
pub(super) struct Position {
    symbol: String,
    position_side: &'static str,
    quantity: f64,
    available_quantity: Option<f64>,
    today_quantity: Option<f64>,
    frozen_quantity: Option<f64>,
}
#[derive(Serialize)]
pub(super) struct Funds {
    available_cash: Option<f64>,
}
#[derive(Serialize)]
pub(super) struct Balances {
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
pub(super) struct Snapshot<'a> {
    pub policy: &'a mut axile_replay::CapturePolicy,
    pub bytes: usize,
    pub paired: Option<Input>,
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
    pub fn order(
        &mut self,
        book: &Resident,
        key: &Key,
        original: Option<&OrderData>,
        phase: &'static str,
    ) -> Option<Input> {
        let (symbol, id) = key;
        let current = book.session.get(key);
        let (f, info) = match current.as_deref() {
            Some(order) => (&order.fields, &order.info),
            // A large standalone batch may have evicted its earliest terminal orders.
            None => {
                let row = &original?.row;
                (&row.1, &row.2)
            }
        };
        let execution = book
            .order_execution(key)
            .or_else(|| original?.execution_id.as_deref());
        Some(Input::Order(Order {
            symbol: self.symbol(symbol)?,
            order_id: self.text(id)?,
            execution_id: match execution {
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
            // An accepted order may still be waiting for its trigger.
            confirmed_book: false,
            phase,
        }))
    }
    pub fn missing(&mut self, key: &(String, String)) -> Option<Input> {
        Some(Input::Missing {
            symbol: self.symbol(&key.0)?,
            order_id: self.text(&key.1)?,
            status: "unknown",
            confirmed_book: false,
        })
    }
    pub fn trade(
        &mut self,
        book: &Resident,
        t: &activity::TradeRow,
        paired: Option<&OrderData>,
    ) -> Option<Input> {
        let ((symbol, day, exchange, _), f, info) = t;
        let execution_id = match book
            .order_execution(&(symbol.clone(), f.0.clone()))
            .or_else(|| {
                paired
                    .filter(|o| o.row.0 .0 == *symbol && o.row.0 .1 == f.0)
                    .and_then(|o| o.execution_id.as_deref())
            }) {
            Some(id) => Some(self.text(id)?),
            None => None,
        };
        let id = activity::fill_id(&t.0);
        let stable = !symbol.is_empty() && !id.is_empty() && !info.weak_identity;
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
            trade_id: self.text(info.native_trade_id.as_deref().unwrap_or(id))?,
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
    pub fn assets(&mut self, (header, rows): &axile_accounting::assets::BasisRow) -> Option<Input> {
        self.charge(rows.len().checked_mul(size_of::<Position>())?)?;
        let mut positions = Vec::with_capacity(rows.len());
        for p in rows {
            positions.push(Position {
                symbol: self.symbol(&p.0)?,
                position_side: if p.1 { "LONG" } else { "SHORT" },
                quantity: p.2,
                available_quantity: Some(p.3),
                today_quantity: p.8 .0 .0,
                frozen_quantity: p.8 .4,
            });
        }
        Some(Input::Account {
            positions,
            scope_complete: true,
            assets: Funds {
                available_cash: header.6 .9.is_none().then_some(header.1),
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
                available_cash: None,
            },
            details: Balances {
                total_asset: None,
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
            Self::Account { .. } => "/account_observation",
        }
    }
}
