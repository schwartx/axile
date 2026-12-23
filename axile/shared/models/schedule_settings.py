"""交易接口调度配置校验；具体结构由插件声明。"""

from typing import Any

from axile.brokers import BrokerPlugin, get_broker_plugin
from axile.shared.serialization import parse_input, to_payload


def validate_schedule_options(options: dict[str, dict[str, Any]]) -> dict[str, dict[str, Any]]:
    """通过注册插件校验结构，拒绝未知交易接口和未声明的配置。"""
    validated = {}
    for broker_type, value in options.items():
        try:
            plugin = get_broker_plugin(broker_type)
            model = plugin.schedule_settings_model if isinstance(plugin, BrokerPlugin) else None
        except KeyError as exc:
            raise ValueError(f"未注册交易接口: {broker_type}") from exc
        if broker_type != plugin.descriptor.broker_type:
            raise ValueError(f"交易接口配置须使用规范标识: {plugin.descriptor.broker_type}")
        if model is None:
            raise ValueError(f"交易接口 {broker_type} 不支持专属调度配置")
        validated[broker_type] = to_payload(parse_input(model, value), mode="json")
    return validated
