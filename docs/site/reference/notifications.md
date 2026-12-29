# 通知函数

账户通知函数接收执行事件的脱敏快照。可以用 `def notify(context)` 或 `async def notify(context)` 定义入口，只能接收一个位置参数。

## 最小可运行示例

下面的示例只打印本地摘要，不发送外部消息：

<<< ../examples/notify_summary.py

## 事件与可选字段

| 字段 | 含义 |
| --- | --- |
| `event_type` | `execution.finished` 或 `supplement.cancelled` |
| `account` | 账户 ID、名称、市场和交易接口，不包含连接凭据 |
| `execution` | 执行 ID、状态、结论、错误与时间；取消补发事件中可为 `None` |
| `assets` | 资产快照；部分金额可能不可用 |
| `targets` | 当前目标、上次目标与目标数量 |
| `positions` | 持仓与目标信息；资产不可用时可能为 `None` |
| `orders` / `trades` | 本次订单与成交，列表可能为空 |
| `symbols` | 品种状态、目标与订单成交计数 |
| `summary` | 汇总计数，包含 `trade_count` |
| `default_feishu_variables` | 默认飞书卡片模板变量 |
| `is_test` | 当前调用是否为试跑 |

取消补发事件可能只有账户、补发安排和上次执行信息，`summary` 等执行字段也可能缺失。读取 `execution`、资产金额、持仓和执行 ID 前，要检查是否有值。

## 按需加载执行数据

在源码顶层用列表或元组字面量声明所需的数据项，例如：

```python
NOTIFICATION_REQUIRES = ("daily_return", "supplement_history")


def notify(context):
    daily_return = context.get("performance", {}).get("daily_return")
    previous_executions = context.get("supplement_history", [])
    print(daily_return, len(previous_executions))
```

可只声明其中一项。服务端只为声明的项加载数据，适用于正式账户执行通知和试跑。

| 声明项 | 新增字段 |
| --- | --- |
| `daily_return` | `performance.daily_return`，基于本次执行对应的资产观测，扣除出入金影响。小数 `0.0036` 表示 `0.36%`。没有匹配观测或前日基准时为 `None`。 |
| `supplement_history` | `supplement_history`，补发末轮所属已完成组中的先前执行，按通知入队顺序去重。每项有 `execution`、`orders`、`trades` 及 `default_feishu_variables.trades`。当前执行仍取原有字段。非末轮为空列表，组内历史缺失时试跑或发送会报告错误。 |

## 试跑与保存

账户已有执行记录后，点击“试跑函数”，使用最近一次执行的脱敏快照运行当前草稿，不用先保存，也不会为获取试跑数据连接交易接口。可选择执行完成或取消补发事件；两类试跑的顶层 `is_test` 都为 `True`。执行完成事件还保留 `execution.is_test`，取消补发事件的 `execution` 为 `None`。

试跑可能发送真实外部消息。接入外部服务的函数可以先检查：

```python
def notify(context):
    if context.get("is_test"):
        return
    # 在这里处理真实事件，并为外部请求设置超时
```

后续账户通知只使用已保存的函数。每个账户最多保存一个，清空后保存即可关闭通知。

## 运行边界

自定义函数在主进程运行，只使用可信脚本。异步入口复用主事件循环，必须自行等待后台任务，避免阻塞调用。同步入口在线程中运行。每次调用都会重新执行脚本顶层代码。请在函数内完成本次处理，跨次需要的数据应显式保存。普通返回值会被忽略，不支持生成器入口。

通知等待上限为 15 秒，正式执行超时告警为 5 秒。超时后不会自动重发。同步线程无法强制终止，仍可能发出请求，迟到结果不会改写发送状态。

通知失败时会记录错误，交易结果不受影响，也不会自动补发默认飞书卡片。外部请求的超时要短于函数的运行时限。

默认飞书通知由 Rust 直接发送。自定义函数可用 `os.getenv("AXILE_ACCOUNT_FEISHU_KEY")` 读取当前账户的机器人 Key。凭据只注入脚本自己的 `os` 视图，不修改主进程环境。保存函数会保留当前账户的机器人。试跑优先使用本次设置，只有保存后才会更新账户。未保存或取消编辑不会修改已保存配置。密钥不要放进通知正文或日志。默认飞书通知本身也是可编辑函数。

系统执行告警位于“系统告警”，账户执行通知位于账户设置，它们接收的事件与字段不同。完整账户通知定义见[通知上下文源码](https://github.com/schwartx/axile/blob/next/axile/notifications/context.py)。
