# 通知函数

账户通知函数接收执行事件的脱敏快照。可以用 `def notify(context)` 或 `async def notify(context)` 定义入口，只能接收一个位置参数。

## 配置账户通知 {#account-setup}

1. 在 Axile 左侧进入「账户」，打开目标账户的「编辑」→「基本信息」，找到「执行通知」。
2. 首次配置自定义函数，从 Webhook 下方点「高级设置 · 自定义执行通知函数」。账户已使用自定义函数时，在「通知方式」一行点「编辑与测试」。也可以在账户详情页点击执行状态旁的「通知未设置」或铃铛图标，直接打开编辑器。
3. 在编辑器粘贴完整的 `notify(context)` 脚本。将「试跑事件」设为「执行完成」，点「试跑函数」，查看「试跑结果」。账户需要已有执行记录。
4. 确认「试跑结果」后点「保存」。试跑只运行当前草稿，保存后该账户的后续执行才使用新脚本。

切换到自定义通知会清除账户原先保存的飞书 Webhook。要换回默认通知，在「基本信息 → 执行通知」点「重置为默认」，重新填写 Webhook 并保存。

## 最小可运行示例

下面的示例只打印本地摘要，不发送外部消息：

<<< ../examples/notify_summary.py

## 飞书 Card 2.0 执行简报示例 {#feishu-card}

1. 在飞书群添加自定义机器人，从 Webhook 地址 `https://open.feishu.cn/open-apis/bot/v2/hook/<机器人 Key>` 取最后一段。在启动 Axile 的终端或服务管理器中，将这段 Key 注入服务进程的环境变量 `AXILE_NOTIFY_FEISHU_KEY`，再启动或重启服务。不同账户要用不同机器人时，可以为每个机器人设置单独的环境变量，并将对应账户脚本中的 `WEBHOOK_KEY_ENV` 改成变量名，例如 `AXILE_NOTIFY_FEISHU_KEY_42`。
2. 将下方完整脚本粘贴到[账户通知编辑器](#account-setup)。它使用 `push_feishu_card` 发送执行状态、资产、持仓和成交简报，跳过「补发取消」事件。
3. 选择「执行完成」并点「试跑函数」。示例会把最近一次执行快照中的数据发送到配置的飞书群，标题会标记「测试」。请先核对收件群和卡片内容，再保存脚本。

Axile 的 `push_feishu_card` 会用裸 Key 拼接 Webhook 地址，并为卡片加上 `msg_type: interactive` 请求外层。如果机器人启用了「签名校验」，请在自定义函数中使用支持签名的发送方式。启用关键词或 IP 白名单时，请核对卡片内容和服务出口是否符合机器人的设置。[飞书自定义机器人使用指南](https://open.feishu.cn/document/client-docs/bot-v3/add-custom-bot)

自定义函数在试跑和正式执行时收到的 `AXILE_ACCOUNT_FEISHU_KEY` 都为空。将机器人 Key 存在服务进程的环境配置中，避免写进函数源码、通知正文或日志。

<<< ../examples/notify_feishu_card.py

## 事件与可选字段

| 字段 | 含义 |
| --- | --- |
| `event_type` | `execution.finished` 或 `supplement.cancelled` |
| `account` | 账户 ID、名称、市场和渠道，不包含连接凭据 |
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

## 试跑与保存

账户已有执行记录后，点击“试跑函数”，使用最近一次执行的脱敏快照运行当前草稿，不用先保存，也不会为获取试跑数据连接渠道。可选择执行完成或取消补发事件；两类试跑的顶层 `is_test` 都为 `True`。执行完成事件还保留 `execution.is_test`，取消补发事件的 `execution` 为 `None`。

试跑可能发送真实外部消息。接入外部服务的函数可以先检查：

```python
def notify(context):
    if context.get("is_test"):
        return
    # 在这里处理真实事件，并为外部请求设置超时
```

后续账户通知只使用已保存的函数。每个账户最多保存一个，清空后保存即可关闭通知。

## 运行边界

函数在独立进程中运行，最长 15 秒，普通返回值会被忽略。异步入口会等待完成，入口结束后取消尚未完成的后台任务。不支持生成器入口。

通知失败时会记录错误，交易结果不受影响，也不会自动补发默认飞书卡片。外部请求的超时要短于函数的运行时限。

默认飞书通知通过子进程环境变量 `AXILE_ACCOUNT_FEISHU_KEY` 读取账户的机器人 Key。保存自定义通知函数会清空账户 Key，试跑自定义函数时该变量也为空；函数需自行配置通知渠道和凭据。未保存或取消编辑不会修改已保存配置。密钥不要放进通知正文或日志。默认飞书通知本身也是可编辑函数。

系统执行告警位于“系统告警”，账户执行通知位于账户设置，它们接收的事件与字段不同。完整账户通知定义见[通知上下文源码](https://github.com/schwartx/axile/blob/main/axile/common/notification_context.py)。
