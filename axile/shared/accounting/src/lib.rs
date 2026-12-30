//! 线性合约记账。调用方提供已确认的成交、平今数量和结算事件。
//! 执行决策消费已确认的账户事实，交易连接和外部时钟由宿主提供。
#[macro_use]
extern crate axile_trace_site;
use decision::emit as trace_sink;
pub mod calendar;
pub mod china_futures;
pub mod china_stock;
pub mod futures;
mod holding;
pub mod market;
pub use holding::{Holding, Quote};
mod ledger;
pub use ledger::{AccountLedger, Leg, Mark, Offset, Valuation};
mod live;
pub use live::{LiveLedger, MarkCursor, Market};
pub mod wallet;
pub use wallet::{WalletKey, WalletRow};
mod correlation;
#[expect(dead_code, reason = "待评审，尚未接入账本")]
mod order_state;
mod reports;
pub use reports::{Account, ConfirmedFill, Status};
mod position;
pub use position::{AveragePosition, Position, Snapshot};

pub fn notional(qty: f64, price: f64, unit: f64) -> f64 {
    qty * price * unit
}

pub fn pnl(sign: i8, value: f64, cost: f64) -> f64 {
    f64::from(sign) * (value - cost)
}

/// 模拟传入钱包余额和未实现盈亏；实盘展示传入快照权益和各腿自快照起的损益。
pub fn equity(balance: f64, change: f64) -> Option<f64> {
    let total = balance + change;
    total.is_finite().then_some(total)
}

pub mod activity;
pub mod assets;
pub use correlation::{TotalsInput, Turnover};
pub mod conclusion;
pub mod control;
pub mod decision;
pub mod engine;
pub mod execution;
pub mod resident;
pub mod session;

pub mod valuation;

pub mod sizing;
