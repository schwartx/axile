//! A Rust strategy sends the same intent as a Python leg. The engine owns the
//! order until its acknowledgement, including cleanup of non-retained orders.
use super::{
    driver::{Response, Run},
    feed::SharedFeed,
    planning,
};
use crate::runtime::{Error, Result};
use axile_accounting::engine::{Command, Intent, Notice, Reply};
use std::sync::Arc;

impl Run {
    pub(super) fn launch(run: &Arc<Self>, cmd: Arc<Command>, feed: SharedFeed) -> Result<()> {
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
        let ticket = feed
            .lock()
            .unwrap()
            .request(Intent::Submit(order), None, Some(quote))?;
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
}
