"""账户执行终止接口的路由测试。"""

from __future__ import annotations

from collections.abc import AsyncGenerator

from fastapi import FastAPI
from fastapi.testclient import TestClient

from axile.common.trade_channel import TradeChannel
from axile.domain.execution import ExecutionKind, ExecutionTaskStatus, ExecutionTerminateMode
from axile.server.api.deps import get_db
from axile.server.api.routes import account as account_routes
from axile.server.api.routes import account_execution as account_execution_routes
from axile.server.db.models import Account
from axile.server.execution.registry import ExecutionTaskState


class _RouteSession:
    def __init__(self, account: Account | None) -> None:
        self._account = account

    async def get(self, _model: object, account_id: int) -> Account | None:
        if self._account is not None and self._account.id == account_id:
            return self._account
        return None


def _build_account() -> Account:
    return Account(
        id=1,
        name="ctp-testnet-sim",
        market="期货",
        trade_channel=TradeChannel.CTP,
        account_config={"api_key": "k", "secret_key": "s", "is_testnet": True},
        is_started=True,
        cron_expr="3,6,9 * * * *",
        remark=None,
        brokerage="ctp",
        weight_precision=0.001,
        long_leverage=1.0,
        short_leverage=1.0,
        algorithm={"method": "SINGLE-MAKER", "params": {}},
        trade_rules={},
        forbidden_symbols=[],
        risk_symbols=[],
        feishu_key=None,
        portfolio_id=1,
        write_empty_record=0,
    )


def _build_app(account: Account | None) -> FastAPI:
    app = FastAPI()
    app.include_router(account_routes.router)

    async def _override_get_db() -> AsyncGenerator[_RouteSession, None]:
        yield _RouteSession(account)

    app.dependency_overrides[get_db] = _override_get_db
    return app


def test_terminate_account_execution_route_returns_conflict_without_running_execution(monkeypatch) -> None:
    """当账户当前没有活跃 execution 时，应返回 409。"""
    monkeypatch.setattr(account_execution_routes, "get_running_execution_id", lambda _account_id: None)

    client = TestClient(_build_app(_build_account()))
    response = client.post("/account/1/terminate", json={"mode": "graceful"})

    assert response.status_code == 409
    assert response.json()["detail"] == "账户当前没有活跃执行"


def test_terminate_account_execution_route_returns_running_execution(monkeypatch) -> None:
    """账户级终止接口应转发到当前运行中的 execution。"""

    async def fake_get_execution_status(_execution_id: str) -> dict[str, object]:
        return {
            "execution_id": "exec-2",
            "account_id": 1,
            "execution_kind": ExecutionKind.CLEAR_POSITIONS,
            "status": ExecutionTaskStatus.RUNNING,
            "created_at": "2026-03-22T10:00:00",
        }

    async def fake_terminate_running_account_execution(
        account_id: int,
        *,
        reason: str | None,
        mode: ExecutionTerminateMode,
    ) -> object:
        assert account_id == 1
        assert reason == "manual stop"
        assert mode == ExecutionTerminateMode.CANCEL_PENDING
        return ExecutionTaskState(
            execution_id="exec-2",
            account_id=1,
            execution_kind=ExecutionKind.CLEAR_POSITIONS,
            status=ExecutionTaskStatus.TERMINATING,
            created_at="2026-03-22T10:00:00",
        )

    monkeypatch.setattr(account_execution_routes, "get_running_execution_id", lambda _account_id: "exec-2")
    monkeypatch.setattr(account_execution_routes, "get_execution_status", fake_get_execution_status)
    monkeypatch.setattr(
        account_execution_routes,
        "terminate_running_account_execution",
        fake_terminate_running_account_execution,
    )

    client = TestClient(_build_app(_build_account()))
    response = client.post(
        "/account/1/terminate",
        json={"reason": "manual stop", "mode": "cancel_pending"},
    )

    assert response.status_code == 202
    assert response.json() == {
        "message": "已受理终止请求",
        "account_id": 1,
        "execution_id": "exec-2",
        "status": "TERMINATING",
    }


def test_reconciliation_route_requires_correlated_terminal_broker_orders(monkeypatch) -> None:
    confirmed: list[tuple[int, str, dict]] = []

    async def confirm(account_id, execution_id, evidence):
        confirmed.append((account_id, execution_id, evidence.model_dump()))
        return execution_id == "exec-1"

    async def get_status(execution_id):
        return {
            "execution_id": execution_id,
            "account_id": 1,
            "execution_kind": "rebalance",
            "status": "RECONCILED",
            "created_at": "2026-12-08 11:18:35",
        }

    monkeypatch.setattr(account_execution_routes, "confirm_execution_reconciliation", confirm)
    monkeypatch.setattr(account_execution_routes, "get_execution_status", get_status)
    client = TestClient(_build_app(_build_account()))
    path = "/account/1/executions/exec-1/reconcile"
    evidence = {
        "operator": "operator-a",
        "note": " 柜台委托已核对 ",
        "all_orders_reconciled": True,
        "orders": [
            {
                "broker_order_id": "broker-1",
                "terminal_status": "filled",
                "execution_link_evidence": "与原执行审计中的 cl_ord_id 一致",
            }
        ],
    }
    assert client.post(path, json={"note": "柜台委托已核对"}).status_code == 422
    assert client.post(path, json={**evidence, "orders": []}).status_code == 422
    assert client.post(path, json={**evidence, "all_orders_reconciled": False}).status_code == 422
    order = evidence["orders"][0]
    assert (
        client.post(path, json={**evidence, "orders": [{**order, "execution_link_evidence": " "}]}).status_code == 422
    )
    assert client.post(path, json={**evidence, "orders": [{**order, "terminal_status": "open"}]}).status_code == 422
    assert client.post(path, json={**evidence, "orders": [order, order]}).status_code == 422
    assert confirmed == []
    response = client.post(path, json=evidence)
    assert response.status_code == 200
    assert response.json()["status"] == "RECONCILED"
    assert confirmed == [(1, "exec-1", {**evidence, "note": "柜台委托已核对"})]
    assert client.post("/account/1/executions/other/reconcile", json=evidence).status_code == 409
