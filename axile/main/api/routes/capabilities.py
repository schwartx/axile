"""交易接口可用性查询路由."""

from typing import Annotated, Any

from fastapi import APIRouter, HTTPException, Query, Request, Response

from axile.brokers import (
    get_broker_plugin,
    list_brokers,
)
from axile.brokers.algorithm_scopes import normalize_algorithm_scope
from axile.brokers.connection_progress import connection_plan
from axile.main.broker_capabilities import install_extra, missing_packages
from axile.main.compression import preferred_encoding
from axile.shared._native import _trading
from axile.shared.china_stock import STOCK_SPECIAL_WINDOWS
from axile.shared.market import CN_STOCK
from axile.shared.serialization import to_payload

router = APIRouter(prefix="/capabilities", tags=["capabilities"])


@router.get("/brokers/{broker_type}/algorithm-scope", response_model=None)
def validate_algorithm_scope(
    broker_type: str, code: Annotated[str, Query(min_length=1, max_length=80)]
) -> dict[str, str]:
    """使用与账户保存相同的交易接口规则校验并规范化品种代码。"""
    try:
        plugin = get_broker_plugin(broker_type)
    except KeyError as error:
        raise HTTPException(status_code=404, detail="交易接口不存在") from error
    try:
        normalized = normalize_algorithm_scope(plugin, code)
    except ValueError as error:
        raise HTTPException(status_code=422, detail=str(error)) from error
    return {"code": normalized}


@router.get("/futures-close-presets")
def futures_close_presets(request: Request) -> Response:
    """CTP 和 TQ 共用同一份构建时压缩的品种预设。"""
    headers = {"Vary": "Accept-Encoding"}
    compressed = preferred_encoding(request.headers.get("accept-encoding", "")) == b"zstd"
    if compressed:
        headers["Content-Encoding"] = "zstd"
    return Response(_trading.futures_close_presets(compressed), media_type="application/json", headers=headers)


@router.get("/brokers", response_model=None)
def list_broker_capabilities() -> list[dict[str, Any]]:
    """
    返回各交易接口的依赖可用性.

    Returns
    -------
    list[dict[str, Any]]
        按注册表稳定顺序返回当前进程发现的全部交易接口。

    Notes
    -----
    仅探测本机是否安装了对应依赖（``importlib.util.find_spec``），不判断平台支持；
    交易接口名称、图标、账户表单与默认参数均由插件描述对象下发，前端按结构化数据渲染。
    """
    result = []
    for plugin in list_brokers():
        descriptor = plugin.descriptor
        public = to_payload(
            descriptor,
            mode="json",
            include={
                "equity_help",
                "futures_close",
                "algorithm_scope",
                "broker_type",
                "label",
                "description",
                "icon",
                "market",
                "currency",
                "units",
                "ui",
                "replay",
                "defaults",
                "leverage",
                "account_form",
                "portfolio",
                "simulation_account",
                "connection_steps",
                "connection_validation",
            },
        )
        public["realtime_equity"] = descriptor.valuation is not None
        if market := descriptor.market:
            schedule = dict(_trading.MARKET_SCHEDULES[market.schedule])
            if market == CN_STOCK:
                schedule["phases"] = STOCK_SPECIAL_WINDOWS
            public["market"]["schedule"] = schedule
        if descriptor.connection_validation is not None:
            public["connection_validation"]["steps"] = [
                to_payload(step, mode="json") for step in connection_plan(descriptor.broker_type, "validation")
            ]
        missing = missing_packages(descriptor.broker_type)
        public.update(
            available=not missing, missing_packages=missing, install_extra=install_extra(descriptor.broker_type)
        )
        public["supports_trading"] = plugin.trading_broker_factory is not None
        public["signal_quotes"] = plugin.signal_quotes is not None
        public["signal_parameters"] = plugin.signal_parameters is not None
        public["history_repair"] = [
            kind
            for kind, provider in (
                ("quotes", plugin.history_prices),
                ("trades", plugin.history_trades),
                ("income", plugin.income_history_start),
            )
            if provider is not None
        ]
        public["independent_market_data"] = not missing and plugin.configure_market_data is not None
        result.append(public)
    return result
