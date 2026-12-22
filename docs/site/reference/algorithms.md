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
- 掘金的股票和 ETF 需使用带交易所的完整证券代码，如 `600000.SH` 或 `SHSE.600000`，两种写法指向同一证券。这里只校验格式，不核验证券与交易所的归属关系；格式合法但交易所填错时，会匹配不到实际标的。
- 其他交易接口的格式由对应插件声明，后端按账户交易接口校验，不接受通配符。规范化后重复的品种配置会被拒绝。
- 已配置品种先匹配自己的时段；未命中时用品种默认算法，不再继承账户时段。不同品种的时段可以相同，每个品种内部不能重叠。
- 所有品种用同一次调仓开始时间选择完整配置并冻结；清仓继续使用账户清仓算法，调仓与清仓分别计时，各品种共用本轮截止时间。
- 启用品种配置后，执行标的无法解析为交易接口支持的品种时明确报错，不会静默使用账户默认算法；合法但没有单独配置的品种仍使用账户默认。期货代码校验使用本地品种表；掘金及其他插件的格式校验不代表查询柜台确认标的存在。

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

自定义算法也能声明同样的参数组。在布尔字段的 schema 上用 `x-controls` 列出本组字段名，按列表顺序展开，组在开关的 `x-order` 位置显示。每个子项只属于一个组。收起后保留参数值，启用条件由算法参数模型校验。字符串枚举数组（`type: array`，`items.enum` 为字符串列表）显示为多选，标签读取字段的 `x-enum-labels`。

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

- [单边挂单](https://github.com/zengbin93/axile/blob/main/axile/algorithms/defaults/single_maker/README.md)
- [TWAP](https://github.com/zengbin93/axile/blob/main/axile/algorithms/defaults/twap/README.md)
- [POV](https://github.com/zengbin93/axile/blob/main/axile/algorithms/defaults/pov/README.md)

## 开发自定义下单算法

一个文件即可声明策略。每次调用处理一个品种的一个执行阶段。以下算法使用本方报价，等五秒后按当时盘口改价，再等五秒撤余单。

```python
from axile.algorithms.api import ALL_ORDER_PARAM_MODELS, register_algorithm


@register_algorithm("TWO-QUOTES", order_param_models=ALL_ORDER_PARAM_MODELS)
async def main(ctx):
    if not ctx.available:
        return
    quote = ctx.quote
    order = await ctx.submit(price=quote.bid if ctx.buy else quote.ask)
    if await order.wait(timeout=5) != "timeout":
        return
    quote = ctx.quote
    await order.replace(price=quote.bid if ctx.buy else quote.ask)
    if await order.wait(timeout=5) == "timeout":
        await order.cancel()
```

在高级设置点击“添加算法目录”，进入存放脚本的文件夹。目录选择器会自动显示当前层发现的算法名称和来源脚本；没有算法或存在读取问题时，不能使用该目录。只检查当前层普通 `.py` 文件，不递归扫描子目录，不导入执行脚本，也不读取 `pyproject.toml`。脚本无需打包安装。

例如代码位于 `my-axon-algorithms/src/my_axon_algorithms/prev_vwap_open.py`，需要在选择器中进入 `src/my_axon_algorithms`。项目根目录没有直接声明算法时，会提示继续进入子文件夹。

预览通过单线程 Rust 专用识别器查找模块顶层 `@register_algorithm("名称")` 与对应的函数，支持多行参数、注释和普通字符串。名称不是直接字符串时，先展示文件和函数入口，用户点击“加载文件”后执行 Python 导入并显示实际注册算法；浏览不会解析名称依赖或执行脚本。注册器别名不属于识别范围；已安装的算法包仍可使用折叠的“按模块名添加（高级）”。

确认目录后保存并重启，系统加载当前层声明算法的脚本，并检查注册结果及来源。静态发现不代表脚本已成功加载，依赖缺失或运行时注册错误会明确报错。界面根据实际注册元数据中的参数模型、交易接口和槽位显示参数并筛选可选算法。

### 参数和运行状态

`ctx.params` 只读。同一轮执行中，使用相同算法配置的标的共享参数，重新规划也沿用这份参数。每个标的的进度单独保存在 `ctx.memory`，例如用 `ctx.memory["remaining"] = ctx.params.slices - 1` 记录剩余片数。

用 `ctx.rules.get("price")` 读取当前标的的交易规则。规则及其嵌套数据只读，同一轮重新规划时保持不变。需要在执行中更新的值写入 `ctx.memory`。

自定义参数类及其嵌套模型使用 `@dataclass(kw_only=True, frozen=True)`。继承 `BaseAlgorithmParams` 或 `ChaseParamsMixin` 的旧脚本也要加上 `frozen=True`。未声明参数类时，可以按键读取传入的配置。执行时字典变为只读映射，数组变为元组，集合变为 `frozenset`。账户中保存的 JSON 格式不变。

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
| `await ctx.submit(price=..., quantity=...)` | 取得发送回执后返回句柄。省略数量时使用允许量，市价单用 `market=True`。交易所可以随后拒绝。 |
| `order.snapshot()` | 读取实际订单编号、价格、成交和占用。状态包括 `sent`、`accepted`、`partial`、`reconciling`、`filled`、`cancelled`、`rejected`。 |
| `await order.wait(timeout=5)` | 核清后返回终态，或返回 `timeout` 且保留委托。加 `or_quote=True` 时新行情也可返回 `quote`。 |
| `await order.cancel()` | 等待终态和成交核清，返回最终状态。期限内未核清会抛出 `COMMON.ORDER.TERMINAL_UNCONFIRMED`，保留占用。 |
| `await order.replace(price=...)` | 先确认撤销，扣除迟到成交，按当前可用量补余单。返回同一逻辑句柄，原单全成时不补。 |

需要在原单撤销后重新定价时，先用 `await order.cancel(for_replace=True, timeout=...)` 预判补单额度并等待撤单核清。返回 `cancelled` 后重读 `ctx.quote`，符合条件才用原句柄 `order.replace` 补报，传入剩余时间。直接传固定价格给 `order.replace` 会沿用原报价决策。

改价的 `timeout` 包括流控排队、撤单核清和发送前复核。如果下单额度在截止前不会恢复，引擎保留原挂单，抛出 `ExecutionError`，错误码为 `COMMON.ACCOUNT_CONTROL.REPLACE_DEFERRED`。有恢复时间时，`exc.retry_after` 给出建议等待秒数。算法可以等待原单成交或额度恢复，随后重读行情。这个提示不预占额度，其他品种可能在此期间使用额度。

如果排队期间原单成交，撤单和改价会在成交核清后返回已成交的句柄状态。若已撤单、补单尚未发送就超过截止时间，操作返回 `COMMON.EXECUTION.TIMEOUT` 异常，原单的实际状态仍可通过句柄读取。

明确拒单和发送结果未知分别报告 `COMMON.ORDER.REJECTED` 和 `COMMON.ORDER.SEND_UNKNOWN`。未知发送或撤单未核清时不得直接重试。策略返回后引擎负责收尾，报表以账本核算为准。需要跨轮挂单时可在提交时传 `retain=True`，仅适用于有持久化审计的非清仓任务。

### 行情和时间

- `ctx.quote` 读取最新盘口，含 `bid`、`ask`、`bids`、`asks`、`last`、`volume` 和毫秒 `timestamp`。最小价位见 `ctx.tick_size`。
- `ctx.quote.volume` 是原始成交量，缺失时为 `None`。`volume_is_cumulative` 表示它是累计读数。
- `ctx.market_volume` 返回从本腿首次读取开始的市场量。增量按收到的行情帧计入。累计量以首次读取为起点，重复或迟到的读数不重复计量。缺失观测或新时间点的累计量回退时报告行情不可用。
- `await ctx.next_quote()` 合并尚未消费的更新。需要每一帧时用 `async for quote in ctx.quotes()`，从开始迭代时订阅。处理速度须跟上输入，未读帧占用内存。
- `await ctx.next_trade()` 消费自己的成交，`await ctx.next_market_trade()` 消费交易接口支持的市场成交流。超时返回 `None`，不支持市场逐笔的交易接口会明确报错。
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
