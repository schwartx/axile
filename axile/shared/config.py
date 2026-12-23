"""Python 宿主只指定 TOML 位置。字段、默认值与向导校验由 Rust 维护。"""

import os
from pathlib import Path

from axile.shared._native._core import Settings

PROJECT_NAME = "AXILE"
API_V1_STR = "/api/v1"
CONFIG_TOML_ENV = "AXILE_CONFIG_TOML"
CONFIG_TOML_PATH = Path(os.environ.get(CONFIG_TOML_ENV, "./config.toml")).resolve()
settings = Settings(CONFIG_TOML_PATH)


def is_configured() -> bool:
    """配置文件存在时才启动账户服务。"""
    return CONFIG_TOML_PATH.exists()
