"""账户进程与服务端预览共用的调仓计划。"""

from axile.channels.gm_sessions import GMSessionSettings
from axile.channels.rebalance_signal import schedule_channel
from axile.common.cron import Cron
from axile.common.serialization import to_payload


def effective_cron(cron_expr: str, channel: object, sessions: GMSessionSettings | None = None) -> Cron | None:
    """合并 GM 独立阶段时间，空表达式始终表示关闭自动调仓。"""
    if not cron_expr or not cron_expr.strip():
        return None
    if str(channel) == "gm" and sessions is not None:
        for value in to_payload(sessions).values():
            if value["enabled"]:
                hour, minute = value["time"].split(":")
                cron_expr += f"|{int(minute)} {int(hour)} * * *"
    return Cron(cron_expr)


def account_cron(account) -> Cron | None:
    """从已保存的账户快照构造调仓计划。"""
    if not account.is_started or account.archived_at or not account.portfolio_id:
        return None
    sessions = GMSessionSettings.from_channel_options(account.channel_options)
    return effective_cron(account.cron_expr, schedule_channel(account), sessions)
