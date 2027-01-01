//! 插件由账户持有。调度只在状态锁内取得执行权，插件运行时仍能撤权或接收新输入。
use super::*;

/// H 只保存宿主资源，P 是串行调用的插件，I 是需要与生命周期一同加锁的输入。
pub struct Instance<H, P, I = ()> {
    pub api: TradingApi,
    pub(super) clock: Arc<Clock>,
    pub(super) wake: Arc<Notify>,
    pub(in crate::runtime) host: H,
    pub(super) plugin: Mutex<P>,
    pub(super) state: Mutex<State<I>>,
}

pub(super) struct State<I> {
    pub phase: Phase,
    pub fault: Option<String>,
    pub busy: bool,
    pub input: I,
}

impl<I> State<I> {
    pub fn live(&self) -> bool {
        !matches!(self.phase, Phase::Stopped | Phase::Failed)
    }

    pub fn claim(&mut self, ready: bool) -> bool {
        if !ready || self.busy || !self.live() {
            return false;
        }
        self.busy = true;
        true
    }

    pub fn retire(&mut self, fault: Option<String>) -> bool {
        if !self.live() {
            return false;
        }
        self.phase = if fault.is_some() {
            Phase::Failed
        } else {
            Phase::Stopped
        };
        self.fault = fault;
        self.busy = false;
        true
    }
}

impl<H, P, I> Instance<H, P, I> {
    pub(super) fn new(
        api: TradingApi,
        clock: &Arc<Clock>,
        wake: &Arc<Notify>,
        host: H,
        plugin: P,
        input: I,
        phase: Phase,
    ) -> Arc<Self> {
        Arc::new(Self {
            api,
            clock: clock.clone(),
            wake: wake.clone(),
            host,
            plugin: Mutex::new(plugin),
            state: Mutex::new(State {
                phase,
                busy: false,
                fault: None,
                input,
            }),
        })
    }

    // 运行插件期间不持有状态锁。在同一把锁下交还执行权并检查新输入，避免丢失唤醒。
    pub(super) fn drive(
        &self,
        run: impl FnOnce(&mut P) -> Result<Yield>,
        settle: impl FnOnce(&mut State<I>),
    ) -> Result<Yield> {
        let mut plugin = self.plugin.lock().unwrap();
        if !self.state.lock().unwrap().busy {
            return Ok(Yield::Pending);
        }
        let outcome = run(&mut plugin);
        let mut state = self.state.lock().unwrap();
        // 超时或外部停止已经撤权和清理，迟到的返回值不能重新激活实例。
        if !state.live() {
            return Ok(Yield::Pending);
        }
        match &outcome {
            Ok(Yield::Pending) => state.busy = false,
            Ok(Yield::Finished(issue)) => {
                state.retire(issue.as_ref().map(|i| i.message.clone()));
            }
            Err(error) => {
                state.retire(Some(error.message.clone()));
            }
        }
        settle(&mut state);
        outcome
    }

    pub(super) fn live(&self) -> bool {
        self.state.lock().unwrap().live()
    }

    pub(super) fn deadline(&self) -> i64 {
        self.clock.time_us().saturating_add(CALLBACK_TIMEOUT_US)
    }
}
