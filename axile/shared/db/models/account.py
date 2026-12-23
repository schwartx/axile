"""已保存的账户快照。创建和更新由 Rust 校验。"""

from dataclasses import dataclass, field
from typing import Any

from axile.shared.db.models.account_settings import SupplementSettings
from axile.shared.db.models.algorithm_schedule import AlgorithmSchedule, ProductAlgorithm
from axile.shared.db.models.base import now_str
from axile.shared.db.models.performance import FeeRate, WeightType
from axile.shared.models.broker import DEFAULT_CLEAR_TIMEOUT_SECONDS, DEFAULT_EXECUTION_TIMEOUT_SECONDS


@dataclass(kw_only=True)
class Account:
    """测试与离线工具使用的账户数据。"""

    name: str
    market: str
    broker_type: str
    brokerage: str
    account_control_override: dict[str, Any] | None = None
    broker_options: dict[str, dict[str, Any]] = field(default_factory=dict)
    supplement: SupplementSettings | None = None
    portfolio_id: int | None = None
    long_leverage: float | None = None
    short_leverage: float | None = None
    algorithm_schedule: AlgorithmSchedule = field(default_factory=list)
    product_algorithms: dict[str, ProductAlgorithm] = field(default_factory=dict)
    empty_positions_algorithm: dict[str, Any] | None = None
    futures_close_policy: dict[str, Any] = field(default_factory=dict)
    backtest_weight_type: WeightType = "cs"
    backtest_fee_rate: FeeRate = 0.0
    execution_notification_code: str | None = None
    write_empty_record: int | None = None
    replay_recording_enabled: bool = False
    execution_timeout: int = DEFAULT_EXECUTION_TIMEOUT_SECONDS
    clear_timeout: int = DEFAULT_CLEAR_TIMEOUT_SECONDS
    id: int | None = None
    copied_from_account_id: int | None = None
    copied_from_account_name: str | None = None
    archived_at: str | None = None
    updated_at: str = field(default_factory=now_str)
    created_at: str = field(default_factory=now_str)

    account_control_preset: str = "default"
    account_config: dict[str, Any] = field(default_factory=dict)
    is_started: bool = False
    cron_expr: str = ""
    remark: str | None = None
    weight_precision: float = 0.01
    algorithm: dict[str, Any] = field(default_factory=dict)
    trade_rules: dict[str, Any] | None = None
    forbidden_symbols: list[str] | None = None
    risk_symbols: list[str] | None = None
    feishu_key: str | None = None
