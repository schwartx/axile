"""用插件模型校验临时连接配置；启动、超时和结果查询由 Rust 负责。"""

from axile.brokers import get_broker_plugin
from axile.brokers.connection_progress import ConnectionRun, ConnectionStep, connection_plan
from axile.main.adapters import AdapterError
from axile.shared.error_details import exception_details
from axile.shared.serialization import parse_input, to_payload


def prepare(broker_type: str, config: dict) -> dict:
    """只把规范化凭据交给验证子进程，进度快照中没有配置。"""
    try:
        plugin = get_broker_plugin(broker_type)
    except KeyError as exc:
        raise AdapterError(422, "交易接口不支持连接验证") from exc
    if plugin.descriptor.connection_validation is None or plugin.validate_connection is None:
        raise AdapterError(422, "交易接口不支持连接验证")
    try:
        validated = parse_input(plugin.account_config_model, config)
    except ValueError as exc:
        raise AdapterError(422, exception_details(exc)) from exc

    run = ConnectionRun(
        broker_type=broker_type,
        purpose="validation",
        status="queued",
        steps=[ConnectionStep(id=step.id, label=step.label) for step in connection_plan(broker_type, "validation")],
    )
    return {"progress": to_payload(run, mode="json"), "account_config": to_payload(validated, mode="json")}
