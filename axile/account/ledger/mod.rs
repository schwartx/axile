//! 每个账户共享一个常驻账本。成交写入器按账户生命周期启动和关闭。
pub(crate) mod risk;
pub(crate) mod quota;
pub(crate) use risk::Risk;
use super::{Error,Result};
use axile_accounting::{activity::TradeRow,assets::DEGRADED_SOURCES,resident::Resident};
use serde_json::{json,Value};
use std::sync::{Arc,Mutex,MutexGuard};

#[derive(Clone)]
pub(crate) struct Ledger {
    resident: Arc<Mutex<Resident>>,
    sender: Arc<Mutex<Option<Arc<axile_storage::TradeSender>>>>,
}
pub(crate) struct TradeWriter(std::thread::JoinHandle<std::result::Result<(), axile_storage::error::AnalysisError>>);

impl Ledger {
    pub fn new(started:Option<String>)->Self{
        Self{resident:Arc::new(Mutex::new(Resident::new(started))),sender:Default::default()}
    }
    pub fn lock(&self)->MutexGuard<'_,Resident>{self.resident.lock().unwrap()}
    pub fn read<T>(&self,f:impl FnOnce(&Resident)->T)->T{ f(&self.lock()) }
    pub fn write<T>(&self,f:impl FnOnce(&mut Resident)->T)->T{ f(&mut self.lock()) }
    pub fn start_writer(&self,path:&str,id:i64)->Result<TradeWriter>{
        let (send,worker)=axile_storage::start_trade_writer(path.into(),id)?;
        *self.sender.lock().unwrap()=Some(send);
        Ok(TradeWriter(worker))
    }
    pub fn close_writer(&self,writer:TradeWriter)->Result<()>{
        let result=self.publish_trades();
        self.sender.lock().unwrap().take();
        writer.0.join().map_err(|_|Error::internal("账户成交写入线程异常退出"))??;
        result
    }
    pub fn publish_trades(&self)->Result<()>{
        if let Some(send)=self.sender.lock().unwrap().as_ref(){
            let rows=self.write(Resident::take_account_trades);
            if !rows.is_empty(){send.send((rows,None)).map_err(|_|Error::internal("账户成交接收端已退出"))?;}
        }
        Ok(())
    }
    pub fn trading_day(&self,day:String)->Result<bool>{
        self.publish_trades()?;
        Ok(self.lock().trading_day(day))
    }
    pub fn trades(&self,rows:Vec<TradeRow>,errors:&mut Vec<String>)->Result<()>{
        self.write(|ledger|for row in rows {
            if let Err(error)=ledger.historical_trade(row){errors.push(Error::from(error).message);}
        });
        self.publish_trades()
    }
    pub fn error(&self) -> Result<bool> {
        Ok(self.read(|book| book.error().is_some()))
    }
    pub fn outstanding(&self) -> Result<bool> {
        Ok(self.read(|book| book.session.has_outstanding()))
    }
    pub fn interruption(&self) -> Result<Option<String>> {
        Ok(self.read(|book| book.interruption().map(String::from)))
    }
    pub fn prepare_execution(&self, key: &str) -> Result<()> {
        Ok(self.write(|book| book.prepare_execution(key))?)
    }
    pub fn initial_execution(&self, key: &str, positions: bool) -> Result<()> {
        Ok(self.read(|book| book.initial_execution(Some(key), positions).map(|_| ()))?)
    }
    pub fn end_execution(&self) -> Result<()> {
        self.write(Resident::end_execution);
        Ok(())
    }
    pub fn closed_reason(&self) -> Result<(&'static str, Option<&'static str>)> {
        Ok(self.read(|book| book.closed_reason(false)))
    }
    pub fn clear_targets(&self, include_frozen: bool) -> Result<(Value, Value)> {
        let (current, previous) = self.read(|book| book.clear_targets(include_frozen))?;
        Ok((json!(current), json!(previous)))
    }
    pub fn notification_assets(&self, current: &Value, snapshot: &Value) -> Result<Value> {
        let degraded = |assets: &Value| {
            assets["source"]
                .as_str()
                .is_some_and(|source| DEGRADED_SOURCES.contains(&source))
        };
        if degraded(current) && !snapshot["assets"].is_null() && !degraded(&snapshot["assets"]) {
            return Ok(snapshot["assets"].clone());
        }
        let mut assets = current.clone();
        if !degraded(current)
            && current["market_value"].is_null()
            && snapshot["unit_values"].is_object()
        {
            if let Some(positions) = assets.get_mut("positions").and_then(Value::as_array_mut) {
                for pos in positions.iter_mut().filter(|p| p["market_value"].is_null()) {
                    let price =
                        &snapshot["unit_values"][pos["symbol"].as_str().unwrap_or_default()];
                    if let (Some(unit), Some(size)) = (price.as_f64(), pos["volume"].as_f64()) {
                        pos["market_value"] = json!(size * unit);
                    }
                }
                let total: Option<f64> = positions.iter().map(|p| p["market_value"].as_f64()).sum();
                assets["market_value"] = json!(total);
            }
        }
        Ok(assets)
    }
}
