"""
统一标准输入数据模型.

主文件只保留 ``UnifiedStandardInput`` 模型与对外导出；账户配置定义与
字典归一化辅助函数分别下沉到专用模块，减少阅读主流程时的上下文跳转。
"""

from collections.abc import Mapping
from dataclasses import dataclass, field
from typing import Annotated, cast, override

from msgspec import Meta

from axile.common.serialization import parse_input, to_payload
from axile.common.trade_channel import TradeChannel
from axile.executor.futures_close_policy import FuturesClosePolicy
from axile.executor.models.portfolio_target import PortfolioTarget, TargetMode
from axile.executor.models.unified_input_accounts import (
    AccountConfig,
    BaseAccountConfig,
    CTPAccountConfig,
    GMAccountConfig,
    TQAccountConfig,
)
from axile.executor.models.unified_input_support import (
    SymbolAlgorithms,
    TradeAlgorithm,
    TradeRule,
    _algorithm_dict,
    _as_dict,
    _as_str_list,
    _build_account_config,
    _collect_unified_input_extra,
    _get_channel_default_algorithm,
    _get_default_algorithm,
    _get_default_algorithm_method,
    _normalize_algorithm_config,
    _normalize_symbol_algorithms,
    _normalize_trade_rules_dict,
    _parse_algorithm_params_with_metadata,
    _resolve_input_channel,
    _serialize_account_config,
    _serialize_extra,
    as_timeout_int,
)

__all__ = [
    "DEFAULT_EXECUTION_TIMEOUT_SECONDS",
    "AccountConfig",
    "BaseAccountConfig",
    "CTPAccountConfig",
    "GMAccountConfig",
    "TQAccountConfig",
    "SymbolAlgorithms",
    "TradeAlgorithm",
    "TradeRule",
    "UnifiedStandardInput",
]

DEFAULT_EXECUTION_TIMEOUT_SECONDS = 180
"""执行层总超时的默认秒数。.

Notes
-----
这是「一次执行最多跑多久」的兜底额度，不是算法等成交的时长（那是各算法参数里的
``max_wait_seconds``）。取值需要明显宽于正常一次调仓的耗时，否则会把合法执行截断：
串行下单的渠道，一次执行的总时长约为 ``品种数 × max_wait_seconds``。
"""


# ==================== 主输入模型 ====================


@dataclass(kw_only=True)
class UnifiedStandardInput:
    """
    统一标准输入数据模型.

    Attributes
    ----------
    channel_type : TradeChannel
        交易渠道类型。
    account_config : AccountConfig
        账户配置对象。
    curr_target : dict[str, float]
        当前目标仓位映射。
    algorithm : TradeAlgorithm
        默认算法配置。
    symbol_algorithms : SymbolAlgorithms
        按品种覆盖的算法配置。
    trade_rules : dict[str, TradeRule]
        各品种交易规则。
    """

    # === 核心必填字段 ===
    channel_type: Annotated[TradeChannel, Meta(description="交易渠道类型")]
    account_config: Annotated[BaseAccountConfig, Meta(description="账户配置")]
    curr_target: Annotated[dict[str, float], Meta(description="当前带符号目标持仓，口径由 target_mode 决定")]
    target_mode: Annotated[TargetMode, Meta(description="目标口径：权重或渠道原生数量")] = field(default="weight")

    # === 可选字段 ===
    last_target: Annotated[dict[str, float], Meta(description="上次目标持仓权重")] = field(default_factory=lambda: {})

    # 算法配置
    algorithm: Annotated[TradeAlgorithm, Meta(description="交易算法配置")] = field(
        default_factory=_get_default_algorithm
    )
    symbol_algorithms: Annotated[SymbolAlgorithms, Meta(description="按品种覆盖的交易算法配置")] = field(
        default_factory=lambda: {}
    )
    product_algorithms: Annotated[SymbolAlgorithms, Meta(description="已按开始时间冻结的渠道品种算法")] = field(
        default_factory=dict
    )

    # 交易规则
    trade_rules: Annotated[dict[str, TradeRule], Meta(description="各品种的交易规则")] = field(
        default_factory=lambda: {}
    )
    futures_close_policy: FuturesClosePolicy = field(default_factory=FuturesClosePolicy)

    # 风控配置
    forbidden_symbols: Annotated[list[str], Meta(description="禁止交易的品种列表")] = field(default_factory=lambda: [])
    risk_symbols: Annotated[list[str], Meta(description="风险品种列表")] = field(default_factory=lambda: [])

    # 通知配置
    feishu_key: Annotated[str | None, Meta(description="飞书通知key")] = field(default=None)
    execution_notification_code: Annotated[str | None, Meta(description="执行通知函数源码；空值不通知")] = field(
        default=None
    )
    feishu_account: Annotated[dict[str, object], Meta(description="通知可使用的脱敏账户元数据")] = field(
        default_factory=lambda: {}
    )

    # 执行配置
    execution_timeout: Annotated[
        int, Meta(description="执行层总超时时间（秒）；<=0 表示不启用。与算法级 max_wait_seconds 不是一个层次")
    ] = field(default=DEFAULT_EXECUTION_TIMEOUT_SECONDS)

    # 渠道特定参数
    extra: Annotated[dict[str, object], Meta(description="渠道特定的额外参数")] = field(default_factory=lambda: {})

    @override
    def __str__(self) -> str:
        """返回便于记录日志的简要字符串表示."""
        channel = str(self.channel_type)
        algorithm_method = _algorithm_dict(self.algorithm).get("method", "Unknown")
        return f"UnifiedStandardInput(channel={channel}, symbols={len(self.curr_target)}, algorithm={algorithm_method})"

    @classmethod
    def validate_channel_account_config(cls, value: object) -> object:
        """
        使用显式渠道对应的插件模型校验账户配置.

        Parameters
        ----------
        value : object
            原始模型载荷。

        Returns
        -------
        object
            已将账户配置转换为插件模型的载荷。
        """
        if not isinstance(value, Mapping):
            return value
        payload = dict(value)
        payload["curr_target"] = PortfolioTarget.validate_targets(payload.get("curr_target"))
        channel = _resolve_input_channel(payload, None)
        plugin_defaults = _get_channel_default_algorithm(channel)
        if not payload.get("algorithm"):
            payload["algorithm"] = plugin_defaults
        raw_config = payload.get("account_config", {})
        if isinstance(raw_config, BaseAccountConfig):
            account_config_data: dict[str, object] | BaseAccountConfig = raw_config
        else:
            account_config_data = _as_dict(raw_config)
        payload["account_config"] = _build_account_config(channel, account_config_data)
        return payload

    # ==================== 验证器 ====================

    def validate_consistency(self) -> "UnifiedStandardInput":
        """
        校验输入对象的一致性并补齐派生字段.

        Returns
        -------
        UnifiedStandardInput
            校验完成后的当前输入对象。
        """
        if self.target_mode not in ("weight", "quantity"):
            raise ValueError("未知目标口径")
        PortfolioTarget.validate_targets(self.curr_target)
        self.futures_close_policy.validate_channel(self.channel_type)
        if not isinstance(self.product_algorithms, dict):
            raise ValueError("品种算法必须是对象")
        if self.product_algorithms:
            from axile.channels import get_channel
            from axile.channels.algorithm_scopes import normalize_algorithm_scopes

            normalized_products = normalize_algorithm_scopes(get_channel(self.channel_type), self.product_algorithms)
            for config in normalized_products.values():
                if not isinstance(config, dict) or not config.get("method") or "params" not in config:
                    raise ValueError("品种算法必须提供完整的 method 和 params")
            object.__setattr__(self, "product_algorithms", normalized_products)
        channel_value = str(self.channel_type)

        # 验证账户配置与渠道类型匹配
        if hasattr(self.account_config, "channel_type"):
            if self.account_config.channel_type != self.channel_type:
                raise ValueError(
                    f"账户配置渠道类型({self.account_config.channel_type}) 与指定渠道类型({self.channel_type})不匹配"
                )

        # 让 extra 中的 channel_type 始终与主字段保持同步。
        extra = _as_dict(self.extra)
        if extra.get("channel_type") != channel_value:
            extra["channel_type"] = channel_value
            object.__setattr__(self, "extra", extra)

        if self.symbol_algorithms:
            normalized: SymbolAlgorithms = {}
            for symbol, config in self.symbol_algorithms.items():
                normalized[symbol] = _normalize_algorithm_config(
                    config,
                    fallback_method=str(self.algorithm.get("method", "SINGLE-MAKER")),
                    fallback_algorithm=self.algorithm,
                )
            if normalized != self.symbol_algorithms:
                object.__setattr__(self, "symbol_algorithms", normalized)

        return self

    @classmethod
    def from_dict(
        cls,
        input_dict: dict[str, object],
        channel_type: TradeChannel | None = None,
        **_kwargs: object,
    ) -> "UnifiedStandardInput":
        """
        从字典格式创建统一输入模型.

        Parameters
        ----------
        input_dict : dict[str, object]
            原始标准输入字典。
        channel_type : TradeChannel | None, default=None
            显式指定的交易渠道类型；为空时必须由 ``input_dict`` 提供
            ``channel_type``，不会根据账户凭据字段猜测。
        **_kwargs : object
            预留的额外参数。

        Returns
        -------
        UnifiedStandardInput
            规范化后的统一输入对象。

        Raises
        ------
        ValueError
            当未明确提供渠道类型或渠道尚未注册时抛出。
        """
        # 复制字典以避免修改原始数据
        data = input_dict.copy()
        channel = _resolve_input_channel(data, channel_type)
        account_config = _build_account_config(channel, _as_dict(data.get("account_config", {})))
        default_algorithm_method = _get_default_algorithm_method(channel)
        default_algorithm = _get_channel_default_algorithm(channel)
        algorithm = _normalize_algorithm_config(
            data.get("algorithm", {}),
            fallback_method=default_algorithm_method,
            fallback_algorithm=default_algorithm,
        )
        symbol_algorithms = _normalize_symbol_algorithms(
            data.get("symbol_algorithms", {}),
            fallback_method=default_algorithm_method,
            fallback_algorithm=algorithm,
        )
        trade_rules = _normalize_trade_rules_dict(data.get("trade_rules", {}))

        # 创建实例
        feishu_key_obj = data.get("feishu_key")
        notification_code_obj = data.get("execution_notification_code")
        execution_timeout_obj = data.get("execution_timeout", DEFAULT_EXECUTION_TIMEOUT_SECONDS)
        extra = _collect_unified_input_extra(data)
        if data.get("target_mode", "weight") not in ("weight", "quantity"):
            raise ValueError("未知目标口径")

        result = cls(
            channel_type=channel,
            account_config=account_config,
            # 本接口消费完整目标：漏项等价平仓，禁止过滤无效值或把缺字段当成空组合。
            curr_target=PortfolioTarget.validate_targets(data.get("curr_target")),
            target_mode=cast("TargetMode", data.get("target_mode", "weight")),
            last_target=PortfolioTarget.validate_targets(data.get("last_target", {})),
            algorithm=algorithm,
            symbol_algorithms=symbol_algorithms,
            product_algorithms=cast("SymbolAlgorithms", data.get("product_algorithms", {})),
            trade_rules=trade_rules,
            futures_close_policy=parse_input(FuturesClosePolicy, data.get("futures_close_policy") or {}),
            forbidden_symbols=_as_str_list(data.get("forbidden_symbols", [])),
            risk_symbols=_as_str_list(data.get("risk_symbols", [])),
            feishu_key=feishu_key_obj if isinstance(feishu_key_obj, str) else None,
            execution_notification_code=notification_code_obj if isinstance(notification_code_obj, str) else None,
            feishu_account=_as_dict(data.get("feishu_account", {})),
            execution_timeout=as_timeout_int(execution_timeout_obj, DEFAULT_EXECUTION_TIMEOUT_SECONDS),
            extra=extra,
        )
        result.validate_consistency()
        return result

    # ==================== 便捷方法 ====================

    def to_dict(self) -> dict[str, object]:
        """
        转换为标准输入字典.

        Returns
        -------
        dict[str, object]
            标准输入字典。
        """
        result = {
            "channel_type": str(self.channel_type),
            "account_config": _serialize_account_config(self.account_config),
            "curr_target": self.curr_target,
            "target_mode": self.target_mode,
            "last_target": self.last_target,
            "algorithm": self.algorithm,
            "symbol_algorithms": self.symbol_algorithms,
            "product_algorithms": self.product_algorithms,
            "trade_rules": self.trade_rules,
            "futures_close_policy": to_payload(self.futures_close_policy),
            "forbidden_symbols": self.forbidden_symbols,
            "risk_symbols": self.risk_symbols,
            "execution_timeout": self.execution_timeout,
            "feishu_account": self.feishu_account,
        }

        # 添加可选字段
        if self.feishu_key:
            result = {**result, "feishu_key": self.feishu_key}
        if self.execution_notification_code:
            result["execution_notification_code"] = self.execution_notification_code

        # 添加额外字段
        if self.extra:
            extra = _serialize_extra(self.extra, channel_type=self.channel_type)
            if extra:
                result["extra"] = extra

        return result

    def parse_algorithm_params(self, algorithm_name: str) -> None:
        """
        解析默认算法配置中的参数模型.

        Parameters
        ----------
        algorithm_name : str
            算法名称，例如 ``"SINGLE-MAKER"``。

        Notes
        -----
        若 ``algorithm["params"]`` 已经是模型实例，则保持原样。
        """
        self.algorithm = self._parse_algorithm_config_params(self.algorithm, algorithm_name)

    def matches_symbol_control(self, symbol: str, codes: list[str]) -> bool:
        """历史合约名单精确匹配；新期货品种键沿用分品种算法的合约归属。"""
        return matches_symbol_control(self.channel_type, symbol, codes)

    def get_symbol_algorithm(self, symbol: str) -> TradeAlgorithm:
        """
        返回指定品种的最终算法配置.

        Parameters
        ----------
        symbol : str
            需要解析的品种代码。

        Returns
        -------
        TradeAlgorithm
            已融合默认算法与品种覆盖配置后的算法映射。

        Raises
        ------
        ValueError
            已启用品种配置，但标的无法按渠道规则识别时抛出，禁止静默回退。
        """
        if symbol in self.symbol_algorithms:
            return _normalize_algorithm_config(
                self.symbol_algorithms[symbol],
                fallback_method=str(self.algorithm.get("method", "SINGLE-MAKER")),
                fallback_algorithm=self.algorithm,
            )
        if not isinstance(self.product_algorithms, dict):
            raise ValueError("品种算法必须是对象")
        if self.product_algorithms:
            from axile.channels import get_channel
            from axile.channels.algorithm_scopes import normalize_algorithm_scopes

            plugin = get_channel(self.channel_type)
            try:
                scope = plugin.algorithm_scope_key(symbol)
                key = next(iter(normalize_algorithm_scopes(plugin, {scope: None})))
            except ValueError as error:
                raise ValueError(f"无法识别 {symbol} 的算法品种，已阻止使用账户默认算法：{error}") from error
            if key in self.product_algorithms:
                return dict(self.product_algorithms[key])
        return _normalize_algorithm_config(
            self.algorithm,
            fallback_method=str(self.algorithm.get("method", "SINGLE-MAKER")),
        )

    def get_resolved_symbol_algorithm(self, symbol: str) -> TradeAlgorithm:
        """
        返回已完成参数模型解析的品种算法配置.

        Parameters
        ----------
        symbol : str
            需要解析的品种代码。

        Returns
        -------
        TradeAlgorithm
            已解析参数模型的品种算法配置。
        """
        algorithm = self.get_symbol_algorithm(symbol)
        algorithm_name = str(algorithm.get("method", self.algorithm.get("method", "SINGLE-MAKER")))
        return self._parse_algorithm_config_params(algorithm, algorithm_name)

    def _parse_algorithm_config_params(
        self,
        algorithm: TradeAlgorithm,
        algorithm_name: str,
    ) -> TradeAlgorithm:
        """
        在可能的情况下解析算法配置中的参数模型.

        Parameters
        ----------
        algorithm : TradeAlgorithm
            待解析的算法配置映射。
        algorithm_name : str
            算法名称。

        Returns
        -------
        TradeAlgorithm
            若解析成功则返回带模型参数的配置，否则返回原配置。
        """
        return _parse_algorithm_params_with_metadata(algorithm, algorithm_name)

    def validate(self) -> None:
        """在输入入口检查本对象的业务约束。"""
        self.validate_consistency()

    @classmethod
    def prepare(cls, value):
        """在输入入口归一化历史字段和渠道标识。"""
        value = cls.validate_channel_account_config(value)
        return value


def matches_symbol_control(channel: str, symbol: str, codes: list[str]) -> bool:
    """历史合约名单精确匹配；新期货品种键沿用分品种算法的合约归属。"""
    if symbol in codes:
        return True
    if not codes or channel not in {"ctp", "tq"}:
        return False
    from axile.channels.algorithm_scopes import futures_algorithm_scope

    try:
        return futures_algorithm_scope(symbol) in codes
    except ValueError:
        # 期权、组合等没有期货算法品种，只参与上面的合约精确匹配。
        return False
