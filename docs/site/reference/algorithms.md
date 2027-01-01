# 执行算法

组合函数返回原始目标权重，执行层将它换算为可执行数量。下单算法负责处理目标持仓与当前持仓之间的差量，主交易和清仓可以分别配置算法。

## 当前公共算法目录

![天勤账户可选的公共下单算法](../assets/screenshots/08-reference/04-public-algorithms.png)

| 算法 | 用途 | 需要理解的边界 |
| --- | --- | --- |
| SINGLE-MAKER | 单边挂单，开平仓可分别选择限价或市价，可按条件撤单追价 | 主动报价仍可能留下剩量 |
| TWAP | 按时间安排拆单 | 前片欠量滚入后片，计划时长不是严格截止时间 |
| POV | 按收到的增量成交量与参与率跟单 | 无量等待；到期补单可能不再受参与率约束 |
| CTP_OPTION_EXERCISE | CTP 期权行权、放弃或自对冲指令 | 独立指令用途，不用于账户主交易或清仓槽位 |

期货平仓顺序在账户级[平仓规则](/guide/daily#配置期货平仓规则)中设置，常规调仓和清仓共用。

下拉框只列出适用于当前交易接口、主交易或清仓槽位的算法。其他算法仍可能存在于代码库中。

## 同一账户按时段选择算法

执行算法页顶部“通用”一行设置平仓规则、执行超时、清仓超时和回放录制。下方选择“默认”或具体品种，再编辑默认调仓算法和时段。清仓算法只在“默认”视图中提供配置入口，仍由全部品种共用。
点击“添加时段”后，在右侧顶部选择开始、结束时间，再设置算法和参数。切换配置保留草稿，底部统一保存或取消；时段列表和参数区分别滚动。

- 时段按北京时间每天重复，开始时刻包含、结束时刻不包含。例如 `09:30–10:00` 在 `10:00` 已不生效。
- 结束早于开始表示跨午夜，界面标为“次日”，例如 `21:00–次日 02:30`。时段不能重叠，首尾相接允许。
- 未命中时段时使用默认算法的配置。相同算法也可以在不同时段使用不同参数。
- 手动调仓、定时调仓和补发共用这套选择规则。每次在开跑前选定一次完整配置，执行期间跨过时段边界也不会切换。
- 修改配置影响后续执行。排队中的任务在开跑前选择算法，一键清仓继续使用独立的清仓算法。
- 时段只决定使用什么算法；交易日历、交易接口限制和账户控制仍然生效。执行详情保留本次实际算法、参数和命中时段。

API 保留 `algorithm` 作为默认配置，`algorithm_schedule` 为时段列表，空列表表示全天使用默认配置。例如：

```json
{
  "algorithm_schedule": [
    {"start": "09:30", "end": "10:00", "algorithm": {"method": "TWAP", "params": {"total_duration": 120, "slices": 4}}}
  ]
}
```

此配置只是格式示例，实际参数仍需符合算法和交易接口约束。

## 每个品种使用独立时段

直接选择“默认”或具体品种。切换条末尾的“＋ 添加品种”点击后在原位置横向展开输入框，保持行高和下方编辑区位置不变；按交易接口显示示例并自动校验；格式说明和错误仅在输入框上方的气泡提示，校验失败或重复时不能添加；Enter 确认，Esc 取消。成功添加后，输入区域在原位收窄为选中的新品种标签，焦点落在新标签上，再恢复右侧的“＋ 添加品种”；取消则收回添加入口。减少动态效果时直接完成切换。添加时复制当前账户默认算法及时段，之后独立维护；选中品种后，可通过品种切换行最右侧的“删除品种配置”，确认后移除独立配置，后续沿用账户默认。页面底部统一保存或取消全部更改，未添加的输入不计入改动。

- CTP、天勤只需输入期货品种，如 `ag`、`TA`，界面也只显示品种代码。交易所由本地品种表自动识别，内部保存为交易所限定代码；同一品种的各月份期货合约共用配置，期权与组合不匹配。
- 掘金的股票和 ETF 需使用带交易所的完整证券代码，如 `600000.SH`。这里只校验格式，不核验证券与交易所的归属关系；格式合法但交易所填错时，会匹配不到实际标的。
- 其他交易接口的格式由对应插件声明，后端按账户交易接口校验，不接受通配符。规范化后重复的品种配置会被拒绝。
- 已配置品种先匹配自己的时段；未命中时用品种默认算法，不再继承账户时段。不同品种的时段可以相同，每个品种内部不能重叠。
- 所有品种用同一次调仓开始时间选择完整配置并冻结；清仓继续使用账户清仓算法，调仓与清仓分别计时，各品种共用本轮截止时间。
- 启用品种配置后，CTP 和天勤按本地品种表匹配月份合约，无法识别品种时会报错。其他交易接口按标准标的代码精确匹配。没有单独配置的品种使用账户默认算法。

API 的 `product_algorithms` 是按品种的完整替换映射，省略字段保留已有设置，提交 `{}` 清空。例如：

```json
{
  "product_algorithms": {
    "ag": {
      "algorithm": {"method": "TWAP", "params": {"slices": 3}},
      "algorithm_schedule": [
        {"start": "21:00", "end": "02:30", "algorithm": {"method": "TWAP", "params": {"slices": 8}}}
      ]
    }
  }
}
```

## 参数要结合算法语义看

SINGLE-MAKER 的“到期前改报对手价”默认关闭。开启后，勾选开仓、平仓或两者，设置提前秒数和相对首次挂价最多让几跳。算法针对本方限价单，在本轮截止前确认旧单已撤，按最新一档对手价补报剩余量一次。撤单前后都要满足一跳价差和让价限制。普通追单可独立开启；启用它时请关闭“追单市价兜底”。

自定义算法可以用 `Switch(controls=[...])` 组合开关与子项，用 `MultiChoice` 声明多选。详见下方的[参数和运行状态](#参数和运行状态)。

以 TWAP 为例：

```python
algorithm = {
    "method": "TWAP",
    "params": {
        "total_duration": 300,
        "slices": 10,
        "price_strategy": "ACTIVE",
        "max_wait_seconds": 60,
    },
}
```

这组参数计划每 30 秒执行一片，每片最多等待 `min(60, 30)` 秒。未完成的数量会滚入后续片，最后一片可能集中处理剩余数量。执行结束后仍需检查持仓和订单状态，确认是否到位。

这组配置只作参数示例，不作为实际账户的执行建议。

## 继续阅读现有实现

- [单边挂单](https://github.com/zengbin93/axile/blob/main/plugins/single-maker/README.md)
- [TWAP](https://github.com/zengbin93/axile/blob/main/plugins/twap/README.md)
- [POV](https://github.com/zengbin93/axile/blob/main/axile/algorithms/defaults/pov/README.md)

## 开发自定义下单算法

一个 Python 文件即可声明策略。每次调用处理一个品种的一个执行阶段。下面的算法先挂本方价，超时后可选择再报一次。首次等待结束后，撤单、重新报价和等待成交共用接下来的 5 秒。改价使用撤单核清后的最新盘口。

```python
from axile.algorithms.api import AlgorithmContext, Choice, Number, Switch, parameters, register_algorithm


@parameters
class Params:
    wait_seconds: int = Number("首次等待", default=5, min=1, unit="秒")
    reprice: bool = Switch("超时改价", default=True, controls=["side"])
    side: str = Choice("改报价格", default="PASSIVE", options={"PASSIVE": "本方价", "ACTIVE": "对手价"})


@register_algorithm("TWO-QUOTES", label="两次报价")
async def main(ctx: AlgorithmContext, params: Params):
    """先挂本方价，超时后按选定的一档价格补报余量。"""
    if not ctx.available:
        return
    first = ctx.start + params.wait_seconds
    deadline = first + 5
    order = await ctx.limit(ctx.quote.passive, deadline=first)
    if await order.wait_until(first) != "timeout" or not params.reprice:
        return
    if ctx.now < deadline:
        await order.replace(
            price=lambda q: q.passive if params.side == "PASSIVE" else q.active,
            timeout=deadline - ctx.now,
        )
        await order.wait_until(deadline)
```

没有参数时只写 `async def main(ctx)`，省略参数类即可。需要参数时，注册器从第二个参数的类型注解读取模型。原有的 `@register_algorithm(..., params_class=Params)` 加单参数入口仍能使用 `ctx.params`。

在高级设置点击“添加算法目录”，进入存放脚本的文件夹。目录选择器会自动显示当前层发现的算法名称和来源脚本；没有算法或存在读取问题时，不能使用该目录。只检查当前层普通 `.py` 文件，不递归扫描子目录，不导入执行脚本，也不读取 `pyproject.toml`。脚本无需打包安装。

例如代码位于 `my-axon-algorithms/src/my_axon_algorithms/prev_vwap_open.py`，需要在选择器中进入 `src/my_axon_algorithms`。项目根目录没有直接声明算法时，会提示继续进入子文件夹。

预览通过单线程 Rust 专用识别器查找模块顶层 `@register_algorithm("名称")` 与对应的函数，支持多行参数、注释和普通字符串。名称不是直接字符串时，先展示文件和函数入口，用户点击“加载文件”后执行 Python 导入并显示实际注册算法；浏览不会解析名称依赖或执行脚本。注册器别名不属于识别范围；已安装的算法包仍可使用折叠的“按模块名添加（高级）”。

确认目录后保存并重启，系统加载当前层声明算法的脚本，并检查注册结果及来源。静态发现不代表脚本已成功加载，依赖缺失或运行时注册错误会明确报错。界面根据实际注册元数据中的参数模型、交易接口和槽位显示参数并筛选可选算法。

### 参数和运行状态

`@parameters` 生成只读、仅接受关键字参数的 dataclass。声明字段的同时就定义了输入校验和编辑表单，无需为新算法改前端。只需默认控件的字段可直接写 `threshold: float = 0.5`。

| 字段 | 声明示例 | 取值与显示 |
|---|---|---|
| 数值 | `Number("参与率", default=0.1, gt=0, max=1, unit="%", scale=100, step=1)` | 策略读取 0.1，界面显示 10%。`min` 含下界，`gt` 不含下界，`max` 含上界。 |
| 单选 | `Choice("挂价", default="BID", options={"BID": "买一", "ASK": "卖一"})` | 键是允许的配置值，值是界面文案。传入按同一组键组织的 `descriptions` 可展示说明卡片。 |
| 多选 | `MultiChoice("范围", default=("close",), options={"open": "开仓", "close": "平仓"})` | 字段类型写 `tuple[str, ...]`，配置保存为数组。 |
| 开关 | `Switch("超时改价", controls=["side"])` | 默认关闭。打开时按列表顺序展开子项，收起时保留取值。每个子项只属于一个组。 |

用 `description` 添加字段说明，`order` 控制显示顺序。组合约束写在参数类的 `validate(self)` 中，不合法时抛出 `ValueError`。保存和执行入口都校验参数。开关仅控制显示，策略需自行判断何时执行相应逻辑。

同一轮执行中使用相同配置的标的共享参数。`params` 和 `ctx.params` 是同一只读对象。每个标的的运行状态放在 `ctx.memory`。也可以使用普通的 `@dataclass(kw_only=True, frozen=True)` 和 `Annotated` 自行声明约束。未声明模型时，字典配置以只读映射提供，数组转为元组，集合转为 `frozenset`。

用 `ctx.rules.get("price")` 读取当前标的的交易规则。规则及其嵌套数据只读，同一轮重新规划时保持不变。

### 数量和方向

`ctx.target` 是当前阶段的净仓目标。反向调仓、双向清仓或锁今解锁可能多次调用同一个算法。`ctx.buy` 表示买入，`ctx.closing` 表示平仓。`ctx.position` 包含净仓、多空与各自可平量。持仓尚未核清时读取会抛出 `ExecutionError`。

用一次 `state = ctx.progress()` 读取同一时点的五项指标。也可以逐项读取 `ctx` 的同名属性。

| 字段 | 含义 |
| --- | --- |
| `filled` | 本腿有效成交量，已按逐笔身份去重并与委托累计量核对 |
| `remaining` | 尚需成交的数量，包含在途部分 |
| `pending` | 尚未释放的委托量，含已预留待发送部分 |
| `available` | 扣除占用、冻结及数量步长限制后可发的数量，成交核对期间为零 |
| `finished` | 本腿已达到目标且委托终态与成交已核清 |

策略决定时间、价格和数量。例如切片可在 `await ctx.until(ctx.start + seconds)` 后计算 `min(desired - state.filled - state.pending, state.available)`，只提交正数。实际发送前会重新检查本轮身份、方向、开平、价格时效、数量和额度。`ctx.orders` 返回逻辑委托句柄，`ctx.trades` 返回本腿成交。`ctx.memory` 只保存同一品种在本轮使用的策略数据。

### 异步操作

| 操作 | 返回与影响 |
| --- | --- |
| `await ctx.limit(price, quantity=...)` | 按限价提交，省略数量时使用可用量。可传 `deadline` 限制发送时间。取得发送回执后返回句柄，交易所可以随后拒绝。 |
| `await ctx.market(quantity=...)` | 请求市价单，同样支持 `deadline`。交易接口与品种必须支持市价单。 |
| `order.snapshot()` | 一次读取实际订单编号、价格、成交和占用。也可单独读 `order.price`、`order.initial_price`、`order.quantity` 和 `order.pending`。状态包括 `sent`、`accepted`、`partial`、`reconciling`、`filled`、`cancelled`、`rejected`。 |
| `await order.wait(timeout=5)` | 核清后返回终态，或返回 `timeout` 且保留委托。加 `or_quote=True` 时新行情也可返回 `quote`。 |
| `await order.wait_until(deadline)` | 使用与 `ctx.now` 相同的绝对时间等待，超时保留委托，返回值与 `wait` 一致。 |
| `async for quote in order.quotes(until=deadline)` | 有余量时先给当前盘口，再合并更新。委托核清或到期即结束，无需等下一帧行情。 |
| `await order.cancel()` | 等待终态和成交核清，返回最终状态。期限内未核清会抛出 `COMMON.ORDER.TERMINAL_UNCONFIRMED`，保留占用。 |
| `await order.replace(price=...)` | 先确认撤销，扣除迟到成交，按当前可用量补余单。返回同一逻辑句柄，原单全成时不补。 |

传入数字时，`order.replace(price=ctx.quote.active)` 使用撤单前已经选定的价格。传入同步函数时，`order.replace(price=lambda q: q.active)` 先检查补单额度、撤单并核清成交，再用新盘口调用函数。原单已全成，或撤单核清时已到截止时间，就直接返回原句柄。函数返回 `None` 时原单已撤，余量不再补报。若希望条件不满足时保留挂单，应先检查当前盘口，符合条件后才调用改价。

改价的 `timeout` 包括流控排队、撤单核清和发送前复核。如果下单额度在截止前不会恢复，引擎保留原挂单，抛出 `ExecutionError`，错误码为 `COMMON.ACCOUNT_CONTROL.REPLACE_DEFERRED`。有恢复时间时，`exc.retry_after` 给出建议等待秒数。算法可以等待原单成交或额度恢复，随后重读行情。这个提示不预占额度，其他品种可能在此期间使用额度。

如果排队期间原单成交，撤单和改价会在成交核清后返回已成交的句柄状态。补单进入发送队列后，若在发出前超过截止时间，操作返回 `COMMON.EXECUTION.TIMEOUT` 异常，原单的实际状态仍可通过句柄读取。

明确拒单和发送结果未知分别报告 `COMMON.ORDER.REJECTED` 和 `COMMON.ORDER.SEND_UNKNOWN`。未知发送或撤单未核清时不得直接重试。策略返回后引擎负责收尾，报表以账本核算为准。需要跨轮挂单时可在 `ctx.limit` 中传 `retain=True`，仅适用于有持久化审计的非清仓任务。

### 账户条件单

只有事件策略（`strategy`）可以使用条件单。普通调仓和常驻增强算法自行管理委托，不能设置账户保护。下面的代码在策略收到合约行情后执行。策略为开仓生成唯一的 `intent` 和 `group_id`，并保存编号供恢复时核对。已结束的组编号不能重用。

```python
plan = {
    "id": group_id,
    "signal_ms": signal_ms,
    "basis": "last",
    "rules": [
        {"kind": "take_profit", "ticks": 3},
        {"kind": "stop_loss", "ticks": 5},
        {"kind": "cancel_entry", "trading_minutes": 5},
        {"kind": "exit_at", "trading_minutes": 25, "before_close_seconds": 60,
         "algorithm": {"method": "TWAP", "params": {"total_duration": 30, "slices": 3}}},
    ],
}
ticket = api.buy_open(10, 2999, intent=intent, protection=plan)
```

账户先保存保护组，主单首笔成交后激活退出条件。多头以 2998 成交、最小价位为 1 时，止盈价为 3001，止损价为 2993。后续按归属成交加权均价更新，向上触发的阈值向上取整到整跳，向下触发的阈值向下取整。任一退出条件触发便锁定该组，撤销本组主单余量并核对成交，再由交易引擎按胜出规则的算法减仓。成交不保证。

- 每条退出规则可指定 `algorithm`，格式与组合执行算法一致。默认用 `SINGLE-MAKER` 主动限价。示例中只有定时退出使用 TWAP。`cancel_entry` 仅撤单，不能指定算法。
- 同组其他退出条件在首次命中时失效。慢速止盈执行中不会再切换到止损。重启后先核对已报委托和逐笔成交，再按剩余可平量重新执行，计时和切片从本次启动算起。
- `basis` 可选最新价 `last`（默认）、买一 `bid`、卖一 `ask`。`above` 和 `below` 配合 `price` 表示大于等于、或小于等于指定价。
- `cancel_entry` 到时只撤主单余量。交易分钟从信号时刻起算，未传 `signal_ms` 时从创建时起算，跳过休市。`exit_at` 取交易分钟截止和日盘收盘预留时间中较早者。可用绝对毫秒 `at_ms` 代替 `trading_minutes`。
- 退出规则省略 `quantity` 时保护全部归属成交，也可指定数量上限。组级 `expires_ms` 限制未触发保护的有效期，到期本身不触发平仓。
- 对已有持仓，使用 `api.protect_position(plan=plan, long=True, quantity=3, average=2998)` 并移除 `cancel_entry`。仅可分配已核实、尚未受保护的可平量。一个退出条件独立监控，多个退出条件互斥。
- 发送主单前检查退出数量的步长、最低数量和拆分限制。股票按各组成交的可卖日解冻，区分平今和平昨的合约按组核对今昨仓。成交前的缓存行情不能触发新保护，均价重算后也不会用更早的价格判断新阈值。
- 同合约可以有多个独立保护组，各组只使用自己的成交均价和数量。止盈与止损共用同一份保护量。同一采样点同时命中多个退出条件时，保留全部命中记录，按止损、定时退出、其他条件的顺序选择一次退出，同级按声明顺序选择。
- 同时触发时，各组先撤自己的主单余量，再按合约串行平仓。同合约报单还在等回执时，保留触发结果，等回执落账后重算可平量。撤单期间的新增成交计入原组。其他挂单不受影响。若与反向挂单价格相交，或市价单无法排除自成交，引擎拒绝新单。
- 条件退出与算法共用柜台报单、流控和回执处理。每次拆单和发送前按当前账户单笔上限检查，同时遵守合约步长和最小、最大委托量。调整账户上限后，已登记的保护组也按新上限执行。
- 合约模拟撮合要求买一低于卖一。锁盘时仍可记录止损触发价，盘口恢复后按退出算法执行。撮合校验失败不会产生在途委托。
- 策略可平掉未受保护的份额。独立减仓只计入本次算法的实际成交。例如保护组止损 3 手时，另一笔独立买单成交 2 手，退出数量仍为 3 手。持仓不足以覆盖已分配份额时，暂停相关退出并显示缺口，后续加仓不会自动解除阻断。明确拒单释放该笔发送占用，退出未完成的风险仍会显示。发送或撤单结果未知时禁止重发，重连后核对委托与逐笔。整户清仓接管后，仅在平仓结果与关联委托均核清时结束保护。
- `api.conditional_detail(group_id)` 和 `api.cancel_protection(group_id)` 分别查询和撤销本实例的保护，结果通过 `receipt` 事件交付。只有尚未触发退出且主单已核清的保护可以撤销。保护结束后仍可查询审计。详情中的 `exits` 按发送顺序返回账户回执的 `state` 和 `reason`，归档保留当时的值。实际成交看 `fills`，已平量看 `closed`。

每组只绑定一笔开仓委托。改价或另发新单时不能假定新委托也受原组保护。账户离线期间不能保证价格触发，详见[查看本地条件单](/guide/activity#查看本地条件单)。

### 行情和时间

- `ctx.quote.passive` 取本方一档，`ctx.quote.active` 取对手一档。方向随当前执行腿确定。`mid` 为中间价，`spread` 为卖一减买一。四者都需要有效双边盘口，可先用 `quote.book_valid` 判断。
- `ctx.quote` 读取最新盘口，含 `bid`、`ask`、`bids`、`asks`、`last`、`volume` 和毫秒 `timestamp`。最小价位见 `ctx.tick_size`。
- `ctx.quote.volume` 是原始成交量，缺失时为 `None`。`volume_is_cumulative` 表示它是累计读数。
- `ctx.market_volume` 返回从本腿首次读取开始的市场量。增量按收到的行情帧计入。累计量以首次读取为起点，重复或迟到的读数不重复计量。缺失观测或新时间点的累计量回退时报告行情不可用。
- `await ctx.next_quote()` 合并尚未消费的更新。需要每一帧时用 `async for quote in ctx.quotes()`，从开始迭代时订阅。处理速度须跟上输入，未读帧占用内存。
- `await ctx.next_trade()` 读取本腿自己的成交。
- `await ctx.next_market_trade()` 从首次调用起逐笔读取市场成交。等待订阅确认期间收到的成交也会排队，确认失败则丢弃并报错。订阅成功后，等待下一笔成交超时返回 `None`。未读成交占用内存。
- `ctx.now`、`ctx.start`、`ctx.elapsed`、`await ctx.sleep(seconds)` 和 `await ctx.until(timestamp)` 共用单调秒时钟。不要向 `until` 传交易所毫秒时间戳。
- 同步模型可用 `await ctx.compute(predict, quote)` 移出事件循环。纯 Python 重计算宜放入独立进程或异步服务。模型返回后按需重读行情，原报价仍受时效约束。

## 股指平今转锁仓

CTP 与天勤的平仓规则支持 IF、IH、IC、IM，默认开启「平今转锁仓」，适用于各算法的常规调仓。
有今仓的方向保留全部持仓，通过反向开仓达到净仓目标；下一交易日的调仓会清理多余旧仓。
每条腿确认实际多空持仓后才继续，部分成交、持仓未知或未收敛时停止后续开仓。
清仓入口及风险品种直接平仓，不转锁仓；即使净仓为零，也核对并清理两边的实际持仓。

配置使用 `futures_close_policy.avoid_close_today` 品种列表。旧配置缺少字段时默认开启四个股指品种，
显式保存 `[]` 表示关闭。弹窗完成后仍需保存账户，设置只影响后续执行。
锁仓继续占用资金；没有下一次调仓不会主动解锁。关闭开关前应先解锁，或使用清仓入口处理已有双向仓。
