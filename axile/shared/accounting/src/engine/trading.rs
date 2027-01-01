//! 交易端口由宿主签发。每次换腿都更换实例身份，即使恢复时沿用同一执行编号。
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PluginInstanceId(u64);

impl PluginInstanceId {
    pub fn get(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrderOwner {
    pub execution: String,
    pub generation: u64,
    pub instance: PluginInstanceId,
    pub symbol: String,
    pub request_id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PositionSide {
    Long,
    Short,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TradingPermission {
    Target,
    Direct(TradingLimits),
    ReduceOnly(PositionSide),
}

#[derive(Clone, Copy, Debug)]
pub struct TargetUpdate {
    pub initial: f64,
    pub target: f64,
    pub permission: TradingPermission,
}

/// 只传递唤醒原因，逐帧数据仍由订阅者的 Feed 持有。
pub enum TradingEvent {
    Quote,
    MarketTrade,
}

/// 可跨异步等待保留，不持有账本或驱动锁。调用时重新核对运行代次和实例。
#[derive(Clone, Debug)]
pub struct TradingApi {
    owner: OrderOwner,
    // 实例身份跨请求保留。执行腿只供本轮 Driver 校验。
    leg: Option<u64>,
}

impl Default for PluginInstanceId {
    fn default() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        PluginInstanceId(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }
}

impl TradingApi {
    pub fn assigned(owner: String, symbol: Option<&str>) -> Self {
        let instance = PluginInstanceId::default();
        Self {
            leg: None,
            owner: OrderOwner {
                execution: owner,
                generation: instance.get(),
                instance,
                symbol: symbol.unwrap_or_default().to_owned(),
                request_id: None,
            },
        }
    }

    pub fn leg(&self) -> Option<u64> {
        self.leg
    }

    pub fn contract(&self) -> Option<&str> {
        (!self.owner.symbol.is_empty()).then_some(self.owner.symbol.as_str())
    }

    pub fn accepts(&self, symbol: &str) -> bool {
        !symbol.is_empty() && self.contract().is_none_or(|s| s == symbol)
    }

    pub fn holdings(
        &self,
        book: &Resident,
        symbol: &str,
    ) -> LedgerResult<crate::resident::PositionQuantities> {
        if !self.accepts(symbol) {
            return Err(runtime("合约超出实例授权"));
        }
        book.reconciled_position(symbol)
            .ok_or_else(|| runtime("合约持仓与委托尚未核清"))
    }

    pub fn owns(&self, book: &Resident, key: &crate::resident::Key) -> bool {
        self.accepts(&key.0)
            && match self.leg {
                None => book.managed_owner(key) == Some(&self.owner.execution),
                Some(leg) => {
                    book.order_leg(key) == Some(leg)
                        && book.order_execution(key) == Some(&self.owner.execution)
                }
            }
    }

    pub fn owner(&self) -> &OrderOwner {
        &self.owner
    }

    fn check(&self, driver: &Driver) -> LedgerResult<u64> {
        let owner = &self.owner;
        let leg = self.leg.ok_or_else(|| runtime("账户插件没有调仓执行腿"))?;
        let active = driver.instance(leg)?;
        if driver.generation != owner.generation
            || driver.run != owner.execution
            || active.orders.instance != owner.instance
            || active.symbol != owner.symbol
        {
            return Err(runtime("交易实例已切换"));
        }
        Ok(leg)
    }

    pub fn permission(&self, driver: &Driver) -> LedgerResult<TradingPermission> {
        Ok(driver.instance(self.check(driver)?)?.permission)
    }

    /// 当前合约的净、多、空、可平多和可平空。读取持仓不依赖调仓进度。
    pub fn position(
        &self,
        driver: &Driver,
        book: &Resident,
    ) -> LedgerResult<crate::resident::PositionQuantities> {
        self.check(driver)?;
        driver.require_owner(book, &self.owner.execution)?;
        book.position_quantities(&self.owner.symbol)
    }

    pub fn submit(
        &self,
        driver: &mut Driver,
        book: &mut Resident,
        request: OrderRequest,
        deadline: Option<f64>,
    ) -> LedgerResult<u64> {
        self.request(driver, book, Intent::Direct(request), deadline)
    }

    pub fn orders(&self, driver: &Driver, book: &Resident) -> LedgerResult<Vec<u64>> {
        driver.strategy_orders(book, &self.owner.execution, self.check(driver)?)
    }

    pub fn order(&self, driver: &Driver, book: &Resident, handle: u64) -> LedgerResult<OrderView> {
        driver.strategy_order(book, &self.owner.execution, self.check(driver)?, handle)
    }

    pub fn trades(
        &self,
        driver: &Driver,
        book: &Resident,
        handle: Option<u64>,
    ) -> LedgerResult<Vec<crate::activity::TradeRow>> {
        driver.strategy_trades(book, &self.owner.execution, self.check(driver)?, handle)
    }

    pub fn withdraw(&self, driver: &mut Driver, ticket: u64) {
        if let Ok(leg) = self.check(driver) {
            driver.withdraw(&self.owner.execution, leg, ticket);
        }
    }

    pub fn request(
        &self,
        driver: &mut Driver,
        book: &mut Resident,
        intent: Intent,
        deadline: Option<f64>,
    ) -> LedgerResult<u64> {
        let leg = self.check(driver)?;
        driver.request(book, &self.owner.execution, leg, intent, deadline)
    }

    pub fn watch(
        &self,
        driver: &mut Driver,
        book: &mut Resident,
        condition: Condition,
        deadline: Option<f64>,
        now: Option<f64>,
    ) -> LedgerResult<Watch> {
        let leg = self.check(driver)?;
        driver.watch(book, &self.owner.execution, leg, condition, deadline, now)
    }

    pub fn notify(&self, driver: &mut Driver, event: TradingEvent) -> bool {
        self.check(driver).is_ok_and(|leg| {
            driver.market_event(
                &self.owner.execution,
                leg,
                matches!(event, TradingEvent::MarketTrade),
            )
        })
    }
}

impl Driver {
    pub fn target_update(&self, run: &str, leg: u64) -> LedgerResult<TargetUpdate> {
        self.require(run)?;
        let job = self.target_job(leg)?;
        Ok(TargetUpdate {
            initial: job.target.leg.start,
            target: job.target.target(),
            permission: job.instance.permission,
        })
    }

    pub fn trading_api(&self, run: &str, leg: u64) -> LedgerResult<TradingApi> {
        self.require(run)?;
        let job = self.instance(leg)?;
        Ok(TradingApi {
            leg: Some(leg),
            owner: OrderOwner {
                execution: run.to_owned(),
                generation: self.generation,
                instance: job.orders.instance,
                symbol: job.symbol.clone(),
                request_id: job.reduction.as_ref().map(|r| r.id.clone()),
            },
        })
    }

    /// 预检与柜台实际取号之间可能撤权。持有同一驱动锁直至账本转换发送状态。
    pub fn begin_send(
        &self,
        book: &mut Resident,
        run: &str,
        cmd: &Command,
        id: &str,
        unit: Option<f64>,
        now: f64,
    ) -> Result<(), Failure> {
        self.require_owner(book, run)?;
        self.check_command(book, cmd.leg, cmd.ticket, now, None, None)?;
        let job = self.instance(cmd.leg)?;
        if !matches!(cmd.action, Action::Submit(_)) || cmd.symbol != job.symbol {
            return Err(Failure::blocked(
                "COMMON.EXECUTION.CANCELLED",
                "发送命令与执行腿不匹配",
            ));
        }
        book.sending(&cmd.symbol, cmd.ticket, id, unit)?;
        Ok(())
    }
}
