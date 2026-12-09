from pathlib import Path

import pytest

from axile.common import config


def test_load_settings_reads_wizard_config_with_gbk_default(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    config_path = tmp_path / "config.toml"
    monkeypatch.setattr(config, "CONFIG_TOML_PATH", config_path)
    config.write_config_toml({"browser_title": "中文交易终端"})

    read_text = Path.read_text

    def read_text_with_gbk_default(path, encoding=None, *args, **kwargs):
        if path == config_path and encoding is None:
            encoding = "gbk"
        return read_text(path, encoding, *args, **kwargs)

    monkeypatch.setattr(Path, "read_text", read_text_with_gbk_default)

    assert config.load_settings().browser_title == "中文交易终端"
