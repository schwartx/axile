"""用最近一次执行快照中的字段生成并发送飞书 Card 2.0 简报。"""

import os

from axile.common.feishu import push_feishu_card
from axile.common.notification_context import AccountNotificationContext

DETAIL_LIMIT = 10


def notify(context: AccountNotificationContext) -> None:
    execution = context.get("execution")
    if context.get("event_type") != "execution.finished" or execution is None:
        return

    account_id = context["account"].get("id")
    if account_id is None:
        raise RuntimeError("执行快照缺少账户 ID，请用包含账户信息的执行记录试跑")
    key_name = f"AXILE_NOTIFY_FEISHU_KEY_{account_id}"
    key = os.environ.get(key_name, "").strip()
    if not key:
        raise RuntimeError(f"请在 Axile 服务进程的环境变量中设置 {key_name}")

    fields = context["default_feishu_variables"]
    test_prefix = "【测试】" if context.get("is_test") else ""
    lines = [
        f"执行状态：{execution['status']}",
        f"总资产：{fields['total_assets']} · 可用资金：{fields['available_cash']}",
        f"持仓市值：{fields['market_value']}",
    ]

    if context.get("positions") is None:
        lines.append("\n**持仓：未获取**")
    else:
        positions = context["positions"]
        lines.append(f"\n**持仓 · {len(positions)} 条（最多展示 {DETAIL_LIMIT} 条）**")
        for position in positions[:DETAIL_LIMIT]:
            lines.append(f"- {position['symbol']} · {position['direction']} · 数量 {position['volume']}")

    trades = fields["trades"]
    lines.append(f"\n**成交 · {len(trades)} 笔（最多展示 {DETAIL_LIMIT} 笔）**")
    for trade in trades[:DETAIL_LIMIT]:
        lines.append(
            f"- {trade['symbol']} · {trade['operate']} · 成交量 {trade['volume']} · 成交价 {trade['price']}"
        )

    card = {
        "schema": "2.0",
        "header": {
            "title": {"tag": "plain_text", "content": f"{test_prefix}账户执行简报"},
            "subtitle": {"tag": "plain_text", "content": f"{fields['account_mark']} · {fields['dt']}"},
        },
        "body": {"elements": [{"tag": "markdown", "content": "\n".join(lines)}]},
    }
    try:
        push_feishu_card(card, key, timeout=8)
    except (OSError, RuntimeError) as exc:
        # 请求异常可能包含完整的 Webhook URL。
        raise RuntimeError(f"飞书推送失败（{type(exc).__name__}），请检查机器人配置和网络") from None
