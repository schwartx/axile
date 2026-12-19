//! 渠道只传入协议字段。交易日身份、余额增量与终态交付由账户管理。
mod ctp;
mod delivery;
mod fills;
pub mod gm;
mod wallet;

pub use delivery::{TerminalContext, TerminalDelivery};
pub use fills::{confirmed, side, TotalsInput, Turnover};
use std::collections::HashMap;
pub use wallet::{BalanceUpdate, WalletDetail, WalletFunds, WalletSnapshot};

pub type Payload = Box<dyn std::any::Any + Send + Sync>;
pub type Price = (f64, f64, Option<String>);

#[derive(Default)]
pub struct Channels {
    pub prices: HashMap<String, crate::valuation::CtpMarket>,
    pub stock_ticks: HashMap<String, (f64, f64, String)>,
    pub marks: HashMap<String, (f64, i64)>,
    pub day: String,
}
