# 交易核心与单合约接管

账户持有唯一的常驻账本、行情订阅和额度队列。每轮执行使用一个 Driver。宿主将交易端口交给算法，算法通过端口提交意图，只有账户执行器可以向柜台发送委托。

## 接口边界

| 接口 | 责任 |
| --- | --- |
| `OrderOwner`、`PluginInstanceId` | 执行编号、进程内代次、实例票号、合约和可选的减仓请求编号。新腿重新签发，重启后不能复用运行时票号。 |
| `TradingApi` | 读取真实持仓、归属委托和成交，提交、撤销、替换委托，登记等待或撤回等待。异步持有端口无需持有账本锁。 |
| `TargetUpdate`、`TradingPermission` | 仅调仓使用 `Driver::target_update` 读取起始净仓和目标。权限由实例持有，分为目标调仓、指定方向减仓与自主交易。 |
| `TradingEvent`、`Condition`、`Notice` | 行情和市场逐笔从 Feed 唤醒，订单状态、自有成交和定时等待由 Driver 结算。通知按票号交付。 |
| `ExecutionRequest` | 宿主传入请求编号、合约、持仓方向和数量。数量为空表示核清后平该方向全部持仓。 |

## 自主交易

启动时账户选择一种执行模式。组合调仓沿用 `Start`，等价于 `ExecutionMode::Portfolio(start)`。自主策略使用 `ExecutionMode::Direct(specs)`，不创建调仓 Job、目标或差额，不触发组合换算、补零或全账户撤单。两种模式共用同一账户执行权，无法同时运行。

1. 宿主打开账户执行会话和流控会话，确认账本和起始持仓可用。为每个合约传入 `DirectSpec { symbol, rules, limits }`。合约不可重复，数量不能超过并发上限，已有未核清委托时拒绝启动。
2. 调用 `Driver::start_engine` 并推进 `advance`。处理 `Subscribe` 后，每个合约收到一次 `Launch`。宿主以执行编号和实例票号取得 `driver.trading_api(run, cmd.leg)`。空仓和成交后都可以继续等待行情。
3. 收到信号时，用 `api.submit` 提交 `OrderRequest { side, quantity, price }`。方向为 `BuyOpen`、`SellOpen`、`BuyClose` 或 `SellClose`。价格为 `Limit(price)` 或带参考价的 `Market { reference }`。返回票号用于等待发送回执，成交通过订单和逐笔确认。
4. 策略退出时调用 `strategy_finished`。引擎收回未完成挂单、核对成交与持仓，结算保留起始仓、实际仓和按成交推算的仓位，目标字段为空。

### Python 插件示例

以下函数演示高 4 回踩信号到达后如何买开一手。信号判定由插件传入。自主策略使用 `DirectContext`，与调仓算法共享行情、等待、委托句柄和成交接口。盘口的买卖方向由策略选择。

```python
async def enter_on_pullback(ctx, triggered):
    async for quote in ctx.quotes():
        if ctx.position.net == 0 and triggered(quote):
            order = await ctx.buy_open(1, price=quote.ask)
            return await order.wait(timeout=5)
```

直接委托必须给出数量。可用 `sell_close` 平多，用 `sell_open`、`buy_close` 开平空仓。改价按句柄沿用原委托方向、开平与未成交余量。独立仿真通过 `StandaloneExecution.direct(reports, policy, symbol, step, tick, max_order, max_position, deadline)` 启动，使用 `send_order("BUY_OPEN", 1, price, None)` 等限价委托，沿用原来的时钟推进和回报接口。

### 授权与边界

- `TradingLimits.max_order` 限制拆单前单次请求量，`max_position` 限制单侧持仓加在途开仓量。平仓按该侧可平量扣除在途平仓单。净仓账户必须先平掉反向持仓，且不允许相反方向的开仓挂单并存。
- 整笔校验后沿用交易所步长、拆单、今昨仓分配、额度排队与发送前复核。调仓和只减仓实例都不可借自主委托绕开原有权限。
- 本层提供执行器和插件接口。账户常驻调度、策略注册配置、信号计算和断线恢复由宿主负责。现有账户调仓入口仍使用组合模式，无新增手工下单接口。

## 单合约减仓的两种入口

- 空闲时，宿主用带交易范围与交易时段的 `Targets` 调用 `Start::reduction`，按正常流程启动执行。只规划请求合约，不补零其他持仓，不执行全账户撤单。存在本合约未核清的旧单时阻断。
- 调仓时，账户内的触发源调用 `Account::request_reduction`，传入观察到的执行编号。当前轮处于减仓或开仓阶段，且合约已通过规划时才允许接管，包括无差额、排队中、正在执行和已留单的合约。清仓、行权、已有错误或已被接管时拒绝。调用方应保留未受理的请求并核对状态。

同一轮内，同编号同内容重投返回 `Ok(false)`，首次受理返回 `Ok(true)`。受理仅表示冻结旧目标，成交以账本为准。跨执行去重、持久化、条件监控和重启恢复由触发源负责。

## 接管顺序

1. 在 Driver 锁内撤销旧实例的新增报单权限，丢弃该合约剩余开仓目标。按实例通知 Python 协程退出。其他合约继续使用原来的实例。
2. 额度排队和发送前都重新检查权限。已经进入发送状态的委托等待柜台回执。撤回旧挂单，核对终态、逐笔、持仓与发送占用。旧算法退出并且核清后才能换腿。
3. 按指定方向重新计算数量。例如触发时有 4 手多仓，指定平 2 手，撤旧单时已平 1 手，新腿最多再平 1 手。若原为全平，撤旧买单时新增的成交也要平掉。
4. 用新的实例执行减仓。默认使用 SINGLE-MAKER 主动限价，仍受品种规则、可平量、今昨仓、交易时段和账户额度约束。未核清时不补单，减仓结束后本轮不恢复旧目标。
5. 结算沿用整轮持仓基准。原调仓被接管且减仓完成时，合约结果保留原目标并标记 `COMMON.TARGET.PREEMPTED`。在 `memory.reduction` 查看请求、旧腿、新腿和交接数量。减仓委托的上下文包含 `reduction_id`。
