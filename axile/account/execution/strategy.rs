//! A Rust strategy sends the same intent as a Python leg. The engine owns the
//! order until its acknowledgement, including cleanup of non-retained orders.
use super::{
    driver::{Response, Run},
    feed::Feed,
    planning,
};
use crate::runtime::{Error, Result};
use axile_accounting::engine::{Command, Intent, Notice, Reply};
use std::sync::{Arc, Mutex};

impl Run {
    pub(super) fn get(&self) -> &Self {
        self
    }
    pub(super) fn launch(run: &Arc<Self>, cmd: Arc<Command>) -> Result<()> {
        let account = run.broker.account()?;
        let quote = run
            .engine
            .quotes
            .get(&cmd.symbol)
            .ok_or_else(|| Error::unavailable("执行缺少行情快照"))?;
        let position =
            run.engine
                .driver()
                .strategy_position(&run.engine.ledger.lock(), &run.key, cmd.leg)?;
        let order = (account.strategy.order)(
            &cmd.symbol,
            planning::algorithm(run, &cmd.symbol)?,
            &quote.payload(),
            position,
        )?;
        let mut feed = Feed::new(
            run.key.clone(),
            cmd.leg,
            cmd.symbol.clone(),
            run.engine.quotes.clone(),
        );
        let ticket = feed.request(&run.engine, Intent::Submit(order), None, Some(quote))?;
        run.broker
            .streams()
            .register(run, &cmd.symbol, cmd.leg, Arc::new(Mutex::new(feed)));
        run.intents.lock().unwrap().insert(ticket, cmd);
        run.control.wake.notify_one();
        Ok(())
    }
    pub(super) fn deliver(run: &Arc<Self>, notices: Vec<Notice>) -> Result<()> {
        for notice in notices {
            let cmd = run
                .intents
                .lock()
                .unwrap()
                .remove(&notice.ticket)
                .ok_or_else(|| Error::internal("收到未知策略指令回执"))?;
            run.broker.streams().remove(&cmd.symbol, cmd.leg);
            run.complete(
                cmd,
                Response::Success(Reply {
                    failure: notice.error,
                    ..Default::default()
                }),
            );
        }
        Ok(())
    }
    pub(super) fn close(&self) -> Result<()> {
        for (_, cmd) in self.intents.lock().unwrap().drain() {
            self.broker.streams().remove(&cmd.symbol, cmd.leg);
        }
        Ok(())
    }
}
