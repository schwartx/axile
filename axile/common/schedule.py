"""账户进程与服务端预览共用的调仓计划。"""

from axile.brokers.gm_sessions import GMSessionSettings
from axile.brokers.rebalance_signal import schedule_broker
from axile.common.china_stock import STOCK_SPECIAL_WINDOWS
from axile.common.cron import Cron


def effective_cron(cron_expr: str, broker_type: object, sessions: GMSessionSettings | None = None) -> Cron | None:
    """合并 GM 独立阶段时间，空表达式始终表示关闭自动调仓。"""
    if not cron_expr or not cron_expr.strip():
        return None
    if str(broker_type) == "gm" and sessions is not None:
        for name in STOCK_SPECIAL_WINDOWS:
            session = getattr(sessions, name)
            if session.enabled:
                hour, minute = session.time.split(":")
                cron_expr += f"|{int(minute)} {int(hour)} * * *"
    return Cron(cron_expr)


def account_cron(account) -> Cron | None:
    """从已保存的账户快照构造调仓计划。"""
    if not account.is_started or account.archived_at or not account.portfolio_id:
        return None
    sessions = GMSessionSettings.from_broker_options(account.broker_options)
    return effective_cron(account.cron_expr, schedule_broker(account), sessions)
