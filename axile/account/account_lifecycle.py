"""账户创建及复制时使用当前 Python 插件和算法模型校验配置。"""

from dataclasses import fields

from axile.shared.account_config import (
    account_input_error_detail,
    normalize_futures_controls,
    normalize_notification,
    validate_broker_account_config,
    validate_gm_schedule,
)
from axile.shared.adapter_input import AdapterError, parse_body
from axile.shared.db.models import Account, AccountCreate
from axile.shared.db.models.account import AccountControlConfigError
from axile.shared.db.models.account_validation import _check_algorithm_broker_compat
from axile.shared.serialization import from_payload, parse_input, to_payload


def _algorithms(account: AccountCreate) -> None:
    _check_algorithm_broker_compat(account.algorithm, account.broker_type, account.market, "下单算法")
    _check_algorithm_broker_compat(account.empty_positions_algorithm, account.broker_type, account.market, "清仓算法")


async def prepare_create(body: dict, replay: bool) -> dict | None:
    """幂等命中时只检查请求模型，不重新探测账户来源。"""
    account: AccountCreate = parse_body(AccountCreate, body)
    if replay:
        return None
    try:
        validate_gm_schedule(account.broker_type, account.market, account.broker_options)
        config = await validate_broker_account_config(account.broker_type, account.account_config, account.market)
        _algorithms(account)
        data = to_payload(account, mode="json")
        normalize_notification(data, account)
        normalize_futures_controls(data, account.broker_type)
        data["account_config"] = config
        return data
    except (AccountControlConfigError, ValueError) as exc:
        raise AdapterError(422, account_input_error_detail(exc, account.account_control_override)) from exc


async def prepare_copy(source: dict, name: str) -> dict:
    """用创建模型检查来源账户，只返回重新校验后的插件配置。"""
    try:
        payload = parse_input(
            AccountCreate,
            to_payload(from_payload(Account, source), include={item.name for item in fields(AccountCreate)})
            | {"name": name, "is_started": False, "replay_recording_enabled": False},
        )
        config = await validate_broker_account_config(payload.broker_type, payload.account_config, payload.market)
        _algorithms(payload)
        return config
    except AccountControlConfigError as exc:
        raise AdapterError(422, exc.details) from exc
    except ValueError as exc:
        raise AdapterError(422, str(exc)) from exc
