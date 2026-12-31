"""主服务和账户进程共用的算法发现与加载。"""

import json
import os
import sys
from collections.abc import Iterable
from hashlib import sha256
from pathlib import Path
from types import ModuleType
from typing import Any

from axile.algorithms.core.base import list_algorithms_metadata
from axile.algorithms.core.loader import load_algorithm_modules
from axile.shared._native import _core, _trading, configure_plugins
from axile.shared.config import settings
from axile.trace import bind as bind_trace

trace = bind_trace(__file__)

ALGORITHM_DIRECTORIES_ENV = "AXILE_ALGORITHM_DIRECTORIES"


def _initial_algorithm_directories() -> list[Path]:
    """
    读取初始算法目录，优先级为「环境变量 > config.toml > 默认」.

    Returns
    -------
    list[Path]
        算法目录列表；三者皆空时使用默认 ``user_algorithms``。

    Notes
    -----
    CLI 通过 AXILE_ALGORITHM_DIRECTORIES 将本次启动选择的目录传给账户子进程。
    """
    raw = os.getenv(ALGORITHM_DIRECTORIES_ENV, "")
    env_directories = [Path(item).expanduser() for item in raw.split(os.pathsep) if item.strip()]
    if env_directories:
        return env_directories

    configured = [Path(item).expanduser() for item in settings.algorithm_directories if item.strip()]
    return configured or [Path("user_algorithms")]


_algorithm_directories: list[Path] = _initial_algorithm_directories()


def set_algorithm_directories(directories: Iterable[Path | str]) -> None:
    """
    覆盖应用启动时要扫描的用户算法目录集合。

    Parameters
    ----------
    directories : Iterable[Path | str]
        需要参与算法模块发现的目录列表；空字符串会被忽略。

    """
    global _algorithm_directories
    _algorithm_directories = [Path(directory).expanduser() for directory in directories if str(directory).strip()]
    configure_plugins(_algorithm_directories)


def list_native_plugins() -> list[dict[str, Any]]:
    """仅读取已启用的原生插件清单及参数 Schema，不加载动态库。"""
    return _trading.plugin_catalog()


def resolve_native_params(config: dict, broker: str, model: str) -> dict | None:
    """按执行时的实现选择、能力和插件校验规则解析参数。"""
    resolved = _trading.resolve_native(json.dumps(config, allow_nan=False), broker, model)
    return json.loads(resolved) if resolved is not None else None


def get_algorithm_directories() -> list[Path]:
    """返回当前实例实际使用的算法目录副本。"""
    return list(_algorithm_directories)


def _discover_directory(directory: Path) -> dict[str, Any]:
    """只读扫描指定层级，不导入 Python 模块或寻找项目配置。"""
    path = directory.expanduser().resolve(strict=True)
    if not path.is_dir():
        raise NotADirectoryError(f"路径不是目录：{path}")
    preview = _core.scan_algorithm_directory(str(path))
    if os.name == "nt":
        # Rust canonicalize 使用 Windows 扩展路径，界面继续展示普通盘符路径。
        preview["path"] = str(path)
        preview["parent"] = str(path.parent) if path.parent != path else None
        for entry in preview["entries"]:
            entry["path"] = str(path / entry["name"])
    return preview


def directory_modules(preview: dict[str, Any]) -> list[str]:
    """只加载当前层声明了算法的文件，辅助模块由脚本自己的 import 负责。"""
    if preview["discovery"]["issues"]:
        issue = preview["discovery"]["issues"][0]
        raise ValueError(f"算法目录 {preview['path']} / {issue['file']}：{issue['message']}")
    if not preview["discovery"]["can_use"]:
        return []
    directory = Path(preview["path"])
    import_root = str(directory.parent)
    if import_root not in sys.path:
        sys.path.insert(0, import_root)
    files = sorted({algorithm["file"] for algorithm in preview["discovery"]["algorithms"]})
    package = directory.name
    if not (directory / "__init__.py").is_file():
        # 平铺脚本使用独立命名空间，避免两个同名文件夹互相复用已导入模块。
        package = f"_axile_algorithms_{sha256(preview['path'].encode()).hexdigest()[:16]}"
        namespace = ModuleType(package)
        namespace.__dict__["__path__"] = [preview["path"]]
        sys.modules.setdefault(package, namespace)
    return [package if file == "__init__.py" else f"{package}.{Path(file).stem}" for file in files]


def load_configured_algorithm_directories() -> list[str]:
    """单层发现并加载脚本，检查声明是否确实注册，空目录不标为已加载。"""
    configure_plugins(_algorithm_directories)
    loaded_directories: list[str] = []
    for directory in _algorithm_directories:
        if not directory.expanduser().exists():
            continue
        preview = _discover_directory(directory)
        modules = directory_modules(preview)
        if not modules:
            continue
        # Resolve builtins/entry points first so they cannot overwrite directory registrations later.
        list_algorithms_metadata()
        load_algorithm_modules(modules)
        registered = {meta.name: meta for meta in list_algorithms_metadata()}
        for declaration in preview["discovery"]["algorithms"]:
            expected = Path(preview["path"]) / declaration["file"]
            matches = []
            for meta in registered.values():
                module = sys.modules.get(getattr(meta.func, "__module__", ""))
                origin = getattr(module, "__file__", None)
                if origin and Path(origin).resolve() == expected and meta.func.__name__ == declaration["function"]:
                    if not declaration["name"] or meta.name == declaration["name"]:
                        matches.append(meta)
            if not matches:
                raise ValueError(
                    f"算法 {declaration['name'] or declaration['function']} 未由 {preview['path']} / {declaration['file']} 成功注册"
                )
        loaded_directories.append(preview["path"])
        trace(len(modules))
    return loaded_directories


def load_configured_algorithm_modules() -> list[str]:
    """
    加载环境配置中显式声明的算法模块。

    Returns
    -------
    list[str]
        实际成功导入的模块名列表。
    """
    modules = [item.strip() for item in settings.algorithm_modules if item.strip()]
    loaded_modules: list[str] = []

    for module in modules:
        try:
            load_algorithm_modules([module])
        except ModuleNotFoundError as exc:
            if exc.name == module:
                trace(module)
                continue
            trace(module)
            raise
        except Exception:
            trace(module)
            raise
        else:
            loaded_modules.append(module)
            trace(module)

    return loaded_modules
