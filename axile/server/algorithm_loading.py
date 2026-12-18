"""主服务和账户进程共用的算法发现与加载。"""

import os
import sys
from collections.abc import Iterable
from hashlib import sha256
from pathlib import Path
from types import ModuleType
from typing import Any

from loguru import logger

from axile.common.config import settings
from axile.executor.algorithms.core.base import list_algorithms_metadata
from axile.executor.algorithms.core.loader import load_algorithm_modules
from axile.server.algorithm_discovery import discover_directory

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
    Uvicorn 热重载模式会在 worker 子进程中重新 import 本模块，无法继承父进程
    调用 :func:`set_algorithm_directories` 后的模块级状态。因此 reload 启动器会用
    ``AXILE_ALGORITHM_DIRECTORIES`` 把目录传给 worker。持久化目录则由向导/配置页写入
    ``config.toml`` 的 ``algorithm_directories``，进程重启后经此读回。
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

    Notes
    -----
    目录配置保存在模块级状态中，是因为 CLI 会在 FastAPI 应用对象已经构造后，
    再根据命令行参数覆写这份启动配置。
    """
    global _algorithm_directories
    _algorithm_directories = [Path(directory).expanduser() for directory in directories if str(directory).strip()]


def get_algorithm_directories() -> list[Path]:
    """返回当前实例实际使用的算法目录副本。"""
    return list(_algorithm_directories)


def get_directory_algorithm_modules(directory: Path) -> list[str]:
    """
    解析单个用户算法目录中可导入的模块名。

    Parameters
    ----------
    directory : Path
        用户提供的算法目录。

    Returns
    -------
    list[str]
        可以交给 ``load_algorithm_modules`` 加载的模块名列表。

    Notes
    -----
    目录既可以是标准 Python 包，也可以只是若干平铺的 ``.py`` 文件。
    两种场景都通过把父目录加入 ``sys.path`` 来保持导入路径一致。
    """
    package_dir = directory.expanduser().resolve(strict=False)

    if not package_dir.exists():
        logger.info("用户算法目录不存在，跳过加载: {}", package_dir)
        return []
    if not package_dir.is_dir():
        raise NotADirectoryError(f"算法目录不是有效目录: {package_dir}")

    return directory_modules(discover_directory(package_dir))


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
    loaded_directories: list[str] = []
    for directory in _algorithm_directories:
        if not directory.expanduser().exists():
            continue
        preview = discover_directory(directory)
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
        logger.info("已加载用户算法目录: {} -> {}", preview["path"], ", ".join(modules))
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
                logger.info("用户算法模块不存在，跳过加载: {}", module)
                continue
            logger.exception("加载用户算法模块失败: {}", module)
            raise
        except Exception:
            logger.exception("加载用户算法模块失败: {}", module)
            raise
        else:
            loaded_modules.append(module)
            logger.info("已加载用户算法模块: {}", module)

    return loaded_modules
