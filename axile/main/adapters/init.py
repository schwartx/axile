"""初始化向导按需调用 Python 校验系统通知脚本。"""

from axile.main.adapters import AdapterError
from axile.shared.notification_config import validate_notification_config


def validate_notification(code: str) -> None:
    """用执行通知函数的 Python 运行时校验用户脚本。"""
    try:
        validate_notification_config("function", code)
    except ValueError as exc:
        raise AdapterError(422, str(exc)) from exc
