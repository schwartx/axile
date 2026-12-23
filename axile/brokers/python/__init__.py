"""Python 适配器的无会话请求。"""

import importlib.util

from axile.brokers.python.registry import find_broker_plugin, get_broker_plugin, list_brokers
from axile.shared.serialization import parse_input, to_payload


def manifest(broker_type: str | None) -> dict | list | None:
    """仅列举接口时探测依赖，单个账户查询不扫描其他 SDK。"""
    if broker_type is None:
        return [dict(p.manifest, missing_packages=_missing_packages(p)) for p in list_brokers()]
    plugin = find_broker_plugin(broker_type)
    return plugin.manifest if plugin else None


def _missing_packages(plugin):
    missing = []
    for package in plugin.manifest.get("required_modules", ()):
        try:
            found = importlib.util.find_spec(package) is not None
        except (ImportError, ValueError):
            found = False
        if not found:
            missing.append(package)
    return missing


def validate_config(request: dict) -> dict:
    """校验 SDK 参数，去掉当前连接模式下不可见的字段。"""
    plugin = get_broker_plugin(request["broker_type"])
    config = request["account_config"]
    try:
        validated = parse_input(plugin.account_config_model, config)
    except ValueError as exc:
        raise ValueError(f"account_config: {exc}") from exc
    normalized = to_payload(validated, mode="json", exclude_none=True, exclude={"broker_type"})
    for field in plugin.manifest["descriptor"]["account_form"]["fields"]:
        condition = field.get("visible_when")
        if condition is not None and normalized.get(condition["field"]) != condition["equals"]:
            normalized.pop(field["name"], None)
    return normalized


def validate_schedule(request: dict) -> dict:
    """专属排程的格式和适用范围由插件声明。"""
    plugin = get_broker_plugin(request["broker_type"])
    model = plugin.schedule_settings_model
    if model is None:
        raise ValueError(f"交易接口 {request['broker_type']} 不支持专属调度配置")
    settings = parse_input(model, request["settings"])
    if request["target"] is not None and hasattr(settings, "validate_target"):
        settings.validate_target(request["target"], request["market"])
    return to_payload(settings, mode="json")


def algorithm_scopes(request: dict) -> list[str]:
    """使用插件自己的品种代码规则。"""
    plugin = get_broker_plugin(request["broker_type"])
    normalize = plugin.algorithm_scope_key
    if normalize is None:
        raise ValueError("交易接口未声明自定义品种算法规则")
    return [normalize(code) for code in request["codes"]]
