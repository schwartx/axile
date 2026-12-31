//! 终止先冻结意图，再等待正在发送的命令回执。只有明确要求撤单才创建清理队列。
use super::*;
pub type Cancellation = (Key, &'static str, String, bool, Option<String>);
pub enum Cleanup {
    Query(String),
    Cancel(Key),
    Reconcile(Key),
}

#[derive(Default)]
pub(super) struct Shutdown {
    symbols: VecDeque<(String, bool)>,
    orders: VecDeque<Key>,
    cancels: Vec<Cancellation>,
    unconfirmed: bool,
}

impl Shutdown {
    pub(super) fn new<'a>(
        jobs: impl Iterator<Item = &'a TradingInstance>,
        book: &Resident,
    ) -> Self {
        let run = &book.session.execution;
        let sent: HashSet<_> = run
            .owned
            .keys()
            .chain(run.cancelling.keys())
            .map(|k| &k.0)
            .chain(&book.unknown)
            .collect();
        Self {
            symbols: jobs
                .filter(|j| sent.contains(&j.symbol))
                .map(|j| (j.symbol.clone(), j.orders.preempted()))
                .collect(),
            ..Default::default()
        }
    }
    pub(super) fn next(&mut self, book: &Resident) -> Action {
        while let Some(key) = self.orders.front() {
            if book.session.is_terminal(key) {
                self.orders.pop_front();
                continue;
            }
            if !self.cancels.last().is_some_and(|r| r.0 == *key) && book.session.cancel_sent(key) {
                self.cancels.push((
                    key.clone(),
                    "submitted",
                    "原撤单已发送，核对终态".into(),
                    false,
                    None,
                ));
            }
            if self.cancels.last().is_some_and(|r| r.0 == *key) {
                return Action::Cleanup(Cleanup::Reconcile(key.clone()));
            }
            return Action::Cleanup(Cleanup::Cancel(key.clone()));
        }
        if let Some((symbol, _)) = self.symbols.front() {
            return Action::Cleanup(Cleanup::Query(symbol.clone()));
        }
        self.finish(book)
    }

    pub(super) fn finish(&mut self, book: &Resident) -> Action {
        for row in &mut self.cancels {
            row.3 = book.session.is_terminal(&row.0);
            self.unconfirmed |= !row.3;
        }
        Action::Stop(self.unconfirmed, std::mem::take(&mut self.cancels))
    }
    pub(super) fn complete(&mut self, book: &Resident, action: &Cleanup, reply: Reply) {
        match action {
            Cleanup::Query(symbol) => {
                self.unconfirmed |= reply.failure.is_some() || book.unknown.contains(symbol);
                let session = &book.session;
                let (_, preempted) = self.symbols.pop_front().unwrap();
                let mut orders: Vec<_> = session
                    .execution
                    .owned
                    .iter()
                    .filter(|(k, owner)| {
                        k.0 == *symbol
                            && !(preempted && owner.attached)
                            && session.get(k).is_some_and(|o| !o.terminal())
                    })
                    .map(|(k, _)| k.clone())
                    .collect();
                orders.sort_unstable();
                self.orders = orders.into();
            }
            Cleanup::Cancel(key) => {
                let (state, reason) = match reply.failure {
                    // 交易时段或流控在发送前拒绝撤单，原委托的终态仍由后续查询确定。
                    Some(f)
                        if matches!(
                            f.code.as_str(),
                            "COMMON.CANCEL.RESTRICTED" | "COMMON.ACCOUNT_CONTROL.BLOCKED"
                        ) =>
                    {
                        ("restricted", f.message)
                    }
                    Some(f) if f.code == "COMMON.CANCEL.FAILED" => ("failed", f.message),
                    Some(f) => ("unknown", f.message),
                    None => ("submitted", "撤单请求已提交，订单终态尚未确认".to_owned()),
                };
                self.cancels.push((key.clone(), state, reason, false, None));
            }
            Cleanup::Reconcile(_) => {
                if let Some(record) = self.cancels.last_mut() {
                    record.4 = reply.failure.map(|f| f.message);
                }
                self.orders.pop_front();
            }
        }
    }
}
