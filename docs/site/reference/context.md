# Context 查询接口

在 `calculate_portfolio(context)` 中，可以通过 Context 读取账户和行情的统一模型。下表列出跨交易接口查询方法。

## 函数契约

```python
def calculate_portfolio(context):
    return {"rb2705": 0.4, "ag2612": -0.25}
```

函数只能接收一个参数 `context`，返回权重字典，或显式的 `{"mode": "quantity", "targets": {...}}`。标的映射的键是字符串品种代码，值是有限数字，不能用布尔值。正数表示目标多头，负数表示目标空头，空字典表示目标空仓。

旧字典返回原始目标权重，之后应用账户杠杆和权重精度；显式数量模式直接给出目标数量，两种模式均保留执行控制。调用时机见[组合函数指南](/guide/functions#什么时候会调用函数)。

需要自行分配目标数量时，可调用 `context.size_weights(weights)`。它按本次调用的行情和读取时的账本状态返回换算证据，不冻结资金或持仓。零权重无需行情。缺少行情或交易规则会中止换算，返回结果时仍应检查每项的 `status` 和 `target_quantity`。每项都是只读快照。状态为 `SIZED` 时，目标数量可以是零。状态为 `UNAVAILABLE` 时，目标数量为 `None`，可查看 `reason_code`。提交数量目标后，执行引擎按最新账户状态重新检查。仅提供独立行情或示例快照的试跑环境没有交易账本。

## 为已有持仓设置保护

正式调仓时，组合函数可以为已核实的可平持仓声明保护。下例假定账户已有 3 手多头，均价为 2998。请为每笔保护保存独立的 `group_id`，后续计算时先查询，已结束的编号也不能重用。

```python
if context.conditional_detail(group_id) is None:
    context.protect_position(
        "rb2705",
        {"id": group_id, "rules": [{"kind": "stop_loss", "ticks": 5}]},
        long=True,
        quantity=3,
        average=2998,
    )
```

查询需要选定账户。声明不会开仓。账户校验目标、确认正式启动并继承补发链的接管记录后，才整批提交保护。试跑、预览、启动前取消和失效的补发计划都不会创建保护。主单成交后才激活的保护请使用[算法条件单](/reference/algorithms#账户条件单)。

## 查询方法

| 字段或方法 | 返回类型 | 含义 |
| --- | --- | --- |
| `settings` | `ContextSettings` | 只读执行配置：`long_leverage`、`short_leverage`、`weight_precision`；杠杆与执行层一致，已解析交易接口默认值 |
| `account` | `AccountAssets` | 本次调用内缓存的账户资产快照 |
| `get_account_assets()` | `AccountAssets` | 读取账户资产，选定账户试跑和调仓预览时读取已核对的账本快照 |
| `positions` | `list[Position]` | `account.positions` 的便捷入口 |
| `get_positions(symbol=None, direction=None)` | `list[Position]` | 按标的和方向筛选持仓 |
| `get_quote(symbol, *, allow_stale=False)` | `PriceData` | 获取并缓存统一行情。CTP 手动重算直接使用参考价，试跑时可传 `allow_stale=True` 读取参考价。 |
| `size_weights(weights)` | `dict[str, TargetSizingDecision]` | 在已连接账户上按传入的带符号权重批量换算数量，沿用执行引擎的持仓、交易单位和最低金额规则。输入已含杠杆，不再按账户精度舍入权重。 |
| `get_price(symbol)` | `float` | 统一行情的最新成交价 |
| `get_pending_orders(symbol=None)` | `list[Order]` | 查询未完成的普通委托。范围内有只读委托或查询不完整时会报错，请在账户的在途委托中核对。 |
| `query_trades(symbol, order_id)` | `list[Trade]` | 查询指定订单的成交明细 |
| `get_market_data(symbols)` | 字典 | 按品种批量查询行情 |

![内置 Context API 的字段和方法说明](../assets/screenshots/08-reference/02-context-api.png)

## 常用模型字段

`context.settings` 固定为本次计算的配置快照，不包含交易接口凭据。无账户试跑默认使用多空杠杆 `1.0`、权重精度 `0.01`，多空杠杆可在工作台临时调整并还原，不提供保存到账户或连接操作。无账户试跑不提供虚构的资产、持仓、行情或订单；实际读取这些数据 时会报错，提示先选择账户。不依赖账户的函数可自行读取外部信号并返回权重或目标数量。权重模式仍会在执行层应用对应方向的账户杠杆和权重精度；数量模式直接指定最终目标数量，跳过这两项缩放。

组合工作台的临时杠杆只覆盖本次试跑的 `settings.long_leverage` 和 `settings.short_leverage`，不修改账户配置或已保存目标。调整后可直接试跑，确认后再显式保存到账户。未读取这两个字段的组合函数，其原始输出不会因临时杠杆而自动缩放。

| 模型 | 常用字段 |
| --- | --- |
| 账户资产 | `total_asset`、`available_cash`、`market_value`、`positions`、`currency`、`source`、`update_time` |
| 持仓 | `symbol`、`volume`、`available_volume`、`direction`、`market_value`、`avg_price` |
| 行情 | `symbol`、`last_price`、`bids`、`asks`、`timestamp`、`trading_day`、`follow_events` |
| 订单 | `order_id`、`symbol`、`direction`、`volume`、`filled_volume`、`status` |
| 成交 | `trade_id`、`order_id`、`symbol`、`trade_volume`、`trade_price`、`trade_value` |

持仓方向使用 `PositionDirection`，其值包括 `多头`、`空头`、`净`。查询示例：

```python
from axile import PositionDirection

long_positions = context.get_positions("rb2705", PositionDirection.LONG)
quote = context.get_quote("rb2705")
```

## 缓存范围

账户资产和已查询的行情只在本次函数调用内缓存，同一品种的行情会复用。下一次计算会创建新的 Context。行情快照的可用字段取决于所选账户的交易接口。

已连接的 CTP 账户在手动重算目标或运行并保存组合时直接读取参考价，试跑可用 `allow_stale=True` 读取参考价。参考价优先取最近有效报价，缓存缺价时限时查询柜台快照。返回值保留行情时间，并设置 `valuation_reference = True`。正式调仓使用交易接口的默认取价规则。

## 查询边界

组合脚本直接通过 `context` 查询资产、行情、挂单和成交。依赖常驻账户内部属性或交易方法的脚本需要调整。

选定账户试跑和调仓预览时，`context.account`、`context.get_account_assets()` 和 `context.size_weights()` 使用已核对的账本。调用查询方法不会触发交易接口刷新，实时估值也不会更新账本。检查 `context.account.update_time` 可以确认资产快照时间。需要更新时，在「账户概览」连接账户并点击「刷新账户资产」，刷新成功后重新试跑。

正式调仓有独立的执行前核对。即使目标权重相同，资产或行情变化也会影响目标数量。试跑不会自动执行返回的目标。Python 代码仍在受信任的环境运行，请勿调用外部交易接口或遗留后台任务。

完整定义见 [Context 源码](https://github.com/schwartx/axile/blob/next/axile/portfolio/context.py) 和[统一模型目录](https://github.com/schwartx/axile/tree/next/axile/shared/models)。
