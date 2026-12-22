"""管理服务使用的已安装软件包版本。"""

from importlib.metadata import PackageNotFoundError, version


def package_version(name: str) -> str | None:
    """已安装分发包的版本；源码环境无法识别时保留未知。"""
    try:
        return version(name)
    except PackageNotFoundError:
        return None
