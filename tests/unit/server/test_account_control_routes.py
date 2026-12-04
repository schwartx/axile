"""账户路由的配置校验与原生事务契约。"""

from __future__ import annotations

import json
from contextlib import closing
from dataclasses import fields
from unittest.mock import AsyncMock, Mock

import pytest
from fastapi import FastAPI
from fastapi.testclient import TestClient

from axile.common.default_account_notification import DEFAULT_ACCOUNT_NOTIFICATION_CODE
from axile.common.serialization import from_payload, to_payload
from axile.common.trade_channel import TradeChannel
from axile.executor.account_control.exceptions import AccountControlConfigError
from axile.executor.account_control.models import AccountControlOverride
from axile.executor.account_control.presets import resolve_account_control_policy
from axile.executor.account_control.registry import (
    ensure_default_account_control_registry_bootstrapped,
    reset_default_account_control_registry_for_tests,
)
from axile.server._native import _core
from axile.server.api.deps import get_scheduler
from axile.server.api.routes import account as account_routes
from axile.server.api.routes import account_crud as account_crud_routes
from axile.server.db.models import Account, AccountCreate
from axile.server.execution import account_runtime_sync
from tests.conftest import native_store_call
from tests.sqlite_oracle import connect as oracle_connect
from tests.unit.server._native_read_views import account_view
from tests.unit.server._runtime_db_support import to_us


@pytest.fixture(autouse=True)
def _seed_account_control_registry() -> None:
    registry = reset_default_account_control_registry_for_tests()
    ensure_default_account_control_registry_bootstrapped()
    registry.freeze()


def test_new_futures_controls_use_algorithm_scopes_and_preserve_saved_contracts():
    previous = _build_account(forbidden_symbols=["c2701"])
    patch = {"forbidden_symbols": ["c2701", "c", "DCE.c"], "risk_symbols": ["ag"]}
    account_crud_routes._normalize_futures_controls(patch, "ctp", previous)
    assert patch == {"forbidden_symbols": ["c2701", "DCE.c"], "risk_symbols": ["SHFE.ag"]}
    with pytest.raises(ValueError, match="品种代码格式"):
        account_crud_routes._normalize_futures_controls({"risk_symbols": ["c2701"]}, "ctp", previous)


class _Scheduler:
    def get_job(self, _job_id: str) -> None:
        return None


def _build_account(
    *,
    preset: str = "default",
    trade_channel: TradeChannel = TradeChannel("ctp"),
    override: dict[str, object] | None = None,
    **changes: object,
) -> Account:
    data = {
        "id": 1,
        "name": "ctp-testnet-sim",
        "market": "期货",
        "trade_channel": trade_channel,
        "account_config": {
            "broker_id": "9999",
            "investor_id": "test",
            "password": "test",
            "td_front": "tcp://td:1",
            "md_front": "tcp://md:2",
            "app_id": "app",
            "auth_code": "auth",
        },
        "is_started": True,
        "cron_expr": "*/5 * * * *",
        "remark": None,
        "brokerage": "ctp",
        "weight_precision": 0.001,
        "long_leverage": 1.0,
        "short_leverage": 1.0,
        "algorithm": {"method": "SINGLE-MAKER", "params": {}},
        "empty_positions_algorithm": None,
        "trade_rules": {},
        "forbidden_symbols": [],
        "risk_symbols": [],
        "feishu_key": None,
        "portfolio_id": 1,
        "write_empty_record": 0,
        "account_control_preset": preset,
        "account_control_override": override,
    }
    return from_payload(Account, data | changes)


def _account_payload() -> dict[str, object]:
    return to_payload(_build_account(), mode="json", include={item.name for item in fields(AccountCreate)})


def _build_app() -> FastAPI:
    from axile.server.app import control_config_exception_handler

    app = FastAPI()
    app.add_exception_handler(AccountControlConfigError, control_config_exception_handler)
    app.include_router(account_routes.router)
    app.dependency_overrides[get_scheduler] = _Scheduler
    return app


async def _synchronized_runtime_sync(account_id: int, *_args: object, **_kwargs: object) -> dict:
    return {"account_id": account_id, "status": "synchronized", "revision": 1, "attempts": 0}


def _seed_account(database, **changes: object) -> Account:
    saved = native_store_call(
        database,
        "account_create",
        {"account": to_payload(_build_account(**changes), mode="json"), "now": "2026-10-23T09:00:00"},
    )
    return from_payload(Account, saved["account"])


def _load_account(database, account_id: int = 1) -> Account:
    return from_payload(Account, native_store_call(database, "account_get", {"account_id": account_id}))


@pytest.mark.parametrize("custom", [True, False])
def test_notification_save_accepts_explicit_key(account_client, custom) -> None:
    client, database = account_client
    _seed_account(database, is_started=False, feishu_key="saved-key")
    code = "def notify(context): pass" if custom else DEFAULT_ACCOUNT_NOTIFICATION_CODE
    response = client.patch("/account/1", json={"execution_notification_code": code, "feishu_key": "new-key"})
    assert response.status_code == 200, response.text
    saved = _load_account(database)
    assert saved.execution_notification_code == code
    assert saved.feishu_key == "new-key"
    cleared = client.patch("/account/1", json={"feishu_key": None})
    assert cleared.status_code == 200, cleared.text
    assert _load_account(database).feishu_key is None


def test_editing_custom_function_preserves_saved_notification_key(account_client) -> None:
    client, database = account_client
    _seed_account(
        database, is_started=False, feishu_key="saved-key", execution_notification_code="def notify(context): pass"
    )
    response = client.patch("/account/1", json={"execution_notification_code": "def notify(context): return None"})
    assert response.status_code == 200, response.text
    assert _load_account(database).feishu_key == "saved-key"


@pytest.mark.parametrize("custom", [True, False])
def test_create_notification_accepts_explicit_key(account_client, custom) -> None:
    client, database = account_client
    code = "def notify(context): pass" if custom else DEFAULT_ACCOUNT_NOTIFICATION_CODE
    response = client.post(
        "/account/",
        json=_account_payload() | {"is_started": False, "feishu_key": "new-key", "execution_notification_code": code},
    )
    assert response.status_code == 201, response.text
    assert _load_account(database, response.json()["id"]).feishu_key == "new-key"


@pytest.fixture
def account_client(native_database, monkeypatch):
    from axile.server.core import db
    from axile.server.execution import notification_outbox, supplements

    ensure_default_account_control_registry_bootstrapped()
    monkeypatch.setattr(db, "database_path", lambda: str(native_database))
    monkeypatch.setattr(account_crud_routes, "reconcile_account_runtime", _synchronized_runtime_sync)
    monkeypatch.setattr(supplements, "reap_cancelled_queue", AsyncMock())
    monkeypatch.setattr(notification_outbox, "wake_notifications", lambda _id: None)
    monkeypatch.setattr(account_crud_routes, "get_running_execution_id", lambda _id: None)
    monkeypatch.setattr(account_crud_routes, "get_queued_execution_id", lambda _id: None)
    monkeypatch.setattr(account_crud_routes, "drop_account_worker", AsyncMock())
    with closing(oracle_connect(native_database)) as connection, connection:
        connection.execute(
            "INSERT INTO portfolio(id,name,market,custom_calc_py_code,created_at_us,updated_at_us) VALUES(1,?,?,?,?,?)",
            ("组合", "期货", "def calculate_portfolio(context): return {}", to_us("2026-10-23"), to_us("2026-10-23")),
        )
    with TestClient(_build_app()) as client:
        yield client, native_database


def test_account_public_returns_connection_credentials_but_omits_webhook() -> None:
    account = _build_account(feishu_key="unique-feishu-webhook-key")
    account.account_config["password"] = "unique-account-password"
    payload = json.dumps(account_view(account), separators=(",", ":"))
    assert "unique-account-password" in payload
    assert "unique-feishu-webhook-key" not in payload
    assert '"account_config"' not in payload and '"feishu_key"' not in payload
    assert '"account_configured":true' in payload and '"feishu_configured":true' in payload


def test_runtime_sync_get_keeps_public_projection_and_missing_states(account_client) -> None:
    client, database = account_client
    _seed_account(database)
    for sync_status in ("pending", "synchronized", "failed"):
        with closing(oracle_connect(database)) as connection, connection:
            connection.execute(
                "UPDATE accountruntimesync SET status=?,revision=?,attempts=3,last_error=?,last_attempt_at_us=1792832400000000,create_request_key='private' WHERE account_id=1",
                (sync_status, 2**63 - 1, "等待核对"),
            )
        response = client.get("/account/1/runtime-sync")
        assert response.status_code == 200, response.text
        assert response.json() == {
            "status": sync_status,
            "revision": 2**63 - 1,
            "attempts": 3,
            "last_error": "等待核对",
            "last_attempt_at": "2026-10-24T09:00:00.000000Z",
            "synchronized_at": None,
        }
    with closing(oracle_connect(database)) as connection, connection:
        connection.execute("DELETE FROM accountruntimesync WHERE account_id=1")
    missing = client.get("/account/1/runtime-sync")
    assert missing.status_code == 202 and missing.json() == {"detail": "账户运行态尚待首次同步"}
    absent = client.get("/account/999/runtime-sync")
    assert absent.status_code == 404 and absent.json() == {"detail": "账户不存在"}


def test_native_public_queries_match_existing_public_contract(account_client) -> None:
    client, database = account_client
    source = _seed_account(database, feishu_key="private-webhook")
    expected = account_view(source)
    detail = client.get("/account/1")
    listing = client.get("/account/")
    assert detail.status_code == 200, detail.text
    assert listing.status_code == 200, listing.text
    assert detail.json() == expected
    assert listing.json() == {"data": [expected]}
    assert "private-webhook" not in detail.text


@pytest.mark.parametrize(
    "override",
    [
        pytest.param(None, id="null"),
        pytest.param({}, id="empty"),
        pytest.param(
            {
                "timezone": "UTC",
                "operations": {
                    "place_order": {
                        "daily_warning_percent": 80,
                        "account": {"per_day": {"limit": 7, "on_trigger": "block"}},
                    }
                },
            },
            id="issue-72",
        ),
        pytest.param(
            {
                "timezone": None,
                "operations": {
                    "place_order": {
                        "priority": 0,
                        "daily_warning_percent": None,
                        "account": {"per_minute": {"limit": 0}, "per_day": {"unlimited": True}},
                        "symbol": {"per_day": {"limit": 0, "on_trigger": "block"}},
                    },
                    "cancel_order": {},
                    "query_account": {"account": {"per_minute": {"on_trigger": "block"}}},
                },
                "groups": {"ctp_td_global": {"min_interval_ms": {"limit": 1000}}},
            },
            id="partial-zero-unlimited",
        ),
    ],
)
def test_override_has_one_public_shape_across_account_routes(account_client, override) -> None:
    client, database = account_client
    model = None if override is None else from_payload(AccountControlOverride, override)
    expected = None if model is None else to_payload(model, mode="json")
    created = client.post(
        "/account/",
        json=_account_payload()
        | {"is_started": False, "account_control_preset": "ctp", "account_control_override": override},
    )
    assert created.status_code == 201, created.text
    account_id = created.json()["id"]
    assert created.json()["account_control_override"] == expected

    updated = client.patch(f"/account/{account_id}", json={"account_control_override": override})
    assert updated.status_code == 200, updated.text
    assert updated.json()["account_control_override"] == expected
    saved = native_store_call(database, "account_get", {"account_id": account_id})
    assert saved["account_control_override"] == override

    detail = client.get(f"/account/{account_id}")
    listing = client.get("/account/")
    policy = client.get(f"/account/{account_id}/control/policy")
    for response in (detail, listing, policy):
        assert response.status_code == 200, response.text
    assert detail.json()["account_control_override"] == expected
    assert listing.json()["data"][0]["account_control_override"] == expected
    assert policy.json()["override"] == expected
    assert policy.json()["effective_policy"] == to_payload(
        resolve_account_control_policy("ctp", model), mode="json", exclude={"preset_key", "operation_groups"}
    )
    assert native_store_call(database, "account_get", {"account_id": account_id}) == saved

    copied = client.post(f"/account/{account_id}/copy", json={"name": "copy"})
    assert copied.status_code == 201, copied.text
    assert copied.json()["account_control_override"] == expected
    assert client.get(f"/account/{copied.json()['id']}").json()["account_control_override"] == expected


@pytest.mark.parametrize("path,operation", [("/account/1", "account_info_json"), ("/account/", "account_list_json")])
def test_account_native_bytes_reach_http_unchanged(account_client, monkeypatch, path, operation) -> None:
    client, _ = account_client
    content = b'{ "native": [false, 0, null] }\n'
    query = Mock(return_value=content)
    monkeypatch.setattr(_core, operation, query)
    response = client.get(path)
    assert response.status_code == 200, response.text
    assert response.content == content
    assert query.call_count == 1


@pytest.mark.parametrize("target", ["account", "symbol", "group"])
@pytest.mark.parametrize(
    "scope",
    [
        {},
        {"per_day": None},
        {"per_day": {}},
        {"per_day": {"on_trigger": "block"}},
        {"per_day": {"limit": 0, "unlimited": False}},
        {"per_day": {"unlimited": True}},
        {"per_minute": {"limit": 5, "on_trigger": "wait"}},
        {"min_interval_ms": {"limit": 1}},
    ],
)
def test_native_override_shape_matches_model_defaults_and_plugin_keys(target, scope) -> None:
    registry = reset_default_account_control_registry_for_tests()
    ensure_default_account_control_registry_bootstrapped()
    registry.register_group("plugin_group")
    registry.register_operation("plugin_operation", groups={"plugin_group"})
    registry.freeze()
    override = (
        {"groups": {"plugin_group": scope}}
        if target == "group"
        else {"operations": {"plugin_operation": {target: scope}}}
    )
    account = to_payload(_build_account(), mode="json") | {"account_control_override": override}
    result = native_store_call(
        "", "account_public", {"account": account, **account_crud_routes._account_read_request()}
    )
    assert result["account_control_override"] == to_payload(from_payload(AccountControlOverride, override), mode="json")


@pytest.mark.parametrize(
    "override",
    [
        [],
        {"operations": None},
        {"operations": []},
        {"operations": {"place_order": None}},
        {"operations": {"place_order": {"account": []}}},
        {"operations": {"place_order": {"symbol": {"per_day": 7}}}},
        {"groups": None},
        {"groups": []},
        {"groups": {"ctp_td_global": None}},
    ],
)
def test_corrupt_override_structure_is_a_server_error(account_client, override) -> None:
    client, database = account_client
    _seed_account(database)
    with closing(oracle_connect(database)) as connection, connection:
        connection.execute(
            "UPDATE account_settings SET execution=json_set(execution, '$.account_control_override', json(?)) WHERE account_id=1",
            (json.dumps(override),),
        )
    with pytest.raises(AccountControlConfigError) as caught:
        from_payload(AccountControlOverride, override)
    for path in ("/account/1", "/account/", "/account/1/control/policy"):
        response = client.get(path)
        assert response.status_code == 500, response.text
        assert response.json()["detail"] == caught.value.details


@pytest.mark.parametrize(
    "mutation",
    [
        *[
            pytest.param(
                f"UPDATE account_settings SET {column}='[]' WHERE account_id=1",
                id=f"{column}-array",
            )
            for column in ("connection", "execution", "schedule", "notification", "backtest")
        ],
        pytest.param("UPDATE account_settings SET connection='{' WHERE account_id=1", id="malformed-json"),
        pytest.param("UPDATE account SET name=x'FF' WHERE id=1", id="binary-field"),
        pytest.param("UPDATE account SET name=CAST(x'FF' AS TEXT) WHERE id=1", id="invalid-utf8"),
    ],
)
def test_corrupt_account_data_is_a_server_error(account_client, mutation) -> None:
    client, database = account_client
    _seed_account(database)
    with closing(oracle_connect(database)) as connection, connection:
        connection.execute(mutation)

    with pytest.raises(_core.NativeError) as caught:
        native_store_call(database, "account_get", {"account_id": 1})
    assert caught.value.args[0] == "ACCOUNT_DATA"
    for path in ("/account/1", "/account/"):
        response = client.get(path)
        assert response.status_code == 500, response.text
        assert response.json()["detail"] == caught.value.args[1]


def test_invalid_account_request_keeps_input_error(account_client) -> None:
    client, database = account_client
    _seed_account(database)
    with pytest.raises(_core.NativeError) as caught:
        native_store_call(
            database,
            "account_update",
            {"account_id": 1, "patch": {"account_config": []}, "now": "2026-10-24T12:00:00"},
        )
    assert caught.value.args[0] == "ACCOUNT_INPUT"
    assert client.patch("/account/1", json={"account_config": []}).status_code == 422


@pytest.mark.parametrize(
    ("patch", "message"),
    [
        ({"account_control_preset": "unknown"}, "未知"),
        ({"account_config": {"td_front": "tcp://host"}}, "account_config.td_front:"),
        ({"account_config": {"legacy_option": True}}, "account_config.legacy_option:"),
    ],
)
def test_create_rejects_invalid_configuration_before_write(account_client, patch, message) -> None:
    client, database = account_client
    payload = _account_payload()
    if "account_config" in patch:
        payload["account_config"] |= patch["account_config"]
    else:
        payload |= patch
    response = client.post("/account/", json=payload)
    assert response.status_code == 422
    detail = response.json()["detail"]
    assert message in (detail["message"] if "account_control_preset" in patch else detail)
    assert client.get("/account/").json() == {"data": []}


def test_create_account_requires_explicit_account_control_preset(account_client) -> None:
    client, _ = account_client
    payload = _account_payload()
    payload.pop("account_control_preset")
    assert client.post("/account/", json=payload).status_code == 422


def test_create_rejects_incompatible_preset(account_client) -> None:
    client, _ = account_client
    payload = _account_payload() | {
        "trade_channel": "gm",
        "account_control_preset": "ctp",
        "account_config": {"account_id": "gm-account", "token": "token", "serv_addr": "127.0.0.1:7001"},
    }
    response = client.post("/account/", json=payload)
    assert response.status_code == 422
    assert response.json()["detail"]["code"] == "CONTROL_CONFIG_INCOMPATIBLE_PRESET"


@pytest.mark.parametrize("creating", [True, False])
def test_normalizes_channel_config_before_persistence(account_client, creating) -> None:
    client, database = account_client
    config = {
        "channel_type": "ctp",
        "account_mode": "sim",
        "tq_username": "user",
        "tq_password": "secret",
        "broker_name": "hidden-broker",
        "account_id": "hidden-account",
        "account_password": "hidden-password",
    }
    if creating:
        response = client.post("/account/", json=_account_payload() | {"trade_channel": "tq", "account_config": config})
    else:
        _seed_account(database)
        response = client.patch("/account/1", json={"trade_channel": "tq", "account_config": config})
    assert response.status_code == (201 if creating else 200), response.text
    assert "account_config" not in response.json()
    assert _load_account(database).account_config == {
        "account_mode": "sim",
        "tq_username": "user",
        "tq_password": "secret",
        "initial_balance": 10_000_000.0,
    }


def test_update_preset_override_replacement_and_null(account_client) -> None:
    client, database = account_client
    _seed_account(database, override={"timezone": "Asia/Shanghai"})
    response = client.patch(
        "/account/1",
        json={
            "account_control_preset": "ctp",
            "account_control_override": {
                "operations": {"cancel_order": {"account": {"per_day": {"limit": 8, "on_trigger": "block"}}}},
            },
        },
    )
    assert response.status_code == 200, response.text
    override = response.json()["account_control_override"]
    assert override["timezone"] is None
    assert set(override["operations"]) == {"cancel_order"}
    assert (
        _load_account(database).account_control_override["operations"]["cancel_order"]["account"]["per_day"]["limit"]
        == 8
    )
    cleared = client.patch("/account/1", json={"account_control_override": None})
    assert cleared.status_code == 200
    assert _load_account(database).account_control_override is None


def test_update_rejects_removed_insert_order_override(account_client) -> None:
    client, database = account_client
    _seed_account(database)
    response = client.patch(
        "/account/1",
        json={
            "account_control_override": {
                "operations": {"insert_order": {"account": {"per_minute": {"limit": 3, "on_trigger": "wait"}}}},
            }
        },
    )
    assert response.status_code == 422
    assert "未注册的 operation key" in str(response.json()["detail"])


@pytest.mark.parametrize("replacement", [None, {"timezone": "UTC"}])
def test_update_rejects_corrupt_saved_override_before_write_and_allows_repair(account_client, replacement) -> None:
    client, database = account_client
    _seed_account(database)
    corrupt_override = {"operations": []}
    with closing(oracle_connect(database)) as connection, connection:
        connection.execute(
            "UPDATE account_settings SET execution=json_set(execution, '$.account_control_override', json(?)) WHERE account_id=1",
            (json.dumps(corrupt_override),),
        )
    before = native_store_call(database, "account_get", {"account_id": 1})
    with pytest.raises(AccountControlConfigError) as caught:
        from_payload(AccountControlOverride, corrupt_override)

    rejected = client.patch("/account/1", json={"name": "changed"})
    assert rejected.status_code == 500, rejected.text
    assert rejected.json()["detail"] == caught.value.details
    assert native_store_call(database, "account_get", {"account_id": 1}) == before

    repaired = client.patch("/account/1", json={"name": "repaired", "account_control_override": replacement})
    assert repaired.status_code == 200, repaired.text
    saved = native_store_call(database, "account_get", {"account_id": 1})
    assert saved["name"] == "repaired"
    assert saved["account_control_override"] == replacement
    assert saved["runtime_sync"]["revision"] == before["runtime_sync"]["revision"] + 1


@pytest.mark.parametrize("creating", [True, False])
@pytest.mark.parametrize(
    "override",
    [
        [],
        {"operations": {"place_order": {"account": {"per_day": {"limit": -1}}}}},
        {"timezone": "\ud800"},
        {"operations": {"\udfff": {}}},
    ],
)
def test_invalid_override_keeps_structured_error_and_database(account_client, creating, override) -> None:
    client, database = account_client
    if not creating:
        _seed_account(database)
    before = client.get("/account/").json()
    with pytest.raises(AccountControlConfigError) as caught:
        from_payload(AccountControlOverride, override)
    patch = {"account_control_override": override}
    response = client.request(
        "POST" if creating else "PATCH",
        "/account/" if creating else "/account/1",
        content=json.dumps(_account_payload() | patch if creating else patch),
        headers={"content-type": "application/json"},
    )
    assert response.status_code == 422, response.text
    assert response.json()["detail"] == caught.value.details
    assert client.get("/account/").json() == before


def test_policy_distinguishes_invalid_preview_and_corrupt_saved_preset(account_client) -> None:
    client, database = account_client
    _seed_account(database)
    preview = client.get("/account/1/control/policy", params={"preset_key": "unknown"})
    assert preview.status_code == 422
    assert preview.json()["detail"]["code"] == "CONTROL_CONFIG_UNKNOWN_PRESET"
    with closing(oracle_connect(database)) as connection, connection:
        connection.execute(
            "UPDATE account_settings SET execution=json_set(execution, '$.account_control_preset', 'unknown') WHERE account_id=1"
        )
    saved = client.get("/account/1/control/policy")
    assert saved.status_code == 500
    assert saved.json()["detail"] == preview.json()["detail"]


def test_unhandled_config_error_preserves_details_in_http() -> None:
    app = _build_app()

    @app.get("/")
    async def saved_policy():
        return resolve_account_control_policy("unknown")

    with TestClient(app) as client:
        response = client.get("/")
    assert response.status_code == 500
    assert response.json()["detail"]["code"] == "CONTROL_CONFIG_UNKNOWN_PRESET"


def test_update_risk_symbols_persists_and_clears(account_client) -> None:
    client, database = account_client
    _seed_account(database)
    assert client.patch("/account/1", json={"risk_symbols": ["rb2610"]}).status_code == 200
    assert _load_account(database).risk_symbols == ["rb2610"]
    assert client.patch("/account/1", json={"risk_symbols": None}).status_code == 200
    assert _load_account(database).risk_symbols is None


@pytest.mark.parametrize("weight_precision", [0, -0.01, 0.03])
def test_invalid_weight_precision_does_not_mutate(account_client, weight_precision) -> None:
    client, database = account_client
    _seed_account(database)
    assert client.patch("/account/1", json={"weight_precision": weight_precision}).status_code == 422
    assert _load_account(database).weight_precision == 0.001
    assert client.post("/account/", json=_account_payload() | {"weight_precision": weight_precision}).status_code == 422
    assert len(client.get("/account/").json()["data"]) == 1


def test_update_same_channel_preserves_omitted_credentials(account_client) -> None:
    client, database = account_client
    _seed_account(database)
    response = client.patch("/account/1", json={"account_config": {"td_front": "tcp://new:1"}})
    assert response.status_code == 200
    assert _load_account(database).account_config["password"] == "test"
    assert _load_account(database).account_config["td_front"] == "tcp://new:1"


@pytest.mark.parametrize(
    ("patch", "reset_expected"),
    [
        ({"is_started": False}, False),
        ({"is_started": True}, False),
        ({"algorithm": {"method": "SINGLE-MAKER", "params": {"price_strategy": "PASSIVE"}}}, False),
        ({"trade_channel": "gm"}, False),
        ({"account_config": {"serv_addr": "127.0.0.1:7001"}}, False),
        ({"account_config": {"serv_addr": "127.0.0.1:7002"}}, True),
        ({"account_config": {"token": "new-token"}}, True),
    ],
)
def test_update_gm_resets_only_changed_connection(account_client, patch, reset_expected) -> None:
    client, database = account_client
    _seed_account(
        database,
        trade_channel=TradeChannel("gm"),
        account_config={
            "connection_mode": "service",
            "account_id": "test-account",
            "token": "test-token",
            "serv_addr": "127.0.0.1:7001",
        },
    )
    response = client.patch("/account/1", json=patch)
    assert response.status_code == 200, response.text
    saved = native_store_call(database, "account_get", {"account_id": 1})
    assert saved["runtime_sync"]["reset_worker"] is reset_expected
    assert (saved["connection_state"] is not None) is reset_expected


@pytest.mark.parametrize("condition", ["started", "scheduled", "running", "queued", "archived"])
def test_copy_rejects_unavailable_source(account_client, monkeypatch, condition) -> None:
    client, database = account_client
    _seed_account(database, is_started=condition == "started")
    if condition == "scheduled":
        monkeypatch.setattr(_Scheduler, "get_job", lambda *_args: object())
    elif condition == "running":
        monkeypatch.setattr(account_crud_routes, "get_running_execution_id", lambda _id: "running")
    elif condition == "queued":
        monkeypatch.setattr(account_crud_routes, "get_queued_execution_id", lambda _id: "queued")
    elif condition == "archived":
        archived = client.post("/account/1/archive")
        assert archived.status_code == 200, archived.text
    assert client.post("/account/1/copy", json={"name": "新账户"}).status_code == 409
    assert len(client.get("/account/?include_archived=true").json()["data"]) == 1


def test_copy_preserves_config_and_starts_without_source_history(account_client) -> None:
    client, database = account_client
    source = _seed_account(database, is_started=False, feishu_key="server-only-webhook")
    with closing(oracle_connect(database)) as connection, connection:
        connection.execute(
            "INSERT INTO executerecord(account_id,execution_id,is_success,created_at_us,facts_complete,audit_evidence,termination_evidence,result_input_kind,termination_kind,termination_cancel_ids_kind) VALUES(1,'old',1,1792627200000000,0,'{}','{}','absent','absent','absent')"
        )
        connection.execute(
            "INSERT INTO account_notification_state(account_id,last_success_at_us,execution_id) VALUES(1,1792627200000000,'old')"
        )
        connection.execute(
            "INSERT INTO portfolioaccount(account_id,portfolio_id,created_at_us) VALUES(1,NULL,1792627200000000)"
        )
        connection.execute(
            "INSERT INTO portfolioaccount(account_id,portfolio_id,created_at_us) VALUES(1,1,1792713600000000)"
        )
    response = client.post("/account/1/copy", json={"name": "  新账户  "})
    assert response.status_code == 201, response.text
    assert response.json()["archived_at"] is None
    assert "server-only-webhook" not in response.text
    copied = _load_account(database, response.json()["id"])
    assert copied.name == "新账户" and copied.is_started is False
    assert copied.copied_from_account_id == source.id and copied.copied_from_account_name == source.name
    assert copied.account_config["password"] == source.account_config["password"]
    assert copied.feishu_key == source.feishu_key
    assert copied.notification_state is None
    assert _load_account(database).name == source.name
    with closing(oracle_connect(database)) as connection, connection:
        assert (
            connection.execute("SELECT count(*) FROM executerecord WHERE account_id=?", (copied.id,)).fetchone()[0] == 0
        )
        assert (
            connection.execute("SELECT count(*) FROM portfolioaccount WHERE account_id=?", (copied.id,)).fetchone()[0]
            == 1
        )
        assert connection.execute("SELECT count(*) FROM executerecord WHERE account_id=1").fetchone()[0] == 1


def test_copy_and_runtime_sync_accept_legacy_algorithm_schedule(account_client, monkeypatch) -> None:
    client, database = account_client
    monkeypatch.setattr(
        account_crud_routes, "reconcile_account_runtime", account_runtime_sync.reconcile_account_runtime
    )
    monkeypatch.setattr(account_runtime_sync, "reconcile_china_channel_account", AsyncMock(return_value=True))
    source = _seed_account(database, is_started=False)
    existing_copy = _seed_account(database, id=2, is_started=False, copied_from_account_id=source.id)
    with closing(oracle_connect(database)) as connection, connection:
        connection.execute(
            "UPDATE account_settings SET execution=json_remove(execution,'$.algorithm_schedule') WHERE account_id=?",
            (source.id,),
        )
        connection.execute(
            "UPDATE account_settings SET execution=json_set(execution,'$.algorithm_schedule',NULL) WHERE account_id=?",
            (existing_copy.id,),
        )

    response = client.post(f"/account/{source.id}/copy", json={"name": "新账户"})
    assert response.status_code == 201, response.text
    created = response.json()
    assert created["algorithm_schedule"] == []
    assert created["runtime_sync"]["status"] == "synchronized"
    with closing(oracle_connect(database)) as connection:
        assert connection.execute(
            "SELECT json_type(execution,'$.algorithm_schedule') FROM account_settings WHERE account_id=?",
            (created["id"],),
        ).fetchone() == ("array",)

    retried = client.post(f"/account/{existing_copy.id}/runtime-sync/retry")
    assert retried.status_code == 200, retried.text
    assert retried.json()["status"] == "synchronized"


def test_create_idempotency_replays_before_custom_validation(account_client) -> None:
    client, database = account_client
    first = client.post("/account/", headers={"Idempotency-Key": "create-1"}, json=_account_payload())
    assert first.status_code == 201, first.text
    invalid = _account_payload() | {"account_control_preset": "unknown"}
    replay = client.post("/account/", headers={"Idempotency-Key": "create-1"}, json=invalid)
    assert replay.status_code == 202
    assert replay.json()["id"] == first.json()["id"]
    assert len(client.get("/account/").json()["data"]) == 1


@pytest.mark.parametrize("new_key", ["old-create", "new-create"])
def test_deleted_account_recreation_and_idempotent_retry_are_isolated(account_client, new_key) -> None:
    client, database = account_client
    old = client.post("/account/", headers={"Idempotency-Key": "old-create"}, json=_account_payload())
    assert old.status_code == 201, old.text
    old_id = old.json()["id"]
    assert client.delete(f"/account/{old_id}").status_code == 200
    assert native_store_call(database, "account_create_replay", {"idempotency_key": "old-create"}) is None

    payload = _account_payload() | {"name": "replacement"}
    created = client.post("/account/", headers={"Idempotency-Key": new_key}, json=payload)
    assert created.status_code == 201, created.text
    new_id = created.json()["id"]
    assert new_id > old_id
    replay = client.post(
        "/account/",
        headers={"Idempotency-Key": new_key},
        json=payload | {"account_control_preset": "unknown"},
    )
    assert replay.status_code == 202, replay.text
    assert replay.json()["id"] == new_id
    assert len(client.get("/account/").json()["data"]) == 1
    if new_key != "old-create":
        assert native_store_call(database, "account_create_replay", {"idempotency_key": "old-create"}) is None


def test_runtime_registration_failure_rolls_back_create_and_update(account_client) -> None:
    client, database = account_client
    _seed_account(database)
    with closing(oracle_connect(database)) as connection, connection:
        connection.executescript(
            "CREATE TRIGGER reject_sync_insert BEFORE INSERT ON accountruntimesync BEGIN SELECT RAISE(ABORT,'blocked'); END;"
            "CREATE TRIGGER reject_sync_update BEFORE UPDATE ON accountruntimesync BEGIN SELECT RAISE(ABORT,'blocked'); END;"
        )
    assert client.post("/account/", json=_account_payload() | {"name": "failed"}).status_code == 500
    assert client.patch("/account/1", json={"name": "failed", "portfolio_id": -1}).status_code == 500
    saved = _load_account(database)
    assert saved.name == "ctp-testnet-sim" and saved.portfolio_id == 1
    with closing(oracle_connect(database)) as connection, connection:
        for table in ("account", "account_settings", "portfolioaccount"):
            assert connection.execute(f"SELECT count(*) FROM {table}").fetchone()[0] == 1


def test_late_update_failure_rolls_back_connection_supplements_intent_and_outbox(account_client) -> None:
    from axile.server.connection_state import connection_config_key
    from axile.server.execution.supplements import fingerprint

    client, database = account_client
    account = _seed_account(database, supplement={"count": 2, "interval_minutes": 1})
    base = "2026-10-23T10:00:00+08:00"
    native_store_call(
        database,
        "supplement_create_group",
        {
            "account_id": 1,
            "group": {
                "id": "rollback-group",
                "fingerprint": fingerprint(account),
                "base_scheduled_at": base,
                "expires_at": "2026-10-23T10:15:00+08:00",
                "configured_count": 2,
                "effective_count": 1,
            },
            "steps": [
                {"id": "rollback-step", "group_id": "rollback-group", "index": 0, "scheduled_at": base},
                {
                    "id": "pending-step",
                    "group_id": "rollback-group",
                    "index": 1,
                    "scheduled_at": "2026-10-23T10:01:00+08:00",
                },
            ],
        },
    )
    native_store_call(
        database,
        "intent_insert",
        {
            "execution_id": "rollback-intent",
            "account_id": 1,
            "kind": "rebalance",
            "trigger_source": "scheduler",
            "channel": "ctp",
            "algorithm": "SINGLE-MAKER",
            "payload": {"supplement_step_id": "rollback-step"},
            "created_at": base,
            "now": base,
            "calendar_status_by_channel": {"ctp": "available_open"},
        },
    )
    with closing(oracle_connect(database)) as connection, connection:
        connection.execute(
            "INSERT INTO account_connection_state(account_id,config_key,instance_id,sequence,status,manually_disconnected) "
            "VALUES(1,?,'active-worker',4,'ok',0)",
            (connection_config_key(account.trade_channel, account.account_config),),
        )
        connection.executescript(
            "CREATE TRIGGER reject_sync_update BEFORE INSERT ON accountruntimesync "
            "BEGIN SELECT RAISE(ABORT,'late runtime failure'); END;"
        )
    tables = (
        "account",
        "account_settings",
        "portfolioaccount",
        "accountruntimesync",
        "account_connection_state",
        "supplement_group",
        "supplement_step",
        "execution_intent",
        "notification_event",
    )

    def snapshot():
        with closing(oracle_connect(database)) as connection, connection:
            return {table: connection.execute(f'SELECT * FROM "{table}" ORDER BY rowid').fetchall() for table in tables}

    before = snapshot()
    response = client.patch(
        "/account/1",
        json={
            "name": "failed",
            "portfolio_id": -1,
            "is_started": False,
            "account_config": {"password": "replacement"},
        },
    )
    assert response.status_code == 500, response.text
    assert "late runtime failure" in response.json()["detail"]
    assert snapshot() == before


@pytest.mark.parametrize("reject_delete", [False, True])
def test_native_delete_cleans_owned_state_atomically(native_database, reject_delete) -> None:
    for ident in (1, 2):
        _seed_account(native_database, name=f"account-{ident}", portfolio_id=None, is_started=False)
    with closing(oracle_connect(native_database)) as connection, connection:
        for ident in (1, 2):
            connection.execute(
                "INSERT INTO account_notification_state(account_id,execution_id) VALUES(?,?)", (ident, f"e{ident}")
            )
            connection.execute(
                "INSERT INTO account_connection_state(account_id,config_key,instance_id,sequence,status,manually_disconnected) VALUES(?,'key','',0,'unknown',0)",
                (ident,),
            )
            connection.execute(
                "INSERT INTO accountruntimesyncattempt(account_id,revision,succeeded,attempted_at_us) VALUES(?,1,0,1792747800000000)",
                (ident,),
            )
            connection.execute("INSERT INTO order_submission_monitor(account_id,data) VALUES(?,'{}')", (ident,))
            connection.execute(
                "INSERT INTO order_submission(submission_uid,account_id,occurred_at_us,revision,data) VALUES(?,?,1000,1,'{}')",
                (f"o{ident}", ident),
            )
            connection.execute(
                "INSERT INTO order_submission_warning(event_uid,account_id,occurred_at_us,data) VALUES(?,?,1000,'{}')",
                (f"w{ident}", ident),
            )
            connection.execute(
                "INSERT INTO account_control_event(account_id,control_date,execution_id,seq,channel,operation,metadata,decision,counted,outcome,event_uid,created_at_us,occurred_at_us) VALUES(?,'day',?,1,'ctp','submit','{}','allow',1,'ok',?,1792747800000000,1000)",
                (ident, f"e{ident}", f"c{ident}"),
            )
            connection.execute(
                "INSERT INTO account_control_counter_delta(account_id,execution_id,control_date,bucket_type,bucket_start,scope_type,operation,delta_count,delta_uid) VALUES(?,?,'day','day','day','account','submit',1,?)",
                (ident, f"e{ident}", f"d{ident}"),
            )
            connection.execute(
                "INSERT INTO schedule_skip(account_id,channel,triggered_at_us,calendar_id,calendar_day,calendar_label,reason_code) VALUES(?,'ctp',1792747800000000,'test','day','test','test')",
                (ident,),
            )
            connection.execute(
                "INSERT INTO supplement_group(id,account_id,fingerprint,base_scheduled_at_us,expires_at_us,configured_count,effective_count,status) VALUES(?,?,'key',1792747800000000,1792751400000000,1,1,'active')",
                (f"g{ident}", ident),
            )
            connection.execute(
                "INSERT INTO supplement_step(id,group_id,\"index\",scheduled_at_us,status) VALUES(?,?,0,1792747800000000,'pending')",
                (f"s{ident}", f"g{ident}"),
            )
            connection.execute(
                "INSERT INTO notification_event(id,account_id,created_at_us,event_type,context,status) VALUES(?,?,1792747800000000,'execution.finished',?,'pending')",
                (f"n{ident}", ident, '{"sentinel": ' + str(ident) + "}"),
            )
            connection.execute(
                "INSERT INTO execution_intent(execution_id,account_id,kind,trigger_source,status,payload,created_at_us) VALUES(?,?,'REBALANCE','manual','QUEUED','{}',1792747800000000)",
                (f"e{ident}", ident),
            )
            connection.execute(
                "INSERT INTO executerecord(account_id,execution_id,is_success,created_at_us,facts_complete,audit_evidence,termination_evidence,result_input_kind,termination_kind,termination_cancel_ids_kind) VALUES(?,?,1,1792747800000000,0,'{}','{}','absent','absent','absent')",
                (ident, f"e{ident}"),
            )
            connection.execute(
                "INSERT INTO account_asset_snapshot(account_id,source,created_at_us) VALUES(?,'manual',1792747800000000)",
                (ident,),
            )
            connection.execute(
                "INSERT INTO account_control_session(instance_id,account_id,execution_id,context_kind,source,timezone,started_at_us,status) VALUES(?,?,?,'unknown','unknown','Asia/Shanghai',1000,'active')",
                (f"i{ident}", ident, f"e{ident}"),
            )
            connection.execute(
                "INSERT INTO execution_event(account_id,execution_id,channel,algorithm,schema_version,event_uid,event_type,status,reason_family,reason_code,ts_local_created_us,ts_persisted_us,seq,details) VALUES(?,?,'ctp','SINGLE-MAKER',1,?,'ORDER_SUBMITTED','INFO','SYSTEM','TEST',1792747800000000,1792747800000000,0,'{}')",
                (ident, f"e{ident}", f"event{ident}"),
            )
            connection.execute(
                "INSERT INTO execution_artifact(execution_id,artifact_type,schema_version,content,created_at_us) VALUES(?,'TARGET_SNAPSHOT',1,?,1792747800000000)",
                (f"e{ident}", '{"sentinel": ' + str(ident) + "}"),
            )
    expected = {
        "account": ("id,name", [(2, "account-2")]),
        "account_settings": ("account_id", [(2,)]),
        "portfolioaccount": ("account_id", [(2,)]),
        "account_notification_state": ("account_id", [(2,)]),
        "account_connection_state": ("account_id", [(2,)]),
        "account_asset_snapshot": ("account_id,source", [(2, "manual")]),
        "executerecord": ("account_id,execution_id", [(2, "e2")]),
        "supplement_group": ("id,account_id", [("g2", 2)]),
        "supplement_step": ("id,group_id", [("s2", "g2")]),
        "accountruntimesync": ("account_id,revision", [(2, 1)]),
        "accountruntimesyncattempt": ("account_id,revision", [(2, 1)]),
        "execution_intent": ("account_id,execution_id", [(2, "e2")]),
        "notification_event": ("account_id,id,context", [(2, "n2", '{"sentinel": 2}')]),
        "account_control_session": ("account_id,instance_id", [(2, "i2")]),
        "account_control_event": ("account_id,event_uid", [(2, "c2")]),
        "account_control_counter_delta": ("account_id,delta_uid", [(2, "d2")]),
        "order_submission": ("account_id,submission_uid", [(2, "o2")]),
        "order_submission_monitor": ("account_id", [(2,)]),
        "order_submission_warning": ("account_id,event_uid", [(2, "w2")]),
        "schedule_skip": ("account_id", [(2,)]),
        "execution_event": ("account_id,event_uid", [(2, "event2")]),
        "execution_artifact": ("execution_id,artifact_type,content", [("e2", "TARGET_SNAPSHOT", '{"sentinel": 2}')]),
    }
    with closing(oracle_connect(native_database)) as connection, connection:
        before = {table: connection.execute(f'SELECT * FROM "{table}" ORDER BY rowid').fetchall() for table in expected}
        if reject_delete:
            connection.execute(
                "CREATE TRIGGER reject_account_delete AFTER DELETE ON account "
                "BEGIN SELECT RAISE(ABORT,'delete rejected'); END"
            )
    if reject_delete:
        with pytest.raises(_core.NativeError, match="delete rejected"):
            native_store_call(native_database, "account_delete", {"account_id": 1})
    else:
        native_store_call(native_database, "account_delete", {"account_id": 1})
    with closing(oracle_connect(native_database)) as connection, connection:
        for table, (columns, rows) in expected.items():
            if reject_delete:
                assert connection.execute(f'SELECT * FROM "{table}" ORDER BY rowid').fetchall() == before[table], table
            else:
                assert connection.execute(f'SELECT {columns} FROM "{table}" ORDER BY 1').fetchall() == rows, table
        assert connection.execute("PRAGMA foreign_key_check").fetchall() == []


def test_update_rejects_stale_credential_merge(account_client, monkeypatch) -> None:
    client, database = account_client
    source = _seed_account(database)
    operation = account_crud_routes.native_operation

    async def concurrent_update(name, request):
        if name == "account_update":
            native_store_call(
                database,
                "account_update",
                {
                    "account_id": 1,
                    "patch": {"account_config": source.account_config | {"password": "concurrent-secret"}},
                    "now": "2026-10-23T09:00:01",
                },
            )
        return await operation(name, request)

    monkeypatch.setattr(account_crud_routes, "native_operation", concurrent_update)
    response = client.patch("/account/1", json={"account_config": {"td_front": "tcp://new:1"}})
    assert response.status_code == 409, response.text
    saved = _load_account(database)
    assert saved.account_config["password"] == "concurrent-secret"
    assert saved.account_config["td_front"] == "tcp://td:1"
    assert saved.runtime_sync.revision == 2


def test_copy_rejects_concurrently_changed_source_configuration(account_client, monkeypatch) -> None:
    client, database = account_client
    _seed_account(database, is_started=False)
    operation = account_crud_routes.native_operation

    async def concurrent_update(name, request):
        if name == "account_copy":
            native_store_call(
                database,
                "account_update",
                {
                    "account_id": 1,
                    "patch": {
                        "trade_channel": "gm",
                        "account_config": {
                            "connection_mode": "service",
                            "account_id": "gm-account",
                            "token": "new-secret",
                            "serv_addr": "127.0.0.1:7001",
                        },
                    },
                    "now": "2026-10-23T09:00:01",
                },
            )
        return await operation(name, request)

    monkeypatch.setattr(account_crud_routes, "native_operation", concurrent_update)
    response = client.post("/account/1/copy", json={"name": "新账户"})
    assert response.status_code == 409, response.text
    assert len(client.get("/account/").json()["data"]) == 1
    assert _load_account(database).account_config["token"] == "new-secret"


def test_copy_normalizes_legacy_blank_notification_without_changing_source(account_client) -> None:
    client, database = account_client
    _seed_account(database, is_started=False, execution_notification_code="  ")
    response = client.post("/account/1/copy", json={"name": "新账户"})
    assert response.status_code == 201, response.text
    assert _load_account(database, response.json()["id"]).execution_notification_code is None
    assert _load_account(database).execution_notification_code == "  "


@pytest.mark.parametrize("creating", [True, False])
def test_non_gm_account_rejects_special_sessions_without_mutation(account_client, creating):
    client, database = account_client
    account_id = _seed_account(database).id
    patch = {"channel_options": {"gm": {"opening_cancelable": {"enabled": True, "time": "09:15"}}}}
    response = (
        client.post("/account/", json={**_account_payload(), **patch})
        if creating
        else client.patch(f"/account/{account_id}", json=patch)
    )
    assert response.status_code == 422
    assert "仅适用于股票" in response.json()["detail"]
    assert native_store_call(database, "account_get", {"account_id": account_id})["channel_options"] == {}


@pytest.mark.parametrize("creating", [True, False])
def test_product_algorithm_routes_persist_normalized_profiles_and_copy(account_client, creating):
    client, database = account_client
    _seed_account(database, is_started=False)
    profile = {
        "algorithm": {"method": "TWAP", "params": {"slices": 3}},
        "algorithm_schedule": [
            {"start": "21:00", "end": "02:30", "algorithm": {"method": "TWAP", "params": {"slices": 8}}}
        ],
    }
    patch = {"product_algorithms": {" AG ": profile}}
    response = (
        client.post("/account/", json=_account_payload() | patch | {"is_started": False})
        if creating
        else client.patch("/account/1", json=patch)
    )
    assert response.status_code == (201 if creating else 200), response.text
    account_id = response.json()["id"]
    stored = native_store_call(database, "account_get", {"account_id": account_id})
    assert stored["product_algorithms"] == {"SHFE.ag": profile}
    assert client.patch(f"/account/{account_id}", json={"remark": "keep"}).json()["product_algorithms"] == {
        "SHFE.ag": profile
    }
    rejected = client.patch(f"/account/{account_id}", json={"product_algorithms": {"ag": profile, "SHFE.ag": profile}})
    assert rejected.status_code == 422
    assert native_store_call(database, "account_get", {"account_id": account_id})["product_algorithms"] == {
        "SHFE.ag": profile
    }
    copied = client.post(f"/account/{account_id}/copy", json={"name": "品种配置副本"})
    assert copied.status_code == 201, copied.text
    assert copied.json()["product_algorithms"] == {"SHFE.ag": profile}
    assert client.patch(f"/account/{account_id}", json={"product_algorithms": {}}).json()["product_algorithms"] == {}
