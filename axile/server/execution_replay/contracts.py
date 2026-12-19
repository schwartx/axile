"""回放输入的 JSON 和安全字段校验；状态投影由 Rust 负责。"""

import json
import math
from collections.abc import Mapping

MAX_SAFE_INTEGER = 2**53 - 1
MAX_FREEZE_BYTES = 512 * 1024
MAX_FREEZE_NODES = 16_384

DATA_FIELDS = frozenset(
    "symbol symbols source source_time_us received_time_us execution_id origin operation command_id phase "
    "error_type success order_id direction order_type price quantity ending_reason is_maker "
    "bids asks available_depth depth_coverage book_valid valid_until_us last_price last_price_kind volume volume_kind".split()
)
_FORBIDDEN_KEYS = frozenset(
    "password passwd secret api_key apikey api_secret apisecret access_token refresh_token authorization credentials "
    "account_password broker_password private_key privatekey signing_key auth_token cookie cookies session_token "
    "account_config raw raw_data raw_trade_data raw_order_data raw_position_data extra".split()
)
_TOPICS = frozenset({"/execution", "/command"})


def _number(value: int | float) -> int | float:
    if isinstance(value, int) and abs(value) > MAX_SAFE_INTEGER:
        raise ValueError("replay_integer_range")
    if isinstance(value, float) and not math.isfinite(value):
        raise ValueError("replay_nonfinite_number")
    return value


def _key_bytes(key: object) -> int:
    if not isinstance(key, str) or key.lower() in _FORBIDDEN_KEYS:
        raise ValueError("replay_forbidden_field")
    if len(key) > 128:
        raise ValueError("replay_key_budget")
    size = len(key.encode("utf-8"))
    if size > 128:
        raise ValueError("replay_key_budget")
    return size + 3


def freeze_json(value: object) -> object:
    """有界复制 JSON 原语，在分配容器前检查节点和字节预算。"""
    remaining_bytes = MAX_FREEZE_BYTES
    remaining_nodes = MAX_FREEZE_NODES

    def charge(size: int) -> None:
        nonlocal remaining_bytes
        remaining_bytes -= size
        if remaining_bytes < 0:
            raise ValueError("replay_capture_budget")

    def visit(item: object, depth: int) -> object:
        nonlocal remaining_nodes
        remaining_nodes -= 1
        if remaining_nodes < 0:
            raise ValueError("replay_structure_budget")
        if depth > 10:
            raise ValueError("replay_structure_budget")
        charge(2)
        if item is None or isinstance(item, bool):
            return item
        if isinstance(item, (int, float)):
            charge(24)
            return _number(item)
        if isinstance(item, str):
            if len(item) > MAX_FREEZE_BYTES:
                raise ValueError("replay_capture_budget")
            charge(len(item.encode("utf-8")))
            return item
        if isinstance(item, Mapping):
            if len(item) > remaining_nodes:
                raise ValueError("replay_structure_budget")
            result = {}
            for key, nested in item.items():
                charge(_key_bytes(key))
                result[key] = visit(nested, depth + 1)
            return result
        if isinstance(item, (list, tuple)):
            if len(item) > remaining_nodes:
                raise ValueError("replay_structure_budget")
            return [visit(nested, depth + 1) for nested in item]
        raise ValueError("replay_non_json_value")

    return visit(value, 0)


def freeze_data(topic: str, data: Mapping[str, object]) -> dict[str, object]:
    """只接受公共行情和执行事件。"""
    if topic not in _TOPICS and not topic.startswith(("/quote/", "/market_trade/")):
        raise ValueError("replay_unknown_topic")
    if topic.startswith(("/quote/", "/market_trade/")) and not topic.rsplit("/", 1)[-1]:
        raise ValueError("replay_missing_symbol")
    if not isinstance(data, Mapping) or len(data) > len(DATA_FIELDS) or set(data) - DATA_FIELDS:
        raise ValueError("replay_unknown_data_field")
    frozen = freeze_json(data)
    assert isinstance(frozen, dict)
    for name in ("symbol", "order_id", "execution_id", "command_id"):
        value = frozen.get(name)
        if value is not None and (not isinstance(value, str) or len(value.encode("utf-8")) > 1_024):
            raise ValueError("replay_identity_budget")
    return frozen


def encode_json(value: object) -> str:
    """编码录制上下文，禁止非有限数。"""
    return json.dumps(value, ensure_ascii=False, allow_nan=False, separators=(",", ":"))
