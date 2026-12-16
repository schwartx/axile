"""交易渠道可用性查询路由."""

from typing import Annotated, Any

from fastapi import APIRouter, HTTPException, Query, Request, Response

from axile.channels import (
    get_channel,
    list_channels,
)
from axile.channels.algorithm_scopes import normalize_algorithm_scopes
from axile.common.serialization import to_payload
from axile.executor.connection_progress import connection_plan
from axile.server.channel_capabilities import install_extra, missing_packages
from axile.server.compression import preferred_encoding

router = APIRouter(prefix="/capabilities", tags=["capabilities"])


@router.get("/channels/{channel}/algorithm-scope", response_model=None)
def validate_algorithm_scope(channel: str, code: Annotated[str, Query(min_length=1, max_length=80)]) -> dict[str, str]:
    """使用与账户保存相同的渠道规则校验并规范化品种代码。"""
    try:
        plugin = get_channel(channel)
    except KeyError as error:
        raise HTTPException(status_code=404, detail="交易渠道不存在") from error
    try:
        normalized = normalize_algorithm_scopes(plugin, {code: None})
    except ValueError as error:
        raise HTTPException(status_code=422, detail=str(error)) from error
    return {"code": next(iter(normalized))}


@router.get("/futures-close-presets")
def futures_close_presets(request: Request) -> Response:
    """CTP 和 TQ 共用同一份构建时压缩的品种预设。"""
    from axile.server._native import _simulation

    headers = {"Vary": "Accept-Encoding"}
    if preferred_encoding(request.headers.get("accept-encoding", "")) == b"zstd":
        headers["Content-Encoding"] = "zstd"
        body = _simulation.FUTURES_PRESETS_ZSTD
    else:
        body = _simulation.FUTURES_PRESETS
    return Response(body, media_type="application/json", headers=headers)


@router.get("/channels", response_model=None)
def list_channel_capabilities(compact: bool = False) -> list[dict[str, Any]]:
    """
    返回各交易渠道的依赖可用性.

    Returns
    -------
    list[dict[str, Any]]
        按注册表稳定顺序返回当前进程发现的全部渠道。

    Notes
    -----
    仅探测本机是否安装了对应依赖（``importlib.util.find_spec``），不判断平台支持；
    渠道名称、图标、账户表单与默认参数均由插件描述对象下发，前端按结构化数据渲染。
    """
    result = []
    for plugin in list_channels():
        descriptor = plugin.descriptor
        public = to_payload(
            descriptor,
            mode="json",
            exclude={"futures_close": {"presets"}} if compact and descriptor.channel in ("ctp", "tq") else None,
            include={
                "realtime_equity",
                "equity_help",
                "futures_close",
                "algorithm_scope",
                "channel",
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
                "calendar",
                "schedule",
                "portfolio",
                "simulation_account",
                "connection_steps",
                "connection_validation",
            },
        )
        if descriptor.connection_validation is not None:
            public["connection_validation"]["steps"] = [
                to_payload(step, mode="json") for step in connection_plan(descriptor.channel, "validation")
            ]
        missing = missing_packages(descriptor.channel)
        public.update(available=not missing, missing_packages=missing, install_extra=install_extra(descriptor.channel))
        public["supports_trading"] = plugin.create_executor is not None
        public["signal_quotes"] = plugin.signal_quotes is not None
        public["signal_parameters"] = plugin.signal_parameters is not None
        public["history_repair"] = [
            kind
            for kind, provider in (
                ("quotes", plugin.history_prices),
                ("trades", plugin.history_trades),
                ("income", plugin.history_income),
            )
            if provider is not None
        ]
        public["independent_market_data"] = not missing and plugin.configure_market_data is not None
        result.append(public)
    return result
