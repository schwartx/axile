"""`AbstractExecutor` 的默认能力实现.

本文件放置渠道执行器可复用、可重写的通用能力，
例如输入校验、目标仓位计算、持仓读取与符号集合推导。
"""

from __future__ import annotations

import math
import os
from collections.abc import Callable, Iterator
from contextlib import contextmanager
from typing import TYPE_CHECKING, cast

from axile.channels import get_channel
from axile.common.order_param_model import OrderParamModel
from axile.executor.algorithms.utils.clock import get_default_clock
from axile.executor.market_data_validation import (
    DEFAULT_QUOTE_MAX_AGE_SECONDS,
    QUOTE_FUTURE_TOLERANCE_SECONDS,
    MarketDataPurpose,
    market_data_error,
)
from axile.executor.models.execution_result import (
    AlgorithmResult,
    ExecutionOutcome,
    ExecutionStatus,
    TargetSizingDecision,
    TargetSizingStatus,
)
from axile.executor.models.unified_account_assets import (
    PositionQuantities,
    UnifiedAccountAssets,
)
from axile.executor.models.unified_input import UnifiedStandardInput
from axile.executor.models.unified_output import UnifiedStandardOutput
from axile.executor.models.unified_price import UnifiedPriceData
from axile.executor.models.value_conversion import PriceValueConversion
from axile.executor.pricing import Pricing
from axile.executor.session_closed import COMMON_SESSION_CLOSED, SESSION_CLOSED_MESSAGE

if TYPE_CHECKING:
    from axile.executor.abstract_executor.base import AbstractExecutor
    from axile.executor.account_orders import LedgerAdapter
    from axile.server._native._simulation import AccountLedger


def _executor(owner: object) -> AbstractExecutor:
    return cast("AbstractExecutor", owner)


def _available_cpu_count() -> int:
    """返回当前进程可用的 CPU 数，并兼容不支持 affinity 的平台."""
    try:
        affinity = os.sched_getaffinity(0)
    except (AttributeError, OSError):
        affinity = None
    if affinity:
        return len(affinity)
    return max(1, os.cpu_count() or 1)


def _system_max_parallel_symbol_workers() -> int:
    """根据执行环境推导单次调度的 symbol worker 保护上限."""
    return min(32, max(8, _available_cpu_count() * 4))


class AbstractExecutorCapabilityMixin:
    """承载渠道可复用、可重写的默认能力实现."""

    @property
    def ledger(self) -> AccountLedger:
        """所有渠道与执行会话共用适配器绑定的原生账本。"""
        return _executor(self).account_orders.ledger

    def market_data_now(self) -> float:
        """返回行情校验时钟；仿真渠道覆盖为回放时间。"""
        return get_default_clock().time()

    def _get_planning_market_data(
        self,
        symbols: list[str],
        reference_symbols: tuple[str, ...],
        capture_references: Callable[[float, dict[str, UnifiedPriceData]], None],
    ) -> dict[str, UnifiedPriceData]:
        """获取必需报价；渠道可以回调交付采样时刻和已有参考价，无需等待参考价。"""
        return dict(_executor(self).get_market_data(symbols)) if symbols else {}

    @contextmanager
    def _execution_book(self, execution: str | None) -> Iterator[LedgerAdapter]:
        """渠道可在读取同一份账本期间保护会话身份。"""
        book = _executor(self).account_orders
        book.require_execution(execution)
        yield book

    def read_execution_position(self, execution: str | None, symbol: str) -> PositionQuantities | None:
        """读取执行期间单合约数量，不构造账户资产快照。"""
        with self._execution_book(execution) as book:
            return book.read_position(symbol, execution)

    def read_execution_assets(self, execution: str | None, symbol: str | None = None) -> UnifiedAccountAssets:
        """按执行会话读取本品种已核清的持仓。"""
        if execution is None:
            raise RuntimeError("当前执行未绑定账户")
        return _executor(self).account_orders.read_assets(symbol, execution=execution)

    def initial_account_assets(self, standard_input: UnifiedStandardInput | None = None) -> UnifiedAccountAssets:
        """资金链、清仓和规划复用同一轮起始观测，禁止从新连接续跑旧资金链。"""
        owner = _executor(self)
        execution = owner.account_execution_id or owner.account_orders.execution
        if owner.account_orders.execution is not None:
            return owner.read_execution_assets(execution)
        if standard_input and standard_input.extra.get("require_portfolio_positions"):
            raise RuntimeError("资金链账户会话已丢失，请重新运行资金链")
        return owner.get_account_assets()

    def market_data_error(
        self, quote: UnifiedPriceData | None, *, purpose: MarketDataPurpose = "order", now: float | None = None
    ) -> str | None:
        """复用追价的默认时效；具体渠道可补充交易日和盘口约束。"""
        # 无账户连接的回放执行器按回放时间校验，防止使用未来行情。
        live_account = getattr(self, "account_config", None) is not None
        return market_data_error(
            quote,
            now=self.market_data_now() if now is None else now,
            max_age=DEFAULT_QUOTE_MAX_AGE_SECONDS,
            purpose=purpose,
            future_tolerance=QUOTE_FUTURE_TOLERANCE_SECONDS if live_account else 0.0,
        )

    def _create_non_trading_output(self, standard_input: UnifiedStandardInput) -> UnifiedStandardOutput:
        """
        创建休市跳过输出；有待核对的委托或仓位时返回受阻。

        Parameters
        ----------
        standard_input : UnifiedStandardInput
            当前执行使用的统一输入对象。

        Returns
        -------
        UnifiedStandardOutput
            无待核对的委托和仓位时为 ``NOOP``，否则为 ``BLOCKED``。
        """
        executor = _executor(self)
        runtime = executor.require_execution_runtime()
        empty_assets = UnifiedAccountAssets.unavailable()
        retained = executor.account_orders.snapshot()["data"]
        extra = standard_input.extra
        reason_code, error = COMMON_SESSION_CLOSED, None
        if extra.get("pending_order_terminals"):
            reason_code, error = "COMMON.ORDER.TERMINAL_UNCONFIRMED", "非交易时段，仍有未决委托"
        elif retained:
            error = "非交易时段，仍有未决委托"
        elif extra.get("pending_positions") or executor.ledger.has_pending_positions():
            reason_code, error = "COMMON.POSITION.UNCONFIRMED", "非交易时段，仍有成交后的持仓待核对"

        symbol_results = {
            symbol: AlgorithmResult(
                symbol=symbol,
                status=ExecutionStatus.BLOCKED,
                error="非交易时段，仍有未决委托",
                reason_code=COMMON_SESSION_CLOSED,
                orders=[order for order in retained if order.symbol == symbol],
            )
            for symbol in {order.symbol for order in retained}
        }

        return UnifiedStandardOutput(
            account_assets=empty_assets,
            memory={"message": SESSION_CLOSED_MESSAGE},
            symbol_results=symbol_results,
            outcome=ExecutionOutcome.BLOCKED if error else ExecutionOutcome.COMPLETED,
            outcome_reason=error or SESSION_CLOSED_MESSAGE,
            status=ExecutionStatus.BLOCKED if error else ExecutionStatus.NOOP,
            error=error,
            reason_code=reason_code,
            execution_time=runtime.elapsed_seconds(),
            channel_type=executor.channel_type,
            inputs=standard_input,
        )

    def _max_parallel_symbol_workers(self) -> int:
        """
        返回系统保护与渠道能力共同允许的最大品种并发数.

        Returns
        -------
        int
            环境保护上限与可选渠道上限的较小值；渠道未注册时安全回退为 ``1``。
        """
        executor = _executor(self)
        try:
            channel_limit = get_channel(executor.channel_type).max_parallel_symbols
        except KeyError:
            return 1
        system_limit = _system_max_parallel_symbol_workers()
        return system_limit if channel_limit is None else min(system_limit, channel_limit)

    @property
    def order_param_model(self) -> OrderParamModel:
        """
        返回当前渠道的订单参数模型.

        Returns
        -------
        OrderParamModel
            渠道插件声明的模型；渠道未注册或插件未声明时安全回退为
            ``UNKNOWN``,由算法层按"歧义即失败"处理。
        """
        executor = _executor(self)
        try:
            return get_channel(executor.channel_type).order_param_model
        except KeyError:
            return OrderParamModel.UNKNOWN

    def _normalize_symbol(self, symbol: str) -> str:
        """返回当前渠道在统一层使用的规范 symbol."""
        return symbol

    def _market_data_order_symbols(self, symbol: str) -> tuple[str, str]:
        """返回公开下单行情的查询代码和统一代码。"""
        return symbol, symbol

    def _market_data_matches_order_symbol(self, symbol: str, quote: UnifiedPriceData) -> bool:
        """检查报价是否属于公开下单品种。"""
        return quote.symbol == self._market_data_order_symbols(symbol)[1]

    def _normalize_standard_input(self, standard_input: UnifiedStandardInput) -> UnifiedStandardInput:
        """返回当前渠道在 planning 前使用的标准输入."""
        return standard_input

    def _normalize_connected_standard_input(self, standard_input: UnifiedStandardInput) -> UnifiedStandardInput:
        """在渠道连接及其运行时目录就绪后规范化标准输入."""
        return standard_input

    def _prepare_instrument_catalog(self, standard_input: UnifiedStandardInput) -> None:
        """渠道可在 planning 前准备本次所需合约资料。"""

    def _release_instrument_catalog(self) -> None:
        """渠道可在执行结束时解除固定资料副本。"""

    def _validate_input(self, standard_input: UnifiedStandardInput) -> None:
        """
        执行通用输入验证.

        Parameters
        ----------
        standard_input : UnifiedStandardInput
            待校验的统一输入对象。

        Raises
        ------
        ValueError
            当账户配置缺失时抛出。
        """
        executor = _executor(self)

        # 空字典是合法空仓目标，已有持仓由 planning 补为零权重。
        if not standard_input.account_config:
            raise ValueError("账户配置不能为空")

        executor.logger.info(f"输入参数验证通过 - 目标持仓: {standard_input.curr_target}")

    def sizing_inputs(
        self, symbol: str, weight: float, price: float, assets: UnifiedAccountAssets, rule: dict[str, object]
    ) -> Pricing | TargetSizingDecision:
        """读取渠道提供的外部定量条件。"""
        volume = rule.get("最小交易单位", 1)
        step = float(volume) if isinstance(volume, int | float) and not isinstance(volume, bool) else 1.0
        precision = rule.get("quantity_precision")
        mode = "quantity" if rule.get("sizing_mode") == "quantity" else "weight"
        return Pricing(
            "spot",
            mode,
            price,
            step=step,
            precision=precision if type(precision) is int else None,
            notional=_executor(self).get_min_notional(symbol) if weight else None,
        )

    def pricing(
        self,
        symbol: str,
        weight: float,
        assets: UnifiedAccountAssets,
        quote: UnifiedPriceData | None,
        rule: dict[str, object],
    ) -> Pricing | TargetSizingDecision:
        """换算和校验共用同一帧，零目标不要求等到新报价。"""
        owner = _executor(self)
        if not weight:
            return self.sizing_inputs(symbol, weight, 0.0, assets, rule)
        if quote is None:
            code = "COMMON.SIZING.MISSING_MARKET_DATA"
        elif quote.symbol != symbol or owner.market_data_error(quote, purpose="sizing"):
            code = (
                "COMMON.SIZING.INVALID_PRICE"
                if not math.isfinite(quote.last_price) or quote.last_price <= 0
                else "COMMON.MARKET_DATA.UNAVAILABLE"
            )
        else:
            return self.sizing_inputs(symbol, weight, quote.last_price, assets, rule)
        return TargetSizingDecision(
            symbol=symbol,
            status=TargetSizingStatus.UNAVAILABLE,
            reason_code=code,
            account_weight=weight,
            equity=assets.total_asset,
        )

    def _get_execution_value_conversion(
        self, symbol: str, account_assets: UnifiedAccountAssets
    ) -> PriceValueConversion | None:
        """返回规划快照的金额换算依据；默认渠道保持原有原生金额口径。"""
        return None
