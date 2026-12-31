"""用户算法模块按需导入、注册及元数据导出。"""

import asyncio
from pathlib import Path
from typing import Any

from axile.algorithms.algorithm_loading import (
    list_native_plugins,
    load_configured_algorithm_directories,
    load_configured_algorithm_modules,
)
from axile.algorithms.core.base import AlgorithmMetadata, list_algorithms_metadata
from axile.main.adapters import AdapterError
from axile.shared.config import is_configured
from axile.trace import bind as bind_trace

trace = bind_trace(__file__)

_load_lock = asyncio.Lock()
_loaded = False


async def ensure_algorithms() -> None:
    """首次读取元数据或校验账户算法时才导入用户模块。"""
    global _loaded
    async with _load_lock:
        if not _loaded and is_configured():
            await asyncio.to_thread(load_configured_algorithm_directories)
            await asyncio.to_thread(load_configured_algorithm_modules)
            _loaded = True


# 内置算法所在包前缀；据此区分内置与用户自定义算法。
_BUILTIN_MODULE_PREFIX = "axile.algorithms.defaults"


def _to_public(meta: AlgorithmMetadata) -> dict[str, Any]:
    """
    将注册表元数据转换为公开字段映射.

    Parameters
    ----------
    meta : AlgorithmMetadata
        注册表内的算法元数据。

    Returns
    -------
    dict[str, Any]
        面向前端的算法元数据。
    """
    module = getattr(meta.func, "__module__", "") or ""
    return {
        "name": meta.name,
        "label": meta.label,
        "description": meta.description,
        "default_params": meta.default_params,
        "params_schema": meta.params_schema,
        "brokers": None if meta.brokers is None else sorted(meta.brokers),
        "slots": None if meta.slots is None else sorted(meta.slots),
        "builtin": module.startswith(_BUILTIN_MODULE_PREFIX),
    }


def list_registered_algorithms() -> list[dict[str, Any]]:
    """
    返回全部已注册算法的元数据.

    Returns
    -------
    list[dict[str, Any]]
        按名称排序的算法元数据列表，含内置与用户自定义算法。

    Notes
    -----
    交易接口与槽位过滤交由前端按当前账户上下文完成；本接口只提供结构化事实。
    """
    by_name = {}
    for meta in list_algorithms_metadata():
        item = _to_public(meta)
        by_name[meta.name] = {
            **item,
            "implementation": "native" if meta.name == "SINGLE-MAKER" else "python",
            "implementations": [{"id": "python", "language": "python", **item}],
        }
    for plugin in list_native_plugins():
        if plugin["kind"] != "algorithm" or plugin["lifecycle"] != "task":
            continue
        name = plugin["method"]
        props = plugin["params_schema"]["properties"]
        item = {
            "name": name,
            "label": plugin.get("label", name),
            "description": plugin.get("description", plugin["id"]),
            "default_params": {k: s["default"] for k, s in props.items() if "default" in s},
            "params_schema": plugin["params_schema"],
            "brokers": plugin.get("brokers") or None,
            "slots": None,
            "builtin": plugin["id"] in {"axile.single-maker.native", "axile.twap.native"},
        }
        entry = by_name.setdefault(name, {**item, "implementation": plugin["id"], "implementations": []})
        entry["implementations"].append(
            {
                **item,
                **{
                    k: plugin.get(k)
                    for k in ("id", "language", "version", "models", "required", "optional", "abi_min", "abi_max")
                },
            }
        )
    return [by_name[name] for name in sorted(by_name)]


def load_algorithm_file(preview: dict, file: str) -> list[dict[str, Any]]:
    """仅导入服务端刚扫描到且用户明确选择的声明文件。"""
    import sys

    from axile.algorithms.algorithm_loading import directory_modules
    from axile.algorithms.core.loader import load_algorithm_modules

    declarations = [item for item in preview["discovery"]["algorithms"] if item["file"] == file]
    if not declarations:
        raise AdapterError(status_code=400, detail="该文件未发现算法注册入口")
    preview["discovery"]["algorithms"] = declarations
    preview["discovery"]["issues"] = [issue for issue in preview["discovery"]["issues"] if issue["file"] == file]
    preview["discovery"]["can_use"] = not preview["discovery"]["issues"]
    try:
        modules = directory_modules(preview)
        list_algorithms_metadata()
        load_algorithm_modules(modules)
        expected = (Path(preview["path"]) / file).resolve()
        result = []
        for meta in list_algorithms_metadata():
            module = sys.modules.get(getattr(meta.func, "__module__", ""))
            origin = getattr(module, "__file__", None)
            if origin and Path(origin).resolve() == expected:
                result.append(_to_public(meta))
        if not result:
            raise ValueError("文件未成功注册算法")
        return result
    except Exception:
        # @trace 算法文件未能加载
        trace()
        raise AdapterError(status_code=400, detail="加载失败，请检查算法文件及依赖") from None
