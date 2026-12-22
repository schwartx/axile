"""组合试跑所需的交易接口模型校验和隔离 Python 运行时。"""

from typing import Any

from axile.brokers import get_broker_plugin
from axile.brokers.simulation import validate_leverage
from axile.main.adapters import AdapterError, parse_body
from axile.shared.db.models.portfolio import TrialLeverageOverrides, ValidateCustomCalcRequest
from axile.shared.error_details import json_error_value
from axile.shared.portfolio_function import PortfolioFunctionError, _error_from_exception
from axile.shared.portfolio_runner import calculate_sample_portfolio
from axile.shared.serialization import copy_data, to_payload


def overrides(broker_type: str, values: dict) -> dict[str, float]:
    """沿用 Broker 的杠杆范围和步进约束。"""
    parsed = to_payload(parse_body(TrialLeverageOverrides, values), exclude_none=True)
    try:
        validate_leverage(get_broker_plugin(broker_type).descriptor, parsed)
    except (KeyError, ValueError) as exc:
        raise AdapterError(422, str(exc)) from exc
    return parsed


def sample(body: dict) -> dict[str, Any]:
    """在独立进程计算模拟目标，回传脚本输出和原始报错位置。"""
    payload: ValidateCustomCalcRequest = parse_body(ValidateCustomCalcRequest, body)
    leverage = to_payload(payload.leverage_overrides, exclude_none=True) if payload.leverage_overrides else {}
    try:
        descriptor = get_broker_plugin(payload.simulation_broker or "").descriptor
        simulation = copy_data(payload.simulation_account or descriptor.simulation_account, deep=True)
        if simulation is None:
            raise ValueError("该交易接口未提供模拟账户预设")
        simulation.validate_broker(descriptor)
        validate_leverage(descriptor, leverage)
    except (KeyError, ValueError) as exc:
        raise AdapterError(422, str(exc)) from exc
    output: dict[str, str] = {}
    try:
        target = calculate_sample_portfolio(
            payload.custom_calc_py_code,
            leverage_overrides=leverage or None,
            simulation_account=simulation,
            output=output,
        )
    except BaseException as exc:  # noqa: BLE001 - 用户脚本和子进程 IPC 错误都须保留定位信息
        error = exc if isinstance(exc, PortfolioFunctionError) else _error_from_exception(exc)
        return {"error": json_error_value({"message": str(error), **vars(error)}), "output": output}
    return {"targets": target.targets, "mode": target.mode, "output": output}
