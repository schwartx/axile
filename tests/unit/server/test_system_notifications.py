"""系统告警配置、试跑与真实结果的边界契约。"""

import asyncio
import io
import json
import sqlite3
import urllib.request
from contextlib import closing

import httpx
import pytest
from fastapi import FastAPI
from fastapi.testclient import TestClient

import axile.common.config as cfg
from axile.common.default_system_notification import DEFAULT_SYSTEM_NOTIFICATION_CODE
from axile.common.notification_function import NotificationFunctionResult
from axile.server import error_notifications
from axile.server._native import _core
from axile.server.api.routes import init as init_module
from axile.server.core import db
from axile.server.execution import notification_state
from tests.sqlite_oracle import utc_time


@pytest.fixture
def client(monkeypatch, tmp_path):
    toml = tmp_path / "config.toml"
    toml.write_text('exe_err_feishu_key = "saved-key"\n')
    monkeypatch.setattr(cfg, "CONFIG_TOML_PATH", toml)
    monkeypatch.setattr(cfg.settings, "exe_err_feishu_key", "saved-key")
    monkeypatch.setattr(cfg.settings, "system_execution_notification_mode", "function")
    monkeypatch.setattr(cfg.settings, "system_execution_notification_code", "def notify(context):\n    pass\n")
    app = FastAPI()
    app.include_router(init_module.router, prefix="/api/v1")
    return TestClient(app)


def test_function_mode_requires_valid_code_but_default_keeps_inactive_draft(client):
    response = client.patch(
        "/api/v1/init/execution-alert",
        json={
            "system_execution_notification_mode": "function",
            "system_execution_notification_code": "",
        },
    )
    assert response.status_code == 422
    response = client.patch(
        "/api/v1/init/execution-alert",
        json={
            "system_execution_notification_mode": "default",
            "system_execution_notification_code": "unfinished",
        },
    )
    assert response.status_code == 200
    assert cfg.settings.system_execution_notification_code == "unfinished"


def test_trial_reports_real_source_error(client):
    response = client.post(
        "/api/v1/init/execution-alert/function/test",
        json={
            "code": "async def notify(context):\n    raise RuntimeError('source error')",
        },
    )
    assert response.json()["ok"] is False
    assert response.json()["error_line"] == 2
    assert "source error" in response.json()["message"]


def test_quota_trial_exposes_warning_data_without_error_or_persisting_result(client, monkeypatch):
    results = []
    monkeypatch.setattr(error_notifications, "record_system_notification_result", results.append)
    response = client.post(
        "/api/v1/init/execution-alert/function/test",
        json={
            "event_type": "account_control.warning",
            "code": "def notify(context):\n    assert context['event_type'] == 'account_control.warning'\n    assert context['error'] is None\n    assert context['quota']['used'] == 400\n    assert context['quota']['remaining'] == 100\n    assert context['is_test'] is True\n",
        },
    )
    assert response.json()["ok"] is True
    assert results == []


def test_default_function_template_formats_quota_card_without_exception(monkeypatch):
    requests = []

    def urlopen(request, **_kwargs):
        requests.append(json.loads(request.data))
        return io.BytesIO(b'{"code": 0}')

    monkeypatch.setenv("AXILE_SYSTEM_FEISHU_KEY", "test-only-key")
    monkeypatch.setattr(urllib.request, "urlopen", urlopen)
    namespace = {}
    exec(DEFAULT_SYSTEM_NOTIFICATION_CODE, namespace)
    namespace["notify"](
        {
            "event_type": "account_control.warning",
            "account": {"id": 1, "name": "额度测试"},
            "occurred_at": "2026-10-15T09:30:00+08:00",
            "execution_id": "exec",
            "error": None,
            "is_test": False,
            "quota": {
                "operation": "cancel_order",
                "used": 320,
                "limit": 400,
                "remaining": 80,
                "warning_percent": 80,
                "threshold_count": 320,
                "control_date": "2026-10-15",
                "timezone": "Asia/Shanghai",
            },
        }
    )
    card = requests[0]["card"]
    assert card["header"]["title"]["content"] == "账户额度预警"
    assert "撤单" in card["elements"][0]["content"]
    assert "320 / 400" in card["elements"][0]["content"]


def test_default_trial_can_use_saved_key(client, monkeypatch):
    captured = []
    async_client = httpx.AsyncClient

    async def respond(request: httpx.Request) -> httpx.Response:
        captured.append(request)
        return httpx.Response(200, json={"code": 0})

    def make_client(**kwargs):
        assert kwargs["trust_env"] is False
        return async_client(transport=httpx.MockTransport(respond), **kwargs)

    monkeypatch.setattr(httpx, "AsyncClient", make_client)
    assert client.post("/api/v1/init/test-feishu", json={"key": None}).json()["ok"]
    assert not client.post("/api/v1/init/test-feishu", json={"key": ""}).json()["ok"]
    (request,) = captured
    assert request.method == "POST"
    assert request.url.path.endswith("/saved-key")
    payload = json.loads(request.content)
    assert payload["msg_type"] == "interactive"
    assert payload["card"]["header"]["title"]["content"] == "🔔 axile 告警联通测试"


def test_feishu_trial_redacts_webhook_key_on_failure(client, monkeypatch):
    async_client = httpx.AsyncClient

    async def fail(request: httpx.Request) -> httpx.Response:
        raise httpx.ConnectError(f"request failed for {request.url}", request=request)

    monkeypatch.setattr(
        httpx, "AsyncClient", lambda **kwargs: async_client(transport=httpx.MockTransport(fail), **kwargs)
    )
    response = client.post("/api/v1/init/test-feishu", json={"key": "private-hook"}).json()
    assert not response["ok"]
    assert "[已隐藏]" in response["message"]
    assert "private-hook" not in response["message"]


def test_latest_result_is_persistent_and_older_completions_cannot_overwrite(client, monkeypatch, native_database):
    monkeypatch.setattr(db, "database_path", lambda: str(native_database))
    assert client.get("/api/v1/init/execution-alert/result").json()["ok"] is None
    latest = {
        "finished_at": "2026-09-30T10:02:00+08:00",
        "mode": "function",
        "event_type": "execution_timeout",
        "execution_id": "exec-new",
        "account_id": None,
        "ok": False,
        "error": "timeout",
    }
    notification_state.record_system_notification_result(latest)
    notification_state.record_system_notification_result(
        {
            "finished_at": "2026-09-30T10:01:00+08:00",
            "mode": None,
            "event_type": None,
            "execution_id": None,
            "account_id": None,
            "ok": True,
            "error": None,
        }
    )
    assert client.get("/api/v1/init/execution-alert/result").json() == {
        **latest,
        "finished_at": utc_time(latest["finished_at"]),
    }


def test_state_write_failure_does_not_escape_notification(client, monkeypatch, native_database):
    monkeypatch.setattr(db, "database_path", lambda: str(native_database))
    calls = []

    def notify(*args, **kwargs):
        calls.append(args)
        return NotificationFunctionResult(True)

    monkeypatch.setattr(error_notifications, "run_notification_function", notify)
    with closing(sqlite3.connect(native_database)) as connection, connection:
        connection.execute(
            "CREATE TRIGGER reject_system_result BEFORE INSERT ON system_notification_state "
            "BEGIN SELECT RAISE(ABORT, 'disk unavailable'); END"
        )
    with pytest.raises(_core.NativeError, match="disk unavailable"):
        notification_state.record_system_notification_result(
            {
                "finished_at": "2026-10-23T10:00:00",
                "mode": None,
                "event_type": None,
                "execution_id": None,
                "account_id": None,
                "ok": True,
                "error": None,
            }
        )
    asyncio.run(error_notifications.send_feishu_error(RuntimeError("error"), None, "saved-key"))
    assert len(calls) == 1
    assert client.get("/api/v1/init/execution-alert/result").json()["ok"] is None
