# Context 查询接口

在 `calculate_portfolio(context)` 中，可以通过 Context 读取账户和行情的统一模型。常用查询可直接用下表中的跨渠道方法，需要渠道专有功能时再使用完整 executor。

## 函数契约

```python
def calculate_portfolio(context):
    return {"rb2701": 0.4, "ag2612": -0.25}
```

函数只能接收一个参数 `context`，返回权重字典，或显式的 `{"mode": "quantity", "targets": {...}}`。标的映射的键是字符串品种代码，值是有限数字，不能用布尔值。正数表示目标多头，负数表示目标空头，空字典表示目标空仓。

旧字典返回原始目标权重，之后应用账户杠杆和权重精度；显式数量模式直接给出目标数量，两种模式均保留执行控制。调用时机见[组合函数指南](/guide/functions#什么时候会调用函数)。

需要自行分配目标数量时，可调用 `context.size_weights(weights)`。它按本次调用的行情和读取时的账本状态返回换算证据，不冻结资金或持仓。零权重无需行情。缺少行情或交易规则会中止换算，返回结果时仍应检查每项的 `status` 和 `target_quantity`。提交数量目标后，执行引擎按最新账户状态重新检查。仅提供独立行情或示例快照的试跑环境没有交易账本。

## 查询方法

| 字段或方法 | 返回类型 | 含义 |
| --- | --- | --- |
| `settings` | `ContextSettings` | 只读执行配置：`long_leverage`、`short_leverage`、`weight_precision`；杠杆与执行层一致，已解析渠道默认值 |
| `account` | `UnifiedAccountAssets` | 本次调用内缓存的账户资产快照 |
| `positions` | `list[Position]` | `account.positions` 的便捷入口 |
| `get_positions(symbol=None, direction=None)` | `list[Position]` | 按标的和方向筛选持仓 |
| `get_quote(symbol, *, allow_stale=False)` | `UnifiedPriceData` | 获取并缓存统一行情。CTP 手动重算直接使用参考价，试跑时可传 `allow_stale=True` 读取参考价。 |
| `size_weights(weights)` | `dict[str, TargetSizingDecision]` | 在已连接账户上按传入的带符号权重批量换算数量，沿用执行引擎的持仓、交易单位和最低金额规则。输入已含杠杆，不再按账户精度舍入权重。 |
| `get_price(symbol)` | `float` | 统一行情的最新成交价 |
| `get_pending_orders(symbol=None)` | `list[UnifiedOrder]` | 查询未完成订单 |
| `query_trades(symbol, order_id)` | `list[TradeRecord]` | 查询指定订单的成交明细 |
| `executor` | 当前渠道执行器 | 完整、共享且常驻的执行器对象 |

![内置 Context API 的字段和方法说明](../assets/screenshots/08-reference/02-context-api.png)

## 常用模型字段

`context.settings` 固定为本次计算的配置快照，不包含渠道凭据。无账户试跑默认使用多空杠杆 `1.0`、权重精度 `0.01`，多空杠杆可在工作台临时调整并还原，不提供保存到账户或连接操作。无账户试跑不提供虚构的资产、持仓、行情或订单；实际读取这些数据或 `context.executor` 时会报错，提示先选择账户。不依赖账户的函数可自行读取外部信号并返回权重或目标数量。权重模式仍会在执行层应用对应方向的账户杠杆和权重精度；数量模式直接指定最终目标数量，跳过这两项缩放。

组合工作台的临时杠杆只覆盖本次试跑的 `settings.long_leverage` 和 `settings.short_leverage`，不修改账户配置、常驻执行器或已保存目标。调整后可直接试跑，确认后再显式保存到账户。未读取这两个字段的组合函数，其原始输出不会因临时杠杆而自动缩放。

| 模型 | 常用字段 |
| --- | --- |
| 账户资产 | `total_asset`、`available_cash`、`market_value`、`positions`、`currency`、`source` |
| 持仓 | `symbol`、`volume`、`available_volume`、`direction`、`market_value`、`avg_price` |
| 行情 | `symbol`、`last_price`、`bid_price`、`ask_price`、`timestamp`、`extra` |
| 订单 | `order_id`、`symbol`、`direction`、`volume`、`filled_volume`、`status` |
| 成交 | `trade_id`、`order_id`、`symbol`、`trade_volume`、`trade_price`、`trade_value` |

持仓方向使用 `PositionDirection`，其值包括 `多头`、`空头`、`净`。查询示例：

```python
from axile.executor.models.unified_account_assets import PositionDirection

long_positions = context.get_positions("rb2701", PositionDirection.LONG)
quote = context.get_quote("rb2701")
```

## 缓存范围

账户资产和已查询的行情只在本次函数调用内缓存，同一品种的行情会复用。下一次计算会创建新的 Context。行情 `extra` 里的渠道字段取决于所选账户的渠道。

已连接的 CTP 账户在手动重算目标或运行并保存组合时直接读取参考价，试跑可用 `allow_stale=True` 读取参考价。参考价优先取最近有效报价，缓存缺价时限时查询柜台快照。返回值保留行情时间，并设置 `extra["valuation_reference"] = True`。正式调仓使用渠道的默认取价规则。

## 完整 executor

::: warning executor 可以下单
真实账户的交易会话就绪时，`context.executor` 是实际的渠道执行器。提交委托、执行调仓或清仓也会在试跑中产生真实交易。

渠道支持独立行情时，交易会话断开后仍可试跑使用 `context.get_quote`、`context.get_price` 的函数。只有代码实际读取资产、持仓、委托或成交时，才会提示先连接交易账户。
:::

一次请求成功后，executor、回调和模块全局状态可能继续复用。修改属性、注册回调或启动永久线程时，要考虑对后续调用的影响。自行创建的资源应在 `finally` 中释放。脚本失败、超时或 Worker 异常后，系统会丢弃该 Worker，在下次调用时重建。

完整定义见 [Context 源码](https://github.com/zengbin93/axile/blob/main/axile/server/context.py) 和[统一模型目录](https://github.com/zengbin93/axile/tree/main/axile/executor/models)。
