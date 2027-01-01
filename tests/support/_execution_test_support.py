"""在隔离库创建账户、补发组和受理记录。"""

from contextlib import contextmanager
from datetime import datetime, timedelta
from uuid import uuid4

from axile.shared._native import _trading
from tests.conftest import native_store_call


def create_account(path, *, broker_type="ctp", **overrides):
    account = {
        "name": f"{broker_type}-sim",
        "market": "cn_futures",
        "broker_type": broker_type,
        "brokerage": broker_type,
        "is_started": True,
        "account_config": {},
        "broker_options": {},
        "account_control_preset": "default",
        "cron_expr": "",
        "weight_precision": 0.01,
        "algorithm": {},
        "execution_timeout": 180,
        "futures_close_policy": {},
        "backtest_weight_type": "cs",
        "backtest_fee_rate": 0.0,
        **overrides,
    }
    result = native_store_call(path, "account_create", {"account": account, "now": "2026-10-23T10:00:00+08:00"})
    assert isinstance(result, dict)
    return result["account"]


@contextmanager
def account_reports(path):
    """退出前写完所有成交，异常时也要释放记账线程。"""
    ledger = _trading.StandaloneReports()
    close = _trading.start_account_storage(ledger, path, 1)
    try:
        yield ledger
    finally:
        close()


def push_quotes(config, symbols, emit):
    from axile.brokers.local import quotes as source

    for row in source.read_custom_quotes(config["code"], symbols).values():
        emit(row)
    return lambda: None


def install_quotes(monkeypatch, quotes):
    """让订阅和柜台撮合查询使用同一套行情。"""
    from axile.brokers.local import quotes as source

    monkeypatch.setattr(source, "read_custom_quotes", quotes)
    monkeypatch.setattr(source, "subscribe_quotes", push_quotes)


def signal_account(path, *, opening=None, **overrides):
    if opening is None:
        opening = dict(total_asset=10000, available_cash=10000, currency="CNY", positions=[])
    create_account(
        path,
        broker_type="rebalance_signal",
        account_config=dict(quote_source=dict(kind="custom", code="test"), manual_assets=opening),
        algorithm=overrides.pop("algorithm", {"method": "SINGLE-MAKER", "params": {}}),
        **overrides,
    )


def stock_account(path, volume=200, available=100):
    """带可卖数量和证券静态资料的本地模拟账户。"""
    from tests.support._business_facts_test_support import sql

    create_portfolio(path, "cn_stock", "")
    sql(
        path,
        "CREATE TABLE security_catalog AS SELECT '600000.SH' symbol, '浦发银行' sec_name, "
        "1 sec_type1, 1 board, 0.01 price_tick, 1 trade_n",
    )
    shares = dict(symbol="600000.SH", direction="多头", volume=volume, available_volume=available, market_value=None)
    opening = dict(total_asset=10000, available_cash=10000 - 10 * volume, currency="CNY", positions=[shares])
    signal_account(path, portfolio_id=1, market="cn_stock", opening=opening)


def create_portfolio(path, market, code):
    from tests.support._business_facts_test_support import sql

    sql(
        path,
        "INSERT INTO portfolio (id,name,market,custom_calc_py_code,created_at_us,updated_at_us) VALUES (1,?,?,?,?,?)",
        ("test", market, code, 0, 0),
    )


def scheduled_account(path):
    create_portfolio(path, "cn_futures", "def calculate_portfolio(context): return {}")
    create_account(path, portfolio_id=1, cron_expr="*/15 * * * *", supplement={"count": 1, "interval_minutes": 1})


def seed_group(path, base):
    """固定 scheduled_account 的历史指纹，验证 Rust 仍能接受已有排程。"""
    group = {
        "id": "group",
        "fingerprint": "37ed27a0b099843cecfa8dade610ad8eca3c7e4c06bcffb90728e0b0290ee9b9",
        "base_scheduled_at": base.isoformat(),
        "expires_at": (base + timedelta(minutes=15)).isoformat(),
        "configured_count": 1,
        "effective_count": 0,
    }
    step = {"id": "first", "group_id": group["id"], "index": 0, "scheduled_at": base.isoformat()}
    result = native_store_call(path, "supplement_create_group", {"account_id": 1, "group": group, "steps": [step]})
    assert isinstance(result, dict)
    return result["steps"][0]["id"]


def seed_execution(path, execution_id, now, *, supplement=False):
    account = native_store_call(path, "account_get", {"account_id": 1})
    identity = dict(account_id=1, broker_type=account["broker_type"], instance_id=uuid4().hex)
    assert native_store_call(path, "connection_begin", {**identity, "account_config": account["account_config"]})
    step_id = seed_group(path, datetime.fromisoformat(now)) if supplement else None
    request = {
        **identity,
        "execution_id": execution_id,
        "kind": "rebalance",
        "trigger_source": "supplement" if step_id else "manual",
        "algorithm": "SINGLE-MAKER",
        "supplement_step_id": step_id,
        "created_at": now,
        "now": now,
        "market_open": True,
    }
    native_store_call(path, "execution_accepted", request)
    if supplement:
        assert native_store_call(path, "execution_started", {**request, "started_at": now})
    return request
