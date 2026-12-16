"""`AbstractExecutor` 的 execution 生命周期实现.

本模块只承载 `execute()` 主流程、执行编排器构造与
execution 内部共享查询入口。
"""

from __future__ import annotations

from collections.abc import Callable, Mapping
from typing import TYPE_CHECKING, cast

from axile.executor.abstract_executor.execution_runtime_facade import (
    AbstractExecutorExecutionRuntimeFacadeMixin,
)
from axile.executor.abstract_executor.execution_runtime_host import _executor
from axile.executor.account_control.context import quota_wait_budget
from axile.executor.algorithms.utils.clock import clock_monotonic
from axile.executor.feishu_notifications import (
    FeishuNotificationSource,
    build_execution_notification_context,
    enqueue_execute_results_to_feishu,
)
from axile.executor.models.unified_input import UnifiedStandardInput
from axile.executor.termination import ExecutionTerminated

if TYPE_CHECKING:
    from axile.executor.execution_engine import ExecutionEngine
    from axile.executor.models.unified_order import TradeRecord, UnifiedOrder
    from axile.executor.models.unified_output import UnifiedStandardOutput


class AbstractExecutorExecutionLifecycleMixin(AbstractExecutorExecutionRuntimeFacadeMixin):
    """
    承载 execution 生命周期与内部共享查询实现.

    Notes
    -----
    该 mixin 只负责：

    - `execute()` 主流程
    - `ExecutionEngine` 构造
    - execution 内部共享查询 fetcher

    阅读时可以把它当成统一执行骨架：
    连接检查 -> runtime 重置 -> 交易时间判断 -> 输入校验 -> 交给 `ExecutionEngine`
    -> 异步通知 -> 清理/释放 runtime。
    """

    def execute(
        self,
        standard_input: UnifiedStandardInput,
        cleanup: bool = True,
        retain_runtime: bool = False,
        notification_snapshot: dict[str, object] | None = None,
    ) -> UnifiedStandardOutput:
        """
        执行统一交易流程入口.

        Parameters
        ----------
        standard_input : UnifiedStandardInput
            本次执行使用的统一输入对象。
        cleanup : bool, default=True
            执行结束后是否调用资源清理逻辑。
        retain_runtime : bool, default=False
            执行结束后是否保留当前 execution runtime。

        Returns
        -------
        UnifiedStandardOutput
            本次执行返回的统一输出对象。

        Raises
        ------
        TypeError
            当输入对象类型不匹配时抛出。
        ExecutionTerminated
            当执行在检查点被协作式终止时抛出。
        Exception
            当执行过程出现未处理异常时继续向上抛出。
        """
        executor = _executor(self)
        try:
            # 入口层只做 execution 级前置检查，不直接处理 symbol 级策略细节。
            if not isinstance(standard_input, UnifiedStandardInput):
                raise TypeError("standard_input 必须是 UnifiedStandardInput")

            standard_input = executor._normalize_standard_input(standard_input)

            executor.logger.debug("开始执行交易")
            executor._ensure_connection()
            # 总超时的计时零点：连接已就绪、planning 尚未开始，因此执行器构造与登录耗时
            # 不计入额度（要覆盖登录挂死需要另一个 pre-flight 超时）。
            executor._reset_execution_state(standard_input)
            executor._prepare_instrument_catalog(standard_input)
            standard_input = executor._normalize_connected_standard_input(standard_input)

            # 非交易时间直接在入口层返回休市结果，避免继续进入规划和下单阶段。
            if not executor._check_trading_time():
                executor.logger.info("非交易时段")
                output = executor._create_non_trading_output(standard_input)
            else:
                executor._validate_input(standard_input)
                # 真正的 symbol 级 planning / dispatch 全部下沉给通用编排层。
                engine = executor._execution_engine()
                output = engine.run(standard_input)

            # 通知是尾部副作用，不影响主执行结果的返回；投递到有界后台队列，
            # 统一经有界后台队列发送，隔离飞书网络延迟且避免线程随执行次数增长。
            if standard_input.extra.get("server_notification"):
                try:
                    output.extra["server_notification_context"] = build_execution_notification_context(
                        cast("FeishuNotificationSource", executor), output, notification_snapshot
                    )
                except Exception as exc:
                    output.extra["server_notification_context"] = {}
                    executor.logger.error(f"保存服务端通知快照失败: {exc}")
            elif standard_input.execution_notification_code:
                executor.logger.info("异步处理执行通知")
                enqueue_execute_results_to_feishu(
                    cast("FeishuNotificationSource", executor),
                    output,
                    standard_input.feishu_key,
                    standard_input.execution_notification_code,
                    notification_snapshot,
                )

            executor.logger.debug(f"交易执行完成 - 成功: {output.success}")
            return output

        except ExecutionTerminated:
            executor.logger.info("执行在检查点终止")
            raise
        except Exception as exc:
            executor.logger.error(f"执行失败: {exc}")
            raise
        finally:
            if retain_runtime:
                executor.account_orders.end_execution()
            else:
                executor.clear_execution_runtime()
            executor._release_instrument_catalog()
            if cleanup:
                executor._cleanup()

    def _execution_engine(self) -> ExecutionEngine:
        """创建本次执行使用的通用编排器."""
        from axile.executor.execution_engine import ExecutionEngine

        executor = _executor(self)
        return ExecutionEngine(executor, executor.require_execution_runtime())
