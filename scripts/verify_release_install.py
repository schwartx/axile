"""在隔离环境核验实际安装的发行包、原生迁移和内嵌页面。"""

from __future__ import annotations

import asyncio
import json
import os
import pickle
import re
import sys
import tempfile
import tomllib
from importlib.metadata import distribution, version
from pathlib import Path, PurePath


def runtime_config(runtime: PurePath) -> str:
    """使用 TOML 兼容的转义保留 Windows 路径。"""
    database_uri = f"sqlite+aiosqlite:///{(runtime / 'axile.db').as_posix()}"
    return f'sqlalchemy_database_uri = {json.dumps(database_uri)}\nenvironment = "local"\n'


async def verify_server(runtime: Path, static: Path) -> None:
    """从当前解释器启动已安装的 CLI，核验内核就绪和实际返回的页面资源。"""
    import httpx

    process = await asyncio.create_subprocess_exec(
        sys.executable,
        "-I",
        "-u",
        "-m",
        "axile.main.main",
        "--port",
        "0",
        cwd=runtime,
        stdout=asyncio.subprocess.PIPE,
    )
    try:
        async with asyncio.timeout(20):
            while line := await process.stdout.readline():
                address = re.search(rb"http://127[.]0[.]0[.]1:[0-9]+", line)
                if address:
                    break
            else:
                raise RuntimeError("CLI 未启动本机 HTTP 服务")
            async with httpx.AsyncClient(base_url=address[0].decode(), trust_env=False) as client:
                assert (await client.get("/api/v1/utils/health-check/")).json() is True
                response = await client.get("/")
                assert response.status_code == 200 and response.content == (static / "index.html").read_bytes()
                resources = re.findall(r'(?:src|href)="(/[^"#]+)"', response.text)
                assert resources, "页面未引用内嵌资源"
                for resource in [*resources, "/editor-sw.js"]:
                    url = httpx.URL(resource)
                    fetched = await client.get(url.path)
                    assert fetched.status_code == 200, resource
                    assert fetched.content == (static / url.path.lstrip("/")).read_bytes(), resource
                    if resource == "/editor-sw.js":
                        assert "javascript" in fetched.headers["content-type"]
    finally:
        if process.returncode is None:
            process.terminate()
        try:
            await asyncio.wait_for(process.wait(), 5)
        except TimeoutError:
            process.kill()
            await process.wait()
            raise


def main() -> None:
    """断言 wheel 内容和运行能力与构建源码一致。"""
    import axile
    from axile.shared._native import _core, _trading

    repository = Path(__file__).resolve().parents[1]
    expected = tomllib.loads((repository / "pyproject.toml").read_text(encoding="utf-8"))["project"]["version"]
    package = Path(axile.__file__).resolve().parent
    assert not package.is_relative_to(repository), f"必须从隔离环境导入 wheel: {package}"
    assert version("axile") == expected
    assert not hasattr(_trading, "AccountLedger")
    assert not hasattr(_core, "AccountRuntime")
    assert callable(_core.AccountWorker.start)
    assert callable(_core.StrategyAccount.size_weights)
    assert callable(_core.broker_manifests)
    assert _trading.InstrumentRules(tick=0.1, quantity_step=0.005).quantity_step == 0.005
    reports = _trading.StandaloneReports()
    assets = _trading.AccountAssets(
        total_asset=1000,
        available_cash=900,
        market_value=None,
        currency="USD",
        update_time="1970-01-01T00:00:00Z",
        source="live",
    )
    assert reports.on_assets(assets, None, trading_day="day")
    order = _trading.Order("1", "A", "BUY", "LIMIT", 2, 100, status="已撤销", filled_volume=1, avg_price=100)
    reports.accept_submission("A", None, order)
    assert reports.order(("A", "1")) == order
    trade = _trading.Trade(
        "1", "A", "1", trade_volume=1, trade_price=100, exchange_id="EX", direction="BUY", offset="OPEN"
    )
    assert reports.on_trade(trade, unit=10)
    # 执行结果会跨进程传给通知和 API，必须能恢复嵌套的原生只读快照。
    snapshot = reports.read_assets(None, None)
    restored, fill = pickle.loads(pickle.dumps((snapshot, trade)))
    assert isinstance(restored, _trading.AccountAssets) and isinstance(restored.positions[0], _trading.Position)
    assert restored.positions[0].volume == 1 and fill == trade
    quotes = _trading.AccountQuotes()
    quotes.update(
        _trading.PriceData(
            symbol="A",
            last_price=102,
            mark_price=96,
            timestamp=1,
            update_time="",
            trading_day="day",
            received_at=0.001,
            bids=[],
            asks=[],
            volume=0,
        )
    )
    wallet = _trading.StandaloneReports()
    wallet.prepare_execution("run")
    funds = (1000, 900, ("1970-01-01T00:00:00Z", 0), None, None)
    detail = (("A", False, -2, 100, "USDC"), 0, None, -200)
    indices = {
        asset: (asset, rate, None, None, None, "fixture", "", None) for asset, rate in (("USDT", 1), ("USDC", 1.25))
    }
    rates = ({}, "USDT", indices, {"USDT": 1, "USDC": 1.25}, None, {"USDC"})
    assert wallet.wallet_snapshot(rates, funds, [detail], wallet.revision, ("run", False))
    assert wallet.execution_position("A", "run").net == -2
    assert quotes["A"].mark_price == 96 and quotes["A"].last_price == 102
    assert not hasattr(_trading, "Risk")
    assert _trading.Quota.standalone("sim").dispatch("query_account", lambda: True)
    assert not hasattr(_trading, "Executor")
    assert callable(_trading.settle_follow) and callable(_trading.mark_contracts)
    assert callable(_core.ExecutionReplayWriter.append_bytes)
    assert callable(_core.transfer_data)
    assert _core.TRANSFER_PACKAGE_VERSION == 1
    assert _core.PUBLIC_HEAD == "0061"
    assert _core.ANALYSIS_FACT_SCHEMA == 42
    assert _core.EXECUTION_REPLAY_SCHEMA == 2
    assert callable(_core.catalog_products) and callable(_core.tq_to_axile)
    assert callable(_core.AccountSupervisor) and callable(_core.Server)
    assert callable(_core.execution_replay_rebuild)
    assert callable(_core.ReplayIndex)
    assert callable(_trading.ReplayCapture) and callable(reports.bind_replay)
    static = package / "main" / "_static"
    assert (static / "index.html").is_file()
    assert list(static.rglob("axile_replay_heat_bg-*.wasm")), "wheel 缺少回放 WASM"
    (decoder,) = static.rglob("axile_trace_decoder_bg-*.wasm")
    assert decoder.read_bytes()[:4] == b"\0asm", "wheel 缺少独立的 Trace WASM"
    build, debug = _core.trace_build()
    assert not debug, "正式发行必须使用非 Debug 核心"
    maps = Path(sys.prefix) / "share" / "axile" / "trace"
    assets = [p for p in distribution("axile").files or () if p.parts[-4:-1] == ("share", "axile", "trace")]
    builds = sorted(p.stem for p in assets)
    assert build in builds and len(builds) == len(set(builds))
    for asset in assets:
        assert re.fullmatch(r"[a-f0-9]{32}\.json", asset.name)
        manifest = json.loads((maps / asset.name).read_bytes())
        assert manifest["version"] == 1 and manifest["build"] == asset.stem and manifest["sites"]
        for site in manifest["sites"].values():
            if site.get("python_exception") is True:
                # 回溯分片仅记录异常编号、序号、总数和内容的类型，不含源码位置和规则。
                assert site == {"types": "3336", "python_exception": True}
            else:
                assert set(site) <= {"types", "rules"}
    from axile.trace import _module

    for script in package.rglob("*.py"):
        if re.search(rb"^\s*# @trace \$", script.read_bytes(), re.M):
            assert f"{_module(str(script)):032x}" in builds, f"生产映射与 {script.name} 不匹配"
    print(json.dumps({"axile": expected, "revision": os.getenv("GITHUB_SHA"), "trace_builds": builds}))
    assert not list(package.rglob("*.trace.json")) and not list(package.rglob("trace-business.json"))
    assert (static / "editor-sw.js").is_file(), "wheel 缺少离线编辑器入口"

    with tempfile.TemporaryDirectory(prefix="axile-release-verify-") as directory:
        runtime = Path(directory)
        database = str(runtime / "axile.db")
        config = runtime / "config.toml"
        config.write_text(runtime_config(runtime), encoding="utf-8")
        os.environ["AXILE_CONFIG_TOML"] = str(config)
        _core.migration_upgrade(database, "{}")
        assert _core.migration_current(database, "{}")["public"] == "0061"
        _core.migration_downgrade(database, '{"public":"0033"}')
        _core.migration_upgrade(database, "{}")
        assert _core.migration_current(database, "{}")["public"] == "0061"

        _core.close_database(database)
        asyncio.run(verify_server(runtime, static))
    print(f"Verified axile=={expected} at {package}, native schemas, migrations, UI, WASM and Trace {build}")


if __name__ == "__main__":
    main()
