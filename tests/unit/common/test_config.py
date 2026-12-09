from pathlib import Path

import pytest

from axile.common import config


def test_load_settings_reads_wizard_config_with_gbk_default(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    path = tmp_path / "config.toml"
    monkeypatch.setattr(config, "CONFIG_TOML_PATH", path)
    config.write_config_toml({"browser_title": "实盘 · Axile"})

    read_text = Path.read_text

    def read_text_with_gbk_default(self: Path, *args, encoding: str | None = None, **kwargs) -> str:
        return read_text(self, *args, encoding="gbk" if encoding is None else encoding, **kwargs)

    monkeypatch.setattr(type(path), "read_text", read_text_with_gbk_default)

    assert config.load_settings().browser_title == "实盘 · Axile"


def test_load_settings_without_config_uses_initialization_defaults(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    monkeypatch.setattr(config, "CONFIG_TOML_PATH", tmp_path / "config.toml")

    assert config.load_settings() == config.Settings()
    assert not config.is_configured()
