"""为原生通知服务隔离执行用户的 Python 函数。"""

from dataclasses import asdict

from axile.main.execution.notification_data import run_account_notification
from axile.shared.notification_function import run_notification_function


def run_account(code: str, context: dict, account_id: int, feishu_key: str | None) -> dict:
    """按脚本声明补齐通知上下文，在独立子进程执行账户函数。"""
    return asdict(run_account_notification(code, context, account_id=account_id, feishu_key=feishu_key))


def run_system(code: str, context: dict, key: str) -> dict:
    """隔离执行系统通知函数。"""
    return asdict(run_notification_function(code, context, system_feishu_key=key))
