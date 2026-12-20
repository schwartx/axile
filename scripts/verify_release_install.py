"""在隔离环境核验实际安装的发行包、原生迁移和内嵌页面。"""

from __future__ import annotations

import json
import os
import pickle
import re
import tempfile
import tomllib
from importlib.metadata import version
from pathlib import Path, PurePath


def runtime_config(runtime: PurePath) -> str:
    """使用 TOML 兼容的转义保留 Windows 路径。"""
    database_uri = f"sqlite+aiosqlite:///{(runtime / 'axile.db').as_posix()}"
    return (
        f"sqlalchemy_database_uri = {json.dumps(database_uri)}\n"
        f"app_log_dir = {json.dumps(str(runtime / 'logs'))}\n"
        'environment = "local"\n'
    )


def main() -> None:
    """断言 wheel 内容和运行能力与构建源码一致。"""
    import axile
    from axile.server._native import _core, _trading

    repository = Path(__file__).resolve().parents[1]
    expected = tomllib.loads((repository / "pyproject.toml").read_text(encoding="utf-8"))["project"]["version"]
    package = Path(axile.__file__).resolve().parent
    assert not package.is_relative_to(repository), f"必须从隔离环境导入 wheel: {package}"
    assert version("axile") == expected
    ledger = _trading.AccountLedger()
    assets = _trading.AccountAssets(
        total_asset=1000,
        available_cash=900,
        market_value=None,
        currency="USD",
        update_time="1970-01-01T00:00:00Z",
        source="live",
    )
    assert ledger.install_assets(assets, "day", (None, None), None, (None, 0))
    assert ledger.submit(("A", "1"), 2)
    order = _trading.Order("1", "A", "BUY", "LIMIT", 2, 100, status="已撤销", filled_volume=1, avg_price=100)
    assert ledger.report(order, None, False, "")[0]
    trade = _trading.Trade(
        "1", "A", "1", trade_volume=1, trade_price=100, exchange_id="EX", direction="BUY", offset="OPEN"
    )
    assert ledger.record_trade(trade, (10, False, False), None)[0]
    assert ledger.position_quantities("A").net == 1
    # 执行结果会跨进程传给通知和 API，必须能恢复嵌套的原生只读快照。
    snapshot = ledger.read_assets(None, None)
    restored, fill = pickle.loads(pickle.dumps((snapshot, trade)))
    assert isinstance(restored, _trading.AccountAssets) and isinstance(restored.positions[0], _trading.Position)
    assert restored.positions[0].volume == 1 and fill == trade
    quote = (10, (102, 1, None), False, True, True)
    assert ledger.estimate_ctp(ledger.revision, "day", 1, {"A": quote})[0][0] == 1020
    wallet = _trading.AccountLedger()
    funds = (1000, 900, ("", 0), "", None)
    detail = (("A", False, -2, 100, "USDC"), 0, None, -200, "{}")
    indices = {
        asset: (asset, rate, None, None, None, "fixture", "", None) for asset, rate in (("USDT", 1), ("USDC", 1.25))
    }
    rates = ({}, "USDT", indices, {"USDT": 1, "USDC": 1.25}, None, {"USDC"})
    assert wallet.wallet_snapshot(rates, funds, [detail], wallet.revision, ("run", False))
    assert wallet.execution_position("A", "run").net == -2
    wallet.wallet_mark("A", 96, 1, 1, 1)
    assert wallet.estimate_wallet(1, 1)[0][0] == 1010
    risk = _trading.Risk()
    risk.open_control("local", (None, "sim"), "algorithm", _core.AccountControlPolicy(timezone="UTC").flow_input(), 0)
    engine = _trading.Executor(wallet, risk, "run", None, (False, False), 1, [("A", 0.0)], "local")
    commands, _, _, _, _ = engine.advance("run", 0.0, 0)
    assert commands[0].kind == "plan" and commands[0].planning_inputs(False)[0][0] == "A"
    assert callable(_trading.settle_follow) and callable(_trading.mark_contracts)
    assert callable(_core.ExecutionReplayWriter.append_bytes)
    assert callable(_core.transfer_data)
    assert _core.TRANSFER_PACKAGE_VERSION == 1
    assert _core.PUBLIC_HEAD == "0052"
    assert _core.ANALYSIS_FACT_SCHEMA == 42
    assert _core.EXECUTION_REPLAY_SCHEMA == 2
    assert callable(_core.instrument_specs_load)
    assert callable(_core.instrument_specs_save)
    assert callable(_core.execution_replay_rebuild)
    assert callable(_core.ReplayIndex)
    assert callable(_trading.ReplayCapture) and callable(_trading.AccountLedger.bind_replay)
    static = package / "server" / "_static"
    assert (static / "index.html").is_file()
    assert list(static.rglob("*.wasm")), "wheel 缺少回放 WASM"
    assert (static / "editor-sw.js").is_file(), "wheel 缺少离线编辑器入口"

    with tempfile.TemporaryDirectory(prefix="axile-release-verify-") as directory:
        runtime = Path(directory)
        database = str(runtime / "axile.db")
        config = runtime / "config.toml"
        config.write_text(runtime_config(runtime), encoding="utf-8")
        os.environ["AXILE_CONFIG_TOML"] = str(config)
        _core.migration_upgrade(database, "{}")
        assert _core.migration_current(database, "{}")["public"] == "0052"
        _core.migration_downgrade(database, '{"public":"0033"}')
        _core.migration_upgrade(database, "{}")
        assert _core.migration_current(database, "{}")["public"] == "0052"

        from fastapi.testclient import TestClient

        from axile.server.app import _app

        with TestClient(_app, raise_server_exceptions=True) as client:
            response = client.get("/")
            assert response.status_code == 200
            resources = re.findall(r'(?:src|href)="(/[^"#]+)"', response.text)
            assert resources, "页面未引用内嵌资源"
            for resource in resources:
                assert client.get(resource).status_code == 200, resource
            worker = client.get("/editor-sw.js")
            assert worker.status_code == 200
            assert "javascript" in worker.headers["content-type"]
        _core.close_database(database)
    print(f"Verified axile=={expected}: {package}; native schemas, migrations, UI and WASM")


if __name__ == "__main__":
    main()
