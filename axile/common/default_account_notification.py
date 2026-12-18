"""账户默认飞书通知函数的可编辑源码。"""

import html
from datetime import datetime
from decimal import ROUND_HALF_UP, Decimal
from itertools import islice
from typing import Any
from zoneinfo import ZoneInfo

from axile.common.feishu import encode_feishu_card

DEFAULT_ACCOUNT_NOTIFICATION_CODE = '''import os

from axile.common.feishu import push_feishu_card
from axile.common.notification_context import AccountNotificationContext


def notify(context: AccountNotificationContext) -> None:
    """发送与内置默认通知一致的飞书卡片。"""
    key = os.environ.get("AXILE_ACCOUNT_FEISHU_KEY")
    if not key:
        return

    if context.get("event_type") == "supplement.cancelled":
        group = context["supplement"]
        card = {
            "header": {"title": {"tag": "plain_text", "content": "剩余补发已取消"}},
            "elements": [{"tag": "markdown", "content": f"账户：{context['account'].get('name', '')}\\n原因：{group['reason']}\\n请求时间：{group['cancel_requested_at']}"}],
        }
        push_feishu_card(card, key, timeout=10)
        return

    # 保留原默认卡片的口径；可以在这里修改字段、持仓或成交的展示。
    defaults = context["default_feishu_variables"]
    variables = {
        "account_mark": defaults["account_mark"],
        "dt": defaults["dt"],
        "algorithm": defaults["algorithm"],
        "total_assets": defaults["total_assets"],
        "available_cash": defaults["available_cash"],
        "market_value": defaults["market_value"],
        "positions": defaults["positions"],
        "trades": defaults["trades"],
    }
    card: dict[str, object] = {
        "type": "template",
        "data": {
            "template_id": "AAqRUQhyOM90g",
            "template_variable": variables,
        },
    }
    push_feishu_card(card, key, timeout=10)
'''


def _plain(text: str) -> dict[str, str]:
    return {"tag": "plain_text", "content": text}


def _line(text: str) -> dict[str, object]:
    return {"tag": "div", "text": _plain(text)}


def _markdown(text: str) -> str:
    return "".join(f"&#{ord(char)};" if char in "*_~`[]#" else html.escape(char) for char in text)


def _panel(title: str, elements: list[dict[str, Any]], *, expanded: bool = False) -> dict[str, object]:
    return {
        "tag": "collapsible_panel",
        "expanded": expanded,
        "header": {
            "title": _plain(title),
            "icon": {"tag": "standard_icon", "token": "down-small-ccm_outlined", "size": "16px 16px"},
            "icon_position": "right",
            "icon_expanded_angle": 180,
        },
        "border": {"color": "grey", "corner_radius": "8px"},
        "padding": "8px",
        "vertical_spacing": "6px",
        "elements": elements,
    }


def _quantity(value: float | Decimal, unit: str, *, lots: bool = False, signed: bool = False) -> str:
    number = Decimal(str(value))
    if lots and unit == "股" and number % 100 == 0:
        number, unit = number / 100, "手"
    prefix = "+" if signed and number > 0 else ""
    return f"{prefix}{number.normalize():,f} {unit}".rstrip()


def signal_order_amount(delta: float, price: float) -> Decimal:
    """以分为单位返回调仓金额，供网页与飞书展示。"""
    return (abs(Decimal(str(delta))) * Decimal(str(price))).quantize(Decimal("0.01"), rounding=ROUND_HALF_UP)


def _money(value: Decimal) -> str:
    return f"{value:,.0f}" if value == value.to_integral_value() else f"{value:,.2f}"


def _ledger_line(ledger: dict, stock: bool) -> dict[str, object]:
    equity, cash = (Decimal(str(ledger[key])) for key in ("equity", "cash"))
    fields = [f"权益 {_money(equity)}", f"可用资金 {_money(cash)}"]
    if "margin" in ledger:
        fields.append(f"保证金 {_money(Decimal(str(ledger['margin'])))}")
        fields.append(f"资金费支出 {_money(Decimal(str(ledger['report']['funding'])))}")
    if ledger["status"] == "settled" and equity > 0 and stock:
        fields.append(f"总仓位 {(equity - cash) / equity:.2%}")
    return _line(" · ".join(fields))


def _order_heading(symbol: str, target: str, instruction: str, color: str) -> dict[str, object]:
    return {
        "tag": "column_set",
        "flex_mode": "none",
        "horizontal_spacing": "8px",
        "columns": [
            {
                "tag": "column",
                "width": "weighted",
                "weight": weight,
                "elements": [{"tag": "markdown", "content": text, "text_align": align}],
            }
            for text, weight, align in (
                (f"**{_markdown(symbol)}**　<font color='grey'>目标 {_markdown(target)}</font>", 3, "left"),
                (f"**<font color='{color}'>{_markdown(instruction)}</font>**", 2, "right"),
            )
        ],
    }


def _order_detail(
    symbol: str, delta: float, target: float, unit: str, *, lots: bool, price: float | None, ledger: dict | None
) -> list[dict[str, object]]:
    side, color = ("买入", "red") if delta > 0 else ("卖出", "green")
    target_text = _quantity(target, unit, lots=lots)
    instruction = f"{side} {_quantity(delta, unit, lots=lots, signed=True)}"
    if price is None:
        fields = ["参考价 —", "金额 —"]
    else:
        quote = Decimal(str(price))
        digits = max(2, len(f"{quote.normalize():f}".partition(".")[2]))
        label = "测算价 " if ledger and ledger["status"] != "settled" else ""
        fields = [f"{label}¥{quote:,.{digits}f}", f"金额 ¥{_money(signal_order_amount(delta, price))}"]
    if ledger and ledger["status"] == "settled":
        equity = Decimal(str(ledger["equity"]))
        if target == 0:
            fields.append("清仓")
        elif price is not None and equity > 0:
            fields.append(f"权重 {Decimal(str(target)) * Decimal(str(price)) / equity:.2%}")
    return [
        _order_heading(symbol, target_text, instruction, color),
        {"tag": "markdown", "content": "<font color='grey'>" + " · ".join(fields) + "</font>", "text_size": "notation"},
    ]


def _overflow(elements: list[dict[str, Any]], count: int, limit: int) -> None:
    if count > limit:
        elements.append(_line(f"另有 {count - limit} 项，请在 Axile 信号记录查看。"))


def _comparison_panel(label: str, comparison: dict, unit: str, limit: int) -> dict[str, object]:
    changes = comparison.get("changes") or {}
    if changes:
        elements = [
            _line(f"{symbol}  {_quantity(change['before'], unit)} → {_quantity(change['after'], unit)}")
            for symbol, change in islice(changes.items(), limit)
        ]
        _overflow(elements, len(changes), limit)
    else:
        message = {"first": "首次生成", "missing": "上一节点无结果", "unknown": "实仓未知"}.get(
            comparison["status"], "无变化" if label == "较上一节点" else "已对齐目标"
        )
        elements = [_line(message)]
    return _panel(label, elements)


def _signal_elements(
    targets: dict[str, float] | None,
    unit: str,
    *,
    error: str | None,
    lots: bool,
    adjustment: dict | None,
    order_status: str | None,
    orders: dict[str, float],
    other_targets: list[tuple[str, float]],
    node_change: dict | None,
    ledger: dict | None,
    prices: dict[str, float],
    limit: int,
) -> list[dict[str, object]]:
    if error:
        return [_line(error)]
    elements = [_ledger_line(ledger, lots)] if ledger else []
    targets_by_symbol = targets or {}
    if orders:
        details: list[dict[str, Any]] = []
        for symbol, delta in islice(orders.items(), limit):
            if details:
                details.append({"tag": "hr"})
            details.extend(
                _order_detail(
                    symbol,
                    delta,
                    targets_by_symbol.get(symbol, 0),
                    unit,
                    lots=lots,
                    price=prices.get(symbol),
                    ledger=ledger,
                )
            )
        _overflow(details, len(orders), limit)
        elements.append(_panel(f"调仓明细 · {len(orders)} 项", details, expanded=True))

    if other_targets:
        details = [_line(f"{symbol} · {_quantity(value, unit, lots=lots)}") for symbol, value in other_targets[:limit]]
        _overflow(details, len(other_targets), limit)
        label = "其他目标持仓" if orders else "目标持仓"
        elements.append(_panel(f"{label} · {len(other_targets)} 个品种", details, expanded=not orders))
    elif not orders:
        elements.append(_line("尚未计算目标持仓" if targets is None else "目标空仓"))

    if order_status is not None and order_status != "compared":
        reason = "持仓未知" if order_status == "unknown" else "持仓或目标含空头"
        elements.append(_line(f"{reason}，无法生成下单指示"))
    elif adjustment and order_status is None:
        elements.append(_comparison_panel("待调整", adjustment, unit, limit))
    if node_change:
        elements.append(_comparison_panel("较上一节点", node_change, unit, limit))
    return elements


def _signal_status(error: str | None, no_orders: bool, ledger: dict | None) -> tuple[str, str]:
    if error:
        return "信号生成失败", "orange"
    if ledger and ledger["status"] != "settled":
        return {
            "insufficient_cash": "资金不足，本次未跟随",
            "long_only": "目标含空头，本次未跟随",
            "partial": "模拟部分成交",
            "rejected": "模拟未成交",
            "liquidating": "模拟强平未完成",
            "liquidated": "模拟已强平",
        }[ledger["status"]], "orange"
    if no_orders:
        return "无需调仓", "grey"
    return ("信号持仓已更新" if ledger else "信号已生成"), "blue"


def build_signal_feishu_card(
    account: str,
    targets: dict[str, float] | None,
    unit: str,
    error: str | None = None,
    *,
    market: str = "",
    at: str | None = None,
    trigger_source: str = "",
    is_test: bool = False,
    node_change: dict | None = None,
    adjustment: dict | None = None,
    follow_ledger: dict | None = None,
    settlement_prices: dict[str, float] | None = None,
) -> dict[str, object]:
    """生成正式推送与测试共用的调仓信号简报。"""
    order_status = None
    orders: dict[str, float] = {}
    other_targets = []
    if not error:
        if adjustment and adjustment.get("kind") == "order":
            order_status = adjustment["status"] or ""
            if order_status == "compared":
                if follow_ledger and follow_ledger["status"] != "settled":
                    changes = adjustment.get("changes") or {}
                else:
                    changes = adjustment["changes"]
                orders = {symbol: change["delta"] for symbol, change in changes.items() if change["delta"]}
        other_targets = [(symbol, value) for symbol, value in (targets or {}).items() if value and symbol not in orders]
    status, color = _signal_status(error, order_status == "compared" and not orders, follow_ledger)
    title = f"{'【测试】' if is_test else ''}{account[:48]} · 调仓信号"
    timestamp = datetime.fromisoformat(at).astimezone(ZoneInfo("Asia/Shanghai")).strftime("%m-%d %H:%M") if at else ""
    trigger = {"manual": "手动生成", "scheduler": "定时生成"}.get(trigger_source)
    subtitle = " · ".join(filter(None, (market, trigger, timestamp, status)))
    for limit in (30, 15, 5, 1):
        elements = _signal_elements(
            targets,
            unit,
            error=error,
            lots=market == "A股",
            adjustment=adjustment,
            order_status=order_status,
            orders=orders,
            other_targets=other_targets,
            node_change=node_change,
            ledger=follow_ledger,
            prices=settlement_prices or {},
            limit=limit,
        )
        card: dict[str, object] = {
            "schema": "2.0",
            "config": {"update_multi": True, "width_mode": "compact", "summary": {"content": f"{title} · {status}"}},
            "header": {"title": _plain(title), "subtitle": _plain(subtitle), "template": color},
            "body": {"padding": "8px 12px", "vertical_spacing": "8px", "elements": elements},
        }
        if len(encode_feishu_card(card)) <= 19_000:
            return card
    raise ValueError("调仓信号卡片超过飞书消息体积限制")


def build_signal_feishu_context_card(context: dict[str, Any]) -> dict[str, object]:
    """将通知队列保存的信号上下文映射到卡片。"""
    account = context["account"]
    execution = context["execution"]
    return build_signal_feishu_card(
        account["name"],
        context["targets"]["current"],
        context["quantity_unit"],
        execution.get("error"),
        market=account["market"],
        at=execution.get("notified_at") or context.get("scheduled_at"),
        trigger_source=execution.get("trigger_source", ""),
        is_test=context.get("is_test", False),
        node_change=context.get("node_change"),
        adjustment=context.get("adjustment"),
        follow_ledger=context.get("follow_ledger"),
        settlement_prices=context.get("settlement_prices"),
    )


SIGNAL_NOTIFICATION_CODE = """import os

from axile.common.default_account_notification import build_signal_feishu_context_card
from axile.common.feishu import push_feishu_card


def notify(context):
    key = os.environ.get("AXILE_ACCOUNT_FEISHU_KEY")
    if not key:
        return
    push_feishu_card(build_signal_feishu_context_card(context), key)
"""
