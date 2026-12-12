"""调仓执行场景测试。"""

import asyncio
from datetime import datetime
from types import SimpleNamespace
from typing import cast
from unittest.mock import AsyncMock, call

import pytest

from axile.channels.gm_sessions import SHANGHAI, GMSessionSettings, gm_session_context
from axile.common.serialization import to_payload
from axile.common.trade_channel import TradeChannel
from axile.domain.execution import ExecutionArtifactType, ExecutionEventStatus, ExecutionEventType
from axile.executor.abstract_executor.base import AbstractExecutor
from axile.executor.abstract_executor.capability import AbstractExecutorCapabilityMixin
from axile.executor.algorithms.utils.clock import clock_now_ms
from axile.executor.feishu_notifications import build_execution_notification_context
from axile.executor.models.unified_account_assets import UnifiedAccountAssets
from axile.executor.models.unified_input import UnifiedStandardInput
from axile.executor.models.unified_output import ExecutionStatus, UnifiedStandardOutput
from axile.executor.models.unified_price import UnifiedPriceData
from axile.server.db.models import Account
from axile.server.execution import intents as execution_intents
from axile.server.execution import rebalance as rebalance_execution
from axile.server.execution.worker_backend import worker_audit, worker_state
from tests.unit.server._execution_test_support import (
    FakeExecutor,
    FakeWorkerBackendManager,
    WarningLogger,
    WorkerCommandHarness,
    build_account,
    capture_worker_audit_batch,
    noop_account_control_guard,
    noop_append_execution_event,
)


class _VolumeCalcStub(AbstractExecutorCapabilityMixin):
    logger: WarningLogger

    def __init__(self, logger: WarningLogger) -> None:
        self.logger = logger

    @staticmethod
    def _calculate_generic_volume(
        weight: float,
        price: float,
        account_assets: UnifiedAccountAssets,
        _trade_rule: dict[str, object],
        *,
        symbol: str | None = None,
    ) -> float:
        del symbol
        return weight * account_assets.total_asset / price


@pytest.fixture(autouse=True)
def _worker_commands(monkeypatch) -> dict[str, dict[str, object]]:
    """在 worker 命令边界测试编排，IPC 传输由 manager 用例覆盖。"""
    monkeypatch.setattr(worker_audit, "stage_execute_result_sync", lambda **kwargs: None)
    manager = WorkerCommandHarness()
    monkeypatch.setattr(rebalance_execution, "get_worker_backend_manager", lambda: manager)
    monkeypatch.setattr(worker_state, "create_executor_instance", lambda *args, **kwargs: FakeExecutor())
    monkeypatch.setattr(worker_state, "build_account_control_guard", noop_account_control_guard)

    async def flush(executor):
        pass

    monkeypatch.setattr(worker_state, "flush_account_control_records", flush)
    monkeypatch.setattr(worker_audit, "append_execution_event_sync", lambda **kwargs: True)
    monkeypatch.setattr(worker_audit, "append_execution_audit_batch_sync", capture_worker_audit_batch())
    frozen_inputs: dict[str, dict[str, object]] = {}

    def persist_input(**kwargs: object) -> str:
        frozen_inputs[cast(str, kwargs["execution_id"])] = cast("dict[str, object]", kwargs["payload"])
        return "input-test"

    monkeypatch.setattr(worker_audit, "persist_pre_execute_input_sync", persist_input)
    monkeypatch.setattr(worker_audit, "persist_post_execute_assets_sync", lambda **kwargs: ("input-test", "asset-test"))
    return frozen_inputs


@pytest.fixture(autouse=True)
def _stub_intent_promotion(monkeypatch: pytest.MonkeyPatch) -> list[tuple[str, int]]:
    """执行票状态机由 test_execution_intents.py 专门守护；分发层测试只记录 promote 调用。"""
    calls: list[tuple[str, int]] = []

    async def fake_promote(execution_id: str, account_id: int, *, algorithm: str | None = None) -> None:
        calls.append((execution_id, account_id))

    monkeypatch.setattr(execution_intents, "promote_intent_to_running", fake_promote)
    monkeypatch.setattr(execution_intents, "get_intent", AsyncMock(return_value=None))
    monkeypatch.setattr(rebalance_execution, "get_execution_target_snapshot", AsyncMock(return_value=None))

    async def read(name: str, request: dict[str, object]) -> dict[str, object]:
        assert name == "execution_read"
        if request["op"] == "last_target":
            return {"present": False, "target": None}
        assert request["op"] in {"pending_positions", "pending_order_terminals"}
        return {}

    monkeypatch.setattr(rebalance_execution, "native_operation", read)
    monkeypatch.setattr(rebalance_execution, "latest_asset_snapshot", AsyncMock(return_value=None))
    return calls


def test_rebalance_keeps_previous_target_out_of_tq_worker_input(monkeypatch):
    account = build_account(
        trade_channel=TradeChannel("tq"),
        account_config={"account_mode": "kq", "tq_username": "test", "tq_password": "test"},
    )
    previous = {"c2611": -3, "fu2611": 1, "zn2611": 1}
    read = AsyncMock(side_effect=[{"present": True, "target": previous}, {}, {}])
    append_record = AsyncMock(return_value={"record_id": 1, "is_success": 1})
    manager = SimpleNamespace(execute_trade=AsyncMock(return_value=(None, {"curr_target": {"c2701": -3}})))
    monkeypatch.setattr(rebalance_execution, "native_operation", read)
    monkeypatch.setattr(rebalance_execution, "get_worker_backend_manager", lambda: manager)
    monkeypatch.setattr(rebalance_execution, "load_notification_snapshot", AsyncMock(return_value=None))
    monkeypatch.setattr(rebalance_execution, "append_execute_record_from_output", append_record)

    asyncio.run(rebalance_execution.trade(account, {"c2701": -3}, execution_id="tq-current", target_mode="quantity"))

    assert read.await_args_list == [
        call("execution_read", {"op": "last_target", "account_id": account.id}),
        call("execution_read", {"op": "pending_order_terminals", "account_id": account.id}),
        call("execution_read", {"op": "pending_positions", "account_id": account.id}),
    ]
    actual = manager.execute_trade.call_args.kwargs
    assert actual["standard_input_dict"]["last_target"] == {}
    assert actual["standard_input_dict"]["curr_target"] == {"c2701": -3}
    assert actual["audit_input"]["last_target"] == previous
    assert append_record.await_args.kwargs["raw_input"]["last_target"] == previous
    output = UnifiedStandardOutput(
        account_assets=UnifiedAccountAssets.unavailable(),
        channel_type=account.trade_channel,
        inputs=UnifiedStandardInput.from_dict(actual["standard_input_dict"]),
        status=ExecutionStatus.NOOP,
    )
    context = build_execution_notification_context(
        SimpleNamespace(_get_account_mark=lambda: "TQ"),
        output,
        actual["notification_snapshot"],
    )
    assert context["targets"]["previous"] == previous


def test_calculate_target_volume_does_not_restore_forbidden_symbols_from_last_target() -> None:
    """不应从上一次目标快照中恢复被禁止交易的品种。"""
    logger = WarningLogger()
    fake_self = cast(AbstractExecutor, cast(object, _VolumeCalcStub(logger)))
    account_assets = UnifiedAccountAssets(
        available_cash=100.0,
        total_asset=100.0,
        market_value=0.0,
        positions=[],
    )
    market_data = {
        "MA609": UnifiedPriceData(
            symbol="MA609",
            last_price=1.0,
            asks=[(1.0, 1.0)],
            bids=[(1.0, 1.0)],
            volume=1.0,
            turnover=1.0,
            timestamp=clock_now_ms(),
            update_time="2026-03-13T00:00:00",
        )
    }

    result = AbstractExecutor.calculate_target_volume_base(
        fake_self,
        curr_target={"MA609": 0.1},
        account_assets=account_assets,
        market_data=market_data,
        trade_rules={},
        last_target={"rb2610": 0.2},
        forbidden_symbols=["rb2610"],
    )

    assert result == {"MA609": 10.0}
    assert logger.messages == []


def test_trade_serializes_success_result_to_json_safe_dict(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """将成功执行结果序列化为可安全写入 JSON 的载荷。"""
    account = build_account()
    captured: dict[str, object] = {}

    async def fake_append_output_record(
        *,
        account: object,
        raw_input: object,
        output: object,
        execution_id: str | None = None,
        execution_kind: object = None,
    ) -> dict[str, object]:
        result = cast("dict[str, object]", to_payload(cast(UnifiedStandardOutput, output), mode="json"))
        captured["account"] = account
        captured["raw_input"] = raw_input
        captured["result"] = result
        captured["execution_id"] = execution_id
        return {"record_id": 101, "is_success": 1}

    monkeypatch.setattr(worker_state, "create_executor_instance", lambda _account, **kwargs: FakeExecutor())
    monkeypatch.setattr(rebalance_execution, "append_execute_record_from_output", fake_append_output_record)

    _ = asyncio.run(rebalance_execution.trade(account, {"ag2612": 0.1}))

    result = captured["result"]
    assert isinstance(result, dict)
    assert result["memory"]["ts"] == "2026-03-11T21:20:13"
    assert set(result) == {
        "account_assets",
        "inputs",
        "memory",
        "status",
        "symbol_results",
        "channel_type",
        "error",
        # 柔和版保留展示结论字段，值由 status 派生。
        "outcome",
        "outcome_reason",
        "reason_code",
        "execution_time",
        "success",
        "extra",
    }
    assert result["outcome"] == "completed"
    assert result["symbol_results"]["ag2612"]["algorithm"] == "SINGLE-MAKER"
    assert captured["execution_id"] is None


def test_trade_builds_model_before_execute_and_persists_dict(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """标准输入在进入执行器前应已转成模型，落库时仍写入字典快照。"""
    account = build_account(feishu_key="secret-feishu-key")
    fake_executor = FakeExecutor()
    captured: dict[str, object] = {}

    async def fake_append_output_record(
        *,
        account: object,
        raw_input: object,
        output: object,
        execution_id: str | None = None,
        execution_kind: object = None,
    ) -> dict[str, object]:
        _ = account, output
        captured["raw_input"] = raw_input
        captured["execution_id"] = execution_id
        return {"record_id": 105, "is_success": 1}

    monkeypatch.setattr(worker_state, "create_executor_instance", lambda _account, **kwargs: fake_executor)
    monkeypatch.setattr(rebalance_execution, "append_execute_record_from_output", fake_append_output_record)

    _ = asyncio.run(rebalance_execution.trade(account, {"ag2612": 0.1}))

    assert isinstance(fake_executor.execute_input, UnifiedStandardInput)
    assert fake_executor.cleanup is False
    assert fake_executor.execute_input.curr_target == {"ag2612": 0.1}
    assert fake_executor.execute_input.feishu_key == "secret-feishu-key"

    raw_input = captured["raw_input"]
    assert isinstance(raw_input, dict)
    assert raw_input["curr_target"] == {"ag2612": 0.1}
    assert raw_input["feishu_key"] == "secret-feishu-key"
    assert "account_config" in raw_input


def test_trade_freezes_one_algorithm_for_worker_audit_record_and_running_state(monkeypatch):
    from axile.server.execution import execution_algorithms

    account = build_account(
        algorithm_schedule=[
            {
                "start": "09:30",
                "end": "10:00",
                "algorithm": {"method": "TWAP", "params": {"slices": 4}},
            }
        ]
    )
    selected_at = datetime(2026, 11, 9, 9, 59, tzinfo=SHANGHAI)
    monkeypatch.setattr(execution_algorithms, "clock_now", lambda **_: selected_at)
    manager = FakeWorkerBackendManager()
    record = AsyncMock(return_value={"record_id": 1, "is_success": 1})
    promote = AsyncMock()
    monkeypatch.setattr(rebalance_execution, "get_worker_backend_manager", lambda: manager)
    monkeypatch.setattr(rebalance_execution, "append_execute_record_from_output", record)
    monkeypatch.setattr(execution_intents, "promote_intent_to_running", promote)
    asyncio.run(rebalance_execution.trade(account, {"ag2612": 0.1}, execution_id="time-rule"))

    call = manager.trade_calls[0]
    selected = call["account"].algorithm
    inputs = call["standard_input_dict"]
    assert selected == {"method": "TWAP", "params": {"slices": 4}}
    assert inputs["algorithm"] == selected
    assert call["audit_input"]["algorithm"] == selected
    assert inputs["extra"]["audit"]["algorithm"] == "TWAP"
    assert inputs["extra"]["algorithm_selection"]["selected_at"] == selected_at.isoformat()
    assert record.await_args.kwargs["raw_input"]["algorithm"] == selected
    promote.assert_awaited_once_with("time-rule", 1, algorithm="TWAP")
    assert account.algorithm["method"] == "SINGLE-MAKER"


def test_trade_uses_gm_channel_default_leverages_when_unset(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """GM+A股 未显式配置杠杆时沿用渠道默认的 1x。"""
    monkeypatch.setattr(
        rebalance_execution, "clock_now", lambda **kwargs: datetime(2026, 11, 3, 10, 0, tzinfo=SHANGHAI)
    )
    monkeypatch.setattr(rebalance_execution, "clock_now", lambda **_: datetime(2026, 9, 1, 9, 30, tzinfo=SHANGHAI))
    account = build_account(
        name="gm-ashare-account",
        market="A股",
        trade_channel=TradeChannel("gm"),
        brokerage="gm",
        account_config={
            "account_id": "gm-account",
            "token": "token",
            "connection_mode": "service",
            "serv_addr": "127.0.0.1:7001",
        },
        long_leverage=None,
        short_leverage=None,
        weight_precision=0.01,
    )
    manager = FakeWorkerBackendManager()

    async def fake_append_output_record(
        *,
        account: object,
        raw_input: object,
        output: object,
        execution_id: str | None = None,
        execution_kind: object = None,
    ) -> dict[str, object]:
        _ = account, raw_input, output, execution_id
        return {"record_id": 108, "is_success": 1}

    monkeypatch.setattr(rebalance_execution, "get_worker_backend_manager", lambda: manager)
    monkeypatch.setattr(rebalance_execution, "append_execute_record_from_output", fake_append_output_record)

    _ = asyncio.run(
        rebalance_execution.trade(
            account,
            {"SHSE.600000": 0.13, "SHSE.588000": -0.09},
        )
    )

    assert len(manager.trade_calls) == 1
    standard_input = cast("dict[str, object]", manager.trade_calls[0]["standard_input_dict"])
    assert standard_input["curr_target"] == {
        "600000.SH": 0.13,
        "588000.SH": -0.09,
    }


@pytest.mark.parametrize(("auction", "requested"), [(False, False), (True, False), (False, True)])
def test_trade_routes_gm_account_to_worker_manager(
    monkeypatch: pytest.MonkeyPatch,
    auction: bool,
    requested: bool,
) -> None:
    """GM 调仓应走 worker manager，而不是主进程内创建执行器并写审计。"""
    code = "def notify(context): pass"
    if requested:
        code = 'NOTIFICATION_REQUIRES = ("daily_return",)\n' + code
    account = build_account(
        execution_notification_code=code,
        name="gm-live-account",
        market="A股",
        trade_channel=TradeChannel("gm"),
        brokerage="gm",
        account_config={
            "account_id": "gm-account",
            "token": "token",
            "connection_mode": "service",
            "serv_addr": "127.0.0.1:7001",
        },
    )
    manager = FakeWorkerBackendManager()
    captured: dict[str, object] = {}
    context = (
        gm_session_context(
            to_payload(GMSessionSettings(opening_cancelable={"enabled": True, "time": "09:15"})),
            datetime(2026, 9, 1, 9, 19, tzinfo=SHANGHAI),
        )
        if auction
        else None
    )
    intent = SimpleNamespace(payload={"gm_session": context})
    get_intent = AsyncMock(return_value=intent)
    monkeypatch.setattr(execution_intents, "get_intent", get_intent)
    monkeypatch.setattr(rebalance_execution, "clock_now", lambda **_: datetime(2026, 9, 1, 9, 30, tzinfo=SHANGHAI))

    async def fake_append_output_record(
        *,
        account: object,
        raw_input: object,
        output: object,
        execution_id: str | None = None,
        execution_kind: object = None,
    ) -> dict[str, object]:
        _ = account, output
        captured["raw_input"] = raw_input
        captured["execution_id"] = execution_id
        return {"record_id": 205, "is_success": 1}

    def unexpected_create_executor_instance(_account: Account) -> FakeExecutor:
        raise AssertionError("GM 路径不应在主进程创建执行器")

    async def unexpected_append_execution_event(**_kwargs: object) -> bool:
        raise AssertionError("GM worker 路径不应在主进程写 execution event")

    async def unexpected_append_execution_artifact(**_kwargs: object) -> bool:
        raise AssertionError("GM worker 路径不应在主进程写 execution artifact")

    monkeypatch.setattr(worker_state, "create_executor_instance", unexpected_create_executor_instance)
    monkeypatch.setattr(rebalance_execution, "get_worker_backend_manager", lambda: manager)
    monkeypatch.setattr(rebalance_execution, "load_notification_snapshot", AsyncMock(return_value=None))
    monkeypatch.setattr("axile.server.execution_audit.append_execution_event", unexpected_append_execution_event)
    monkeypatch.setattr(
        worker_audit, "append_execution_audit_batch_sync", lambda _batch: unexpected_append_execution_artifact()
    )
    monkeypatch.setattr(rebalance_execution, "append_execute_record_from_output", fake_append_output_record)

    _ = asyncio.run(
        rebalance_execution.trade(
            account,
            {"SHSE.600000": 0.12},
            execution_id="exec-gm-worker-trade-1",
            trigger_source="manual",
        )
    )

    assert len(manager.trade_calls) == 1
    trade_call = manager.trade_calls[0]
    assert cast("dict[str, object]", trade_call["standard_input_dict"])["curr_target"] == {"600000.SH": 0.12}
    assert cast("dict[str, object]", trade_call["audit_input"])["curr_target"] == {"600000.SH": 0.12}
    assert trade_call["execution_id"] == "exec-gm-worker-trade-1"
    assert trade_call["trigger_source"] == "manual"
    get_intent.assert_awaited_once_with("exec-gm-worker-trade-1")
    for key in ("standard_input_dict", "audit_input"):
        assert trade_call[key]["extra"]["audit"].get("gm_session") == context
    restored = UnifiedStandardInput.from_dict(trade_call["standard_input_dict"])
    assert restored.extra["audit"].get("gm_session") == context
    assert restored.execution_notification_code == (None if requested else code)
    assert bool(restored.extra.get("server_notification")) is requested
    assert restored.last_target == {}
    assert trade_call["audit_input"]["last_target"] == {}
    assert captured["raw_input"] == trade_call["standard_input_dict"]
    assert captured["execution_id"] == "exec-gm-worker-trade-1"


def test_trade_routes_ctp_account_to_worker_manager(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """后端选择应由策略驱动，而不是写死 GM 渠道。"""
    account = build_account()
    manager = FakeWorkerBackendManager()

    async def fake_append_output_record(
        *,
        account: object,
        raw_input: object,
        output: object,
        execution_id: str | None = None,
        execution_kind: object = None,
    ) -> dict[str, object]:
        _ = account, raw_input, output, execution_id
        return {"record_id": 305, "is_success": 1}

    def unexpected_create_executor_instance(_account: Account) -> FakeExecutor:
        raise AssertionError("PROCESS 策略下不应走线程执行器")

    monkeypatch.setattr(rebalance_execution, "get_worker_backend_manager", lambda: manager)
    monkeypatch.setattr(worker_state, "create_executor_instance", unexpected_create_executor_instance)
    monkeypatch.setattr(rebalance_execution, "append_execute_record_from_output", fake_append_output_record)

    _ = asyncio.run(
        rebalance_execution.trade(
            account,
            {"rb2610": 0.12},
            execution_id="exec-ctp-worker-policy-1",
            trigger_source="manual",
        )
    )

    assert len(manager.trade_calls) == 1
    assert cast(Account, manager.trade_calls[0]["account"]).trade_channel == TradeChannel("ctp")
    assert cast("dict[str, object]", manager.trade_calls[0]["standard_input_dict"])["channel_type"] == str(
        TradeChannel("ctp")
    )


def test_trade_persists_failed_gm_worker_output(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """GM worker 返回失败输出时，应落 error record 并保留结构化错误。"""
    account = build_account(
        name="gm-live-account",
        market="A股",
        trade_channel=TradeChannel("gm"),
        brokerage="gm",
        account_config={
            "account_id": "gm-account",
            "token": "token",
            "connection_mode": "service",
            "serv_addr": "127.0.0.1:7001",
        },
    )
    manager = FakeWorkerBackendManager(
        trade_output=UnifiedStandardOutput(
            account_assets=UnifiedAccountAssets(
                available_cash=0.0,
                total_asset=0.0,
                market_value=0.0,
                positions=[],
            ),
            memory={"message": "boom"},
            inputs=None,
            execution_time=0.0,
            channel_type=TradeChannel("gm"),
            symbol_results={},
            status=ExecutionStatus.FAILED,
            error="boom",
            success=False,
            extra={
                "worker_error": {
                    "type": "runtime_error",
                    "message": "boom",
                    "retryable": False,
                }
            },
        )
    )
    captured_error_record: dict[str, object] = {}

    async def fake_append_output_record(
        *,
        account: object,
        raw_input: object,
        output: UnifiedStandardOutput,
        execution_id: str | None = None,
        execution_kind: object = None,
    ) -> dict[str, object]:
        _ = account
        raw_result = cast("dict[str, object]", to_payload(output, mode="json"))
        captured_error_record.update(
            {
                "account_id": 1,
                "raw_input": raw_input,
                "raw_result": raw_result,
                "msg": output.get_error_message(),
                "execution_id": execution_id,
            }
        )
        return {"record_id": 401, "is_success": 0}

    monkeypatch.setattr(rebalance_execution, "get_worker_backend_manager", lambda: manager)
    monkeypatch.setattr(rebalance_execution, "append_execute_record_from_output", fake_append_output_record)

    record = asyncio.run(
        rebalance_execution.trade(
            account,
            {"SHSE.600000": 0.12},
            execution_id="exec-gm-worker-error-1",
            trigger_source="manual",
        )
    )

    assert record["record_id"] == 401
    assert record["is_success"] == 0
    assert captured_error_record["execution_id"] == "exec-gm-worker-error-1"
    assert captured_error_record["msg"] == "boom"
    assert captured_error_record["raw_result"]["extra"]["worker_error"] == {
        "type": "runtime_error",
        "message": "boom",
        "retryable": False,
    }


@pytest.mark.parametrize("retry_before_claim", [False, True])
def test_account_rebalance_persists_same_normalized_target_used_by_trade(
    monkeypatch: pytest.MonkeyPatch,
    retry_before_claim: bool,
) -> None:
    """真实调仓在下单前保存快照，且复用执行器收到的归一化目标对象。"""
    account = build_account(long_leverage=2.0, short_leverage=3.0)
    raw_target = {"rb2610": 0.5, "ag2612": -0.5}
    captured: dict[str, object] = {}
    order: list[str] = []
    original_trade = rebalance_execution.trade
    blocked = execution_intents.IntentNotRunnable("账户渠道锁占用中", retry=True)

    async def promote(_execution_id: str, _account_id: int, *, algorithm: str | None = None) -> None:
        order.append("claim")
        if retry_before_claim and order.count("claim") == 1:
            raise blocked

    async def dispatch(**_kwargs: object):
        order.append("dispatch")
        return object(), None

    manager = SimpleNamespace(execute_trade=AsyncMock(side_effect=dispatch))

    async def fake_load(_account_id: int, _logger: object) -> Account:
        return account

    async def fake_check(_account: Account, execution_id: str | None = None) -> None:
        return None

    async def fake_resolve(_account: Account, _execution_id: str | None, _logger: object):
        return rebalance_execution._ResolvedRebalanceRequest(portfolio_id=7, curr_target=raw_target)

    async def fake_append(**kwargs: object) -> SimpleNamespace:
        order.append("snapshot")
        captured.update(kwargs)
        return SimpleNamespace(id=1)

    async def fake_trade(_account: Account, _target: dict[str, float], **kwargs: object) -> dict[str, object]:
        captured["trade_normalized_target"] = kwargs["normalized_target"]
        return await original_trade(_account, _target, **kwargs)

    monkeypatch.setattr(execution_intents, "promote_intent_to_running", promote)
    monkeypatch.setattr(rebalance_execution, "get_worker_backend_manager", lambda: manager)
    monkeypatch.setattr(rebalance_execution, "load_notification_snapshot", AsyncMock(return_value=None))
    monkeypatch.setattr(
        rebalance_execution,
        "append_execute_record_from_output",
        AsyncMock(return_value={"record_id": 10, "is_success": 1}),
    )
    monkeypatch.setattr(rebalance_execution, "_load_rebalance_account", fake_load)
    monkeypatch.setattr(rebalance_execution, "trade_channel_check", fake_check)
    monkeypatch.setattr(rebalance_execution, "_resolve_rebalance_request", fake_resolve)
    monkeypatch.setattr(rebalance_execution, "append_target_weight_snapshot", fake_append)
    monkeypatch.setattr(rebalance_execution, "trade", fake_trade)

    if retry_before_claim:
        with pytest.raises(execution_intents.IntentNotRunnable) as raised:
            asyncio.run(rebalance_execution._run_account_rebalance(1, execution_id="exec-target-1"))
        assert raised.value is blocked
        assert order == ["claim"]
        manager.execute_trade.assert_not_awaited()

    result = asyncio.run(rebalance_execution._run_account_rebalance(1, execution_id="exec-target-1"))
    assert order == (["claim"] if retry_before_claim else []) + ["claim", "snapshot", "dispatch"]
    manager.execute_trade.assert_awaited_once()

    assert result["is_success"] == 1
    assert captured["raw_weights"] == raw_target
    assert captured["normalized_weights"] == {"rb2610": 1.0, "ag2612": -1.5}
    assert captured["normalized_weights"] is captured["trade_normalized_target"]
    assert captured["source"] == "execution"


def test_trade_passes_execution_id_to_persisted_record(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """应将 execution 标识透传到执行记录持久化逻辑。"""
    account = build_account()
    captured: dict[str, object] = {}

    async def fake_append_output_record(
        *,
        account: object,
        raw_input: object,
        output: object,
        execution_id: str | None = None,
        execution_kind: object = None,
    ) -> dict[str, object]:
        _ = account, raw_input, output
        captured["execution_id"] = execution_id
        return {"record_id": 105, "is_success": 1}

    monkeypatch.setattr(worker_state, "create_executor_instance", lambda _account, **kwargs: FakeExecutor())
    monkeypatch.setattr(rebalance_execution, "append_execute_record_from_output", fake_append_output_record)
    monkeypatch.setattr(
        worker_audit, "append_execution_event_sync", lambda **kw: asyncio.run(noop_append_execution_event(**kw))
    )
    monkeypatch.setattr(worker_audit, "append_execution_audit_batch_sync", capture_worker_audit_batch())

    _ = asyncio.run(
        rebalance_execution.trade(
            account,
            {"ag2612": 0.1},
            execution_id="exec-test-1",
        )
    )

    assert captured["execution_id"] == "exec-test-1"


def test_trade_emits_execution_events_and_artifacts(
    monkeypatch: pytest.MonkeyPatch,
    _worker_commands: dict[str, dict[str, object]],
) -> None:
    """成功执行交易时，应写入 execution 事件与附件。"""
    account = build_account(trade_rules={"ag2612": {"min_notional": 5.0}})
    previous = {"ag2609": 0.1}
    monkeypatch.setattr(rebalance_execution, "_load_last_target_snapshot", AsyncMock(return_value=previous))
    captured_events: list[tuple[str, str]] = []
    captured_artifacts: list[str] = []
    artifact_versions: dict[str, int] = {}

    target_snapshot_content: dict[str, object] | None = None

    async def fake_append_execution_event(**kwargs: object) -> bool:
        event_type = cast(ExecutionEventType, kwargs["event_type"])
        reason_code = cast(str, kwargs["reason_code"])
        captured_events.append((event_type.value, reason_code))
        return True

    async def fake_append_execution_artifact(**kwargs: object) -> bool:
        nonlocal target_snapshot_content
        artifact_type = cast(ExecutionArtifactType, kwargs["artifact_type"])
        captured_artifacts.append(artifact_type.value)
        artifact_versions[artifact_type.value] = cast(int, kwargs.get("schema_version", 1))
        if artifact_type == ExecutionArtifactType.TARGET_SNAPSHOT:
            target_snapshot_content = cast("dict[str, object]", kwargs["content"])
        return True

    async def fake_append_output_record(
        *,
        account: object,
        raw_input: object,
        output: object,
        execution_id: str | None = None,
        execution_kind: object = None,
    ) -> dict[str, object]:
        _ = account, raw_input, output, execution_id
        return {"record_id": 106, "is_success": 1}

    monkeypatch.setattr(worker_state, "create_executor_instance", lambda _account, **kwargs: FakeExecutor())
    monkeypatch.setattr(
        worker_audit, "append_execution_event_sync", lambda **kw: asyncio.run(fake_append_execution_event(**kw))
    )
    monkeypatch.setattr(
        worker_audit,
        "append_execution_audit_batch_sync",
        capture_worker_audit_batch(
            artifact=lambda **kw: asyncio.run(fake_append_execution_artifact(**kw)),
            event=lambda **kw: asyncio.run(fake_append_execution_event(**kw)),
        ),
    )
    monkeypatch.setattr(rebalance_execution, "append_execute_record_from_output", fake_append_output_record)

    _ = asyncio.run(
        rebalance_execution.trade(
            account,
            {"ag2612": 0.1},
            execution_id="exec-audit-1",
            trigger_source="manual",
        )
    )

    assert captured_events[0][0] == "execution_started"
    assert ("input_snapshotted", "COMMON.INPUT_SNAPSHOTTED") in captured_events
    assert ("target_computed", "COMMON.TARGET_COMPUTED") in captured_events
    assert captured_events[-1] == ("execution_completed", "COMMON.EXECUTION_COMPLETED")
    assert "standard_input" in captured_artifacts
    assert "target_snapshot" in captured_artifacts
    assert "trade_rules_snapshot" in captured_artifacts
    assert "account_snapshot_before" in captured_artifacts
    assert "account_snapshot" in captured_artifacts
    assert "execution_summary" not in captured_artifacts
    assert artifact_versions["target_snapshot"] == 3
    assert target_snapshot_content is not None
    assert target_snapshot_content == {
        "business_facts_ref": {"version": 1, "view": "targets", "input_id": "input-test"}
    }
    frozen_input = _worker_commands["exec-audit-1"]
    assert frozen_input["strategy_target"] == {"ag2612": 0.1}
    assert frozen_input["curr_target"] == {"ag2612": 0.1}
    assert frozen_input["last_target"] == previous
    assert "account_target" not in frozen_input
    assert frozen_input["sizing_context"] == {
        "long_leverage": 1.0,
        "short_leverage": 1.0,
        "weight_precision": 0.001,
    }


def test_trade_prepares_execution_runtime_before_pre_execute_audit_events(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """服务端应在 pre-execute 审计事件前准备 runtime，并与 execute 内部继续共用同一序列。"""
    account = build_account()
    fake_executor: object | None = None
    captured_event_seqs: list[int] = []

    class _RuntimeAwareExecutor(FakeExecutor):
        prepared = False
        prepare_calls = 0
        execute_seq: int | None = None

        def prepare_execution_runtime(self) -> object:
            self.prepared = True
            self.prepare_calls += 1
            return object()

        def next_audit_seq(self) -> int:
            assert self.prepared is True
            return super().next_audit_seq()

        def execute(
            self,
            _standard_input: object,
            cleanup: bool = True,  # noqa: FBT002
            retain_runtime: bool = False,  # noqa: FBT001, FBT002
        ) -> UnifiedStandardOutput:
            _ = retain_runtime
            self.execute_seq = self.next_audit_seq()
            return super().execute(_standard_input)

    async def fake_append_execution_event(**kwargs: object) -> bool:
        captured_event_seqs.append(cast(int, kwargs["seq"]))
        return True

    async def fake_append_execution_artifact(**kwargs: object) -> bool:
        _ = kwargs
        return True

    async def fake_append_output_record(
        *,
        account: object,
        raw_input: object,
        output: object,
        execution_id: str | None = None,
        execution_kind: object = None,
    ) -> dict[str, object]:
        _ = account, raw_input, output, execution_id
        return {"record_id": 107, "is_success": 1}

    def fake_create_executor_instance(_account: Account) -> _RuntimeAwareExecutor:
        nonlocal fake_executor
        fake_executor = _RuntimeAwareExecutor()
        return fake_executor

    monkeypatch.setattr(
        worker_state, "create_executor_instance", lambda account, **kwargs: fake_create_executor_instance(account)
    )
    monkeypatch.setattr(
        worker_audit, "append_execution_event_sync", lambda **kw: asyncio.run(fake_append_execution_event(**kw))
    )
    monkeypatch.setattr(
        worker_audit,
        "append_execution_audit_batch_sync",
        capture_worker_audit_batch(
            artifact=lambda **kw: asyncio.run(fake_append_execution_artifact(**kw)),
            event=lambda **kw: asyncio.run(fake_append_execution_event(**kw)),
        ),
    )
    monkeypatch.setattr(rebalance_execution, "append_execute_record_from_output", fake_append_output_record)

    _ = asyncio.run(
        rebalance_execution.trade(
            account,
            {"ag2612": 0.1},
            execution_id="exec-runtime-seq-1",
            trigger_source="manual",
        )
    )

    assert fake_executor is not None
    assert fake_executor.prepare_calls == 1
    assert fake_executor.execute_seq == 4
    assert captured_event_seqs == [1, 2, 3, 5]


@pytest.mark.parametrize(
    ("output_status", "error_message", "expected_event_status", "expected_is_success"),
    [
        (ExecutionStatus.BLOCKED, "当前不在交易时间", ExecutionEventStatus.WARNING, 0),
        (ExecutionStatus.FAILED, "执行失败", ExecutionEventStatus.ERROR, 0),
    ],
)
def test_trade_completion_event_matches_output_status(
    monkeypatch: pytest.MonkeyPatch,
    output_status: ExecutionStatus,
    error_message: str,
    expected_event_status: ExecutionEventStatus,
    expected_is_success: int,
) -> None:
    """完成事件按输出分级；BLOCKED 与 FAILED 均未成功，但事件严重度不同。"""
    account = build_account()
    captured_events: list[dict[str, object]] = []
    captured_error_record: dict[str, object] = {}

    class _UnsuccessfulExecutor(FakeExecutor):
        def execute(
            self,
            _standard_input: object,
            cleanup: bool = True,  # noqa: FBT002
            retain_runtime: bool = False,  # noqa: FBT001, FBT002
        ) -> UnifiedStandardOutput:
            _ = retain_runtime
            self.execute_input = _standard_input
            self.cleanup = cleanup
            return UnifiedStandardOutput(
                account_assets=UnifiedAccountAssets(
                    available_cash=1000.0,
                    total_asset=1000.0,
                    market_value=0.0,
                    positions=[],
                ),
                memory={"message": error_message},
                inputs=None,
                execution_time=0.1,
                channel_type=TradeChannel("ctp"),
                symbol_results={},
                status=output_status,
                error=error_message,
                success=False,
            )

    async def fake_append_execution_event(**kwargs: object) -> bool:
        captured_events.append(dict(kwargs))
        return True

    async def fake_append_execution_artifact(**_kwargs: object) -> bool:
        return True

    async def fake_append_output_record(
        *,
        account: object,
        raw_input: object,
        output: UnifiedStandardOutput,
        execution_id: str | None = None,
        execution_kind: object = None,
    ) -> dict[str, object]:
        _ = account
        raw_result = cast("dict[str, object]", to_payload(output, mode="json"))
        captured_error_record.update(
            {
                "account_id": 1,
                "raw_input": raw_input,
                "raw_result": raw_result,
                "msg": output.get_error_message(),
                "execution_id": execution_id,
            }
        )
        return {"record_id": 301, "is_success": expected_is_success}

    monkeypatch.setattr(worker_state, "create_executor_instance", lambda _account, **kwargs: _UnsuccessfulExecutor())
    monkeypatch.setattr(
        worker_audit, "append_execution_event_sync", lambda **kw: asyncio.run(fake_append_execution_event(**kw))
    )
    monkeypatch.setattr(
        worker_audit,
        "append_execution_audit_batch_sync",
        capture_worker_audit_batch(
            artifact=lambda **kw: asyncio.run(fake_append_execution_artifact(**kw)),
            event=lambda **kw: asyncio.run(fake_append_execution_event(**kw)),
        ),
    )
    monkeypatch.setattr(rebalance_execution, "append_execute_record_from_output", fake_append_output_record)

    record = asyncio.run(
        rebalance_execution.trade(
            account,
            {"ag2612": 0.1},
            execution_id="exec-unsuccessful-1",
            trigger_source="manual",
        )
    )

    assert record["record_id"] == 301
    assert record["is_success"] == expected_is_success
    assert captured_error_record["account_id"] == 1
    assert captured_error_record["execution_id"] == "exec-unsuccessful-1"
    assert captured_error_record["msg"] == error_message
    assert captured_error_record["raw_result"]["status"] == output_status.value
    assert captured_events[-1]["event_type"] == ExecutionEventType.EXECUTION_COMPLETED
    assert captured_events[-1]["status"] == expected_event_status
    assert captured_events[-1]["details"] == {
        "debug": {
            "success": False,
            "execution_status": output_status.value,
        },
        "order": {
            "orders_count": 0,
        },
    }


def test_trade_binds_account_control_guard(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """rebalance 入口应绑定账户控制防护层。"""
    account = build_account()
    fake_executor = FakeExecutor()
    fake_guard = object()
    captured: dict[str, object] = {}

    async def fake_append_output_record(
        *,
        account: object,
        raw_input: object,
        output: object,
        execution_id: str | None = None,
        execution_kind: object = None,
    ) -> dict[str, object]:
        _ = account, raw_input, output, execution_id
        return {"record_id": 201, "is_success": 1}

    async def fake_build_account_control_guard(_account: Account, execution_id: str | None, **kwargs) -> object:
        assert kwargs == {"context_kind": "execution", "source": "algorithm"}
        captured["account_id"] = _account.id
        captured["channel"] = _account.trade_channel
        captured["execution_id"] = execution_id
        return fake_guard

    monkeypatch.setattr(worker_state, "create_executor_instance", lambda _account, **kwargs: fake_executor)
    monkeypatch.setattr(rebalance_execution, "append_execute_record_from_output", fake_append_output_record)
    monkeypatch.setattr(worker_state, "build_account_control_guard", fake_build_account_control_guard)
    monkeypatch.setattr(
        worker_audit, "append_execution_event_sync", lambda **kw: asyncio.run(noop_append_execution_event(**kw))
    )
    monkeypatch.setattr(worker_audit, "append_execution_audit_batch_sync", capture_worker_audit_batch())

    _ = asyncio.run(
        rebalance_execution.trade(
            account,
            {"ag2612": 0.1},
            execution_id="exec-bind-1",
        )
    )

    assert captured == {
        "account_id": 1,
        "channel": TradeChannel("ctp"),
        "execution_id": "exec-bind-1",
    }
    assert fake_executor.executed_guard is fake_guard
    assert fake_executor.account_control_guard is None


@pytest.mark.parametrize("trigger_source", ["scheduler", "manual"])
def test_standard_input_accepts_database_trade_channel_string(trigger_source) -> None:
    """Text 列读回普通 str 时，调仓输入仍应能正常构造。"""
    account = build_account(
        account_config={
            "account_id": "gm-account",
            "token": "token",
            "connection_mode": "service",
            "serv_addr": "127.0.0.1:7001",
        }
    )
    account.trade_channel = cast("TradeChannel", "gm")
    context = gm_session_context(
        to_payload(GMSessionSettings(opening_cancelable={"enabled": True, "time": "09:15"})),
        datetime(2026, 9, 1, 9, 15, tzinfo=SHANGHAI),
    )

    standard_input = rebalance_execution._build_rebalance_standard_input(
        account=account,
        curr_target={"SHSE.600000": 0.1},
        execution_id="exec-db-channel-1",
        trigger_source=trigger_source,
        gm_session=context,
    )

    assert standard_input.channel_type == TradeChannel("gm")
    assert standard_input.curr_target == {"600000.SH": 0.1}
    assert standard_input.last_target == {}
    assert cast("dict[str, object]", standard_input.extra["audit"])["channel"] == "gm"
    assert standard_input.extra["audit"]["gm_session"] == context


@pytest.mark.parametrize("timeout", [45, 3600, 86400])
def test_account_execution_timeout_flows_into_standard_input(timeout: int) -> None:
    """账户上配置的执行总超时必须进入标准输入，并经跨进程序列化往返保留。"""
    account = build_account(execution_timeout=timeout)

    standard_input = rebalance_execution._build_rebalance_standard_input(
        account=account,
        curr_target={"ag2612": 0.1},
        execution_id="exec-timeout-1",
        trigger_source="scheduler",
    )
    assert standard_input.execution_timeout == timeout

    # worker 后端在独立进程用 from_dict 重建输入，deadline 必须一起过去。
    restored = UnifiedStandardInput.from_dict(standard_input.to_dict())
    assert restored.execution_timeout == timeout


def test_standard_input_execution_timeout_defaults_to_180() -> None:
    """未显式提供时，标准输入的总超时应回落到 180 秒的默认额度。"""
    payload: dict[str, object] = {
        "channel_type": "ctp",
        "account_config": {
            "broker_id": "9999",
            "investor_id": "test",
            "password": "test",
            "td_front": "tcp://td:1",
            "md_front": "tcp://md:2",
            "app_id": "app",
            "auth_code": "auth",
        },
        "curr_target": {},
        "last_target": {},
    }

    assert UnifiedStandardInput.from_dict(dict(payload)).execution_timeout == 180
    # 0 表示显式关闭 deadline（仿真路径依赖该语义），不能被默认值覆盖。
    assert UnifiedStandardInput.from_dict({**payload, "execution_timeout": 0}).execution_timeout == 0


@pytest.mark.parametrize("mode", ["success", "script_error", "cancelled"])
def test_portfolio_exception_contract_preserves_rebalance_audit(monkeypatch, mode):
    from unittest.mock import AsyncMock

    from axile.server.portfolio_function import PortfolioFunctionError

    account = build_account(id=2)
    error = PortfolioFunctionError(
        "remote original",
        error_line=12,
        error_type="ValueError",
        formatted_traceback="remote traceback",
        error_scope="account_connection",
    )
    calculate = AsyncMock(return_value={"x": 0.25})
    if mode != "success":
        calculate.side_effect = asyncio.CancelledError() if mode == "cancelled" else error
    record = AsyncMock()
    monkeypatch.setattr(rebalance_execution, "calculate_portfolio_for_account", calculate)
    monkeypatch.setattr(rebalance_execution, "append_error_execute_record", record)
    call = rebalance_execution._execute_portfolio_function(
        account, SimpleNamespace(custom_calc_py_code="code"), "e", None
    )
    if mode == "success":
        assert asyncio.run(call).targets == {"x": 0.25}
        record.assert_not_awaited()
    elif mode == "cancelled":
        with pytest.raises(asyncio.CancelledError):
            asyncio.run(call)
        record.assert_not_awaited()
    else:
        with pytest.raises(ValueError, match="第 12 行") as caught:
            asyncio.run(call)
        assert caught.value.__cause__ is error
        fields = record.await_args.kwargs
        assert fields["account_id"] == 2 and fields["execution_id"] == "e" and fields["error"] is error
        assert fields["raw_result"]["technical_detail"] == "remote original"
        assert fields["raw_result"]["traceback"] == "remote traceback"
        assert fields["raw_result"]["error_scope"] == "account_connection"
    calculate.assert_awaited_once_with(account, "code", execution_id="e")


@pytest.mark.parametrize("invalid", [None, "account_id", "raw_weights", "normalized_weights"])
def test_rebalance_retry_reuses_only_complete_owned_target(monkeypatch, invalid):
    account = build_account()
    saved = {"account_id": 1, "raw_weights": {"rb2610": 0.5}, "normalized_weights": {"rb2610": 0.25}}
    if invalid is not None:
        saved[invalid] = 2 if invalid == "account_id" else None
    trade = AsyncMock(return_value={"is_success": 1})
    resolve = AsyncMock(side_effect=AssertionError("冻结目标不应重算"))
    append = AsyncMock(side_effect=AssertionError("冻结目标不应重复追加"))
    monkeypatch.setattr(rebalance_execution, "_load_rebalance_account", AsyncMock(return_value=account))
    monkeypatch.setattr(rebalance_execution, "trade_channel_check", AsyncMock())
    monkeypatch.setattr(rebalance_execution, "get_execution_target_snapshot", AsyncMock(return_value=saved))
    monkeypatch.setattr(rebalance_execution, "_resolve_rebalance_request", resolve)
    monkeypatch.setattr(rebalance_execution, "append_target_weight_snapshot", append)
    monkeypatch.setattr(rebalance_execution, "trade", trade)

    if invalid is not None:
        with pytest.raises(ValueError, match="目标快照"):
            asyncio.run(rebalance_execution._run_account_rebalance(1, execution_id="retry"))
        trade.assert_not_awaited()
    else:
        for _ in range(2):
            assert asyncio.run(rebalance_execution._run_account_rebalance(1, execution_id="retry"))["is_success"] == 1
        assert trade.await_count == 2
        assert trade.await_args.args[1] == saved["raw_weights"]
        assert trade.await_args.kwargs["normalized_target"] == saved["normalized_weights"]
        assert trade.await_args.kwargs["portfolio_id"] is None
    resolve.assert_not_awaited()
    append.assert_not_awaited()


@pytest.mark.parametrize(
    ("targets", "held", "skip"),
    [
        ({}, "c2701", True),
        ({"m2701": 1}, "c2701", True),
        ({"ag2701": 1}, "c2701", False),
        ({}, "ag2701", False),
        ({}, None, False),
    ],
)
def test_ctp_closed_snapshot_reference(monkeypatch, targets, held, skip):
    monkeypatch.setattr(rebalance_execution, "clock_now", lambda tz: datetime(2026, 12, 2, 23, 15, tzinfo=tz))
    snapshot = {"id": 42, "assets": {"positions": [{"symbol": held, "volume": 2}]}} if held else None
    monkeypatch.setattr(rebalance_execution, "latest_asset_snapshot", AsyncMock(return_value=snapshot))
    manager = SimpleNamespace(execute_trade=AsyncMock(return_value=(None, {})))
    monkeypatch.setattr(rebalance_execution, "get_worker_backend_manager", lambda: manager)
    save = AsyncMock(return_value={"record_id": 1})
    monkeypatch.setattr(rebalance_execution, "append_success_execute_record", save)
    monkeypatch.setattr(
        rebalance_execution,
        "append_execute_record_from_output",
        AsyncMock(return_value={"record_id": 1, "is_success": 1}),
    )
    asyncio.run(
        rebalance_execution.trade(build_account(), targets, execution_id="closed", portfolio_closed_symbols=["rb2705"])
    )
    if skip:
        manager.execute_trade.assert_not_awaited()
        assert save.await_args.kwargs["asset_snapshot_id"] == 42
        result = save.await_args.args[2]
        assert result["status"] == "NOOP" and "account_assets" not in result
        assert set(result["symbol_results"]) == {"rb2705", held, *targets}
    else:
        manager.execute_trade.assert_awaited_once()
        save.assert_not_awaited()
