//! 账户运行时从插件获取券商数据、组合目标和算法回调。
use super::{pb,Account, Error, Result, ledger::Ledger, execution::driver::AlgorithmHost};
use axile_accounting::{activity::{OrderRow,TradeRow},resident::Key, sizing::Specification};
use std::{collections::HashMap,sync::Arc};
use serde_json::Value;
pub(crate) trait ProgressSink {
    fn finish(&self, issue: Option<&Error>) -> Result<()>;
}
pub(crate) trait Recording: Send+Sync {
    fn bind(self:Arc<Self>,account:&Arc<Account>);
    fn configure(&self,account:&Account,enabled:bool);
    fn attach(&self,account:&Account);
    fn detach(&self);
    fn close(&self);
    fn status(&self)->pb::ReplayStatus;
    fn begin(&self,key:&str,symbols:Vec<&str>);
    fn end(&self,key:&str,reason:&str);
}
pub(crate) type Prices = (
    Vec<(String, f64, Specification, Value)>,
    HashMap<String, Value>,
);

pub(crate) trait BrokerHost: Send+Sync {
    fn portfolio(&self,code:&str,key:&str,settings:&Value)->Result<Value>;
    fn preview(&self,code:&str,settings:&Value)->Result<Value>;
    fn algorithm(&self)->Result<Arc<dyn AlgorithmHost>>;
    fn ledger_assets(&self)->Result<Value>;
    fn execution_orders(&self,key:&str)->Result<Option<Value>>;
    fn closed_result(&self)->Result<Value>;
    fn invalidate_orders(&self,reason:&str)->Result<()>;
    fn disconnect_ledger(&self,now:String)->Result<()>;
    fn recording(&self)->Arc<dyn Recording>;
    fn ledger(&self) -> Ledger;
    fn bind(&self, account: &Arc<Account>) -> Result<()>;
    fn fetch(&self, request: pb::InstrumentsRequest) -> Result<pb::Instruments>;
    fn login(&self) -> Result<()>;
    fn create(&self) -> Result<()>;
    fn connect(&self) -> Result<()>;
    fn connected(&self) -> Result<bool>;
    fn close(&self) -> Result<()>;
    fn revision(&self) -> Result<Option<(u64, bool)>>;
    fn progress(&self, connected: bool) -> Result<Box<dyn ProgressSink>>;
    fn step(&self, name: &str, status: &str, details: &Value) -> Result<()>;
    fn market_status(&self) -> Result<Option<String>>;
    fn estimate(&self, subscribed: bool) -> Result<Value>;
    fn canonical(&self, symbol: &str) -> Result<String>;
    fn assets(&self) -> Result<Value>;
    fn cash_flows(&self) -> Result<Value>;
    fn income(&self, day: &str) -> Result<Vec<pb::Income>>;
    fn signal_parameters(&self, symbols: Vec<String>) -> Result<Value>;
    fn margin_rates(&self, symbol: &str) -> Result<Value>;
    fn signal_rates(&self, symbol: &str) -> Result<Value>;
    fn commission_rates(&self, symbol: &str) -> Result<Value>;
    fn statement(&self, day: &str) -> Result<Value>;
    fn valuation_quote(&self, symbol: &str) -> Result<Value>;
    fn product_instruments(&self, symbols: Vec<String>) -> Result<Vec<pb::Instrument>>;
    fn validate_cancel(&self, key: &Key) -> Result<()>;
    fn cancel(&self, key: &Key, event: &str) -> Result<bool>;
    fn refresh_orders(&self) -> Result<()>;
    fn reconcile_order(&self, key: &Key) -> Result<()>;
    fn recent_orders(&self, symbol: Option<&str>) -> Result<Vec<OrderRow>>;
    fn recent_trades(&self, symbol: Option<&str>) -> Result<Vec<TradeRow>>;
    fn repair_trades(&self) -> Result<Vec<Value>>;
    fn history_prices(&self, symbol: &str, closes: Vec<i64>) -> Result<HashMap<i64, f64>>;
    fn history_trades(&self, orders: &[Value]) -> Result<Vec<Value>>;
    fn split_positions(&self) -> Result<bool>;
    fn account_mark(&self) -> Result<Value>;
    fn resolve_symbols(&self, facts: &mut Value, key: Option<&str>) -> Result<()>;
    fn sizing_inputs(&self, prices: &[(&str, f64)], facts: &Value) -> Result<Prices>;
}
