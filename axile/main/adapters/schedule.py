"""排程预览中的交易接口专属参数由插件模型解析。"""

from axile.brokers.schedule_settings import validate_schedule_options
from axile.main.adapters import AdapterError


def broker_options(options: dict) -> dict:
    """拒绝未知交易接口和没有通过插件校验的阶段选项。"""
    try:
        return validate_schedule_options(options)
    except (ValueError, TypeError) as exc:
        raise AdapterError(
            422, [{"type": "value_error", "loc": ["body", "broker_options"], "msg": str(exc), "input": None}]
        ) from exc
