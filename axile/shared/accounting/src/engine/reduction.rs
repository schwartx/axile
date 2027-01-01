//! 独立减仓只占用本合约。方向、最大数量和今昨仓来自保护份额，不能借用账户其余持仓。
use super::*;

#[derive(Clone, Debug, PartialEq)]
pub struct ExecutionRequest {
    pub id: String,
    pub symbol: String,
    pub side: PositionSide,
    pub quantity: f64,
    pub offset: &'static str,
}

impl ExecutionRequest {
    pub(super) fn prepare(self, book: &Resident, rules: Rules) -> LedgerResult<Job> {
        if self.id.trim().is_empty()
            || self.symbol.trim().is_empty()
            || !self.quantity.is_finite()
            || self.quantity <= 0.
            || rules.clear
            || rules.side_targets.is_some()
            || !(self.offset == "close"
                || (rules.offset && matches!(self.offset, "close_today" | "close_yesterday")))
        {
            return Err(invalid("减仓请求缺少有效身份、合约、方向或数量"));
        }
        book.check_submission(&self.symbol)?;
        if book.session.execution.reductions.contains_key(&self.symbol) {
            return Err(runtime("同合约已有减仓任务"));
        }
        let mut instance = TradingInstance::new(
            self.symbol.clone(),
            rules,
            TradingPermission::ReduceOnly(self.side),
            false,
        );
        instance.reduction = Some(self);
        Ok(Job {
            instance,
            target: Default::default(),
            queue: Queue::Reduce(false),
            opening: None,
        })
    }
}

impl Driver {
    pub fn finish_reduction(&mut self, book: &mut Resident) -> LedgerResult<()> {
        let job = self
            .jobs
            .first()
            .ok_or_else(|| invalid("缺少独立减仓任务"))?;
        let request = job
            .instance
            .reduction
            .as_ref()
            .ok_or_else(|| invalid("缺少独立减仓任务"))?;
        let symbol = &request.symbol;
        let leg = job.instance.orders.id;
        let progress = book.leg_progress(leg);
        let run = &mut book.session.execution;
        if run.reductions.get(symbol) != Some(&self.generation) {
            return Err(runtime("减仓会话已切换"));
        }
        run.reductions.remove(symbol);
        run.owned.retain(|_, o| leg == 0 || o.leg != leg);
        if let Some(token) = run
            .reservations
            .get(symbol)
            .filter(|r| leg != 0 && r.leg == leg)
            .map(|r| r.token)
        {
            book.fail_send(symbol, token, false)?;
        }
        if let Some(f) = &job.instance.error {
            return Err(runtime(f.message.clone()));
        }
        let (filled, _, settled) = progress?;
        if leg == 0 || !settled || !crate::execution::same_fill(request.quantity, filled) {
            return Err(runtime("算法结束时未完成减仓，等待核对余量"));
        }
        Ok(())
    }
}
