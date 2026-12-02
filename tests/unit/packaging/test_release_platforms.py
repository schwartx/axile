"""发行流程必须同时验证 Linux 和 Windows x86_64。"""

import runpy
import tomllib
from pathlib import Path, PurePosixPath, PureWindowsPath

import pytest
import yaml

ROOT = Path(__file__).resolve().parents[3]


@pytest.mark.parametrize(
    "runtime", [PurePosixPath('/tmp/release "check"'), PureWindowsPath(r"C:\Users\runner\Temp\发行验证")]
)
def test_release_verification_config_preserves_platform_paths(runtime):
    config = runpy.run_path(str(ROOT / "scripts/verify_release_install.py"))["runtime_config"](runtime)
    parsed = tomllib.loads(config)
    assert parsed["sqlalchemy_database_uri"] == f"sqlite+aiosqlite:///{(runtime / 'axile.db').as_posix()}"
    assert parsed["app_log_dir"] == str(runtime / "logs")


def test_release_builds_both_platforms_without_automatic_next_quality_checks():
    quality = yaml.safe_load((ROOT / ".github/workflows/code-quality.yml").read_text(encoding="utf-8"))
    build = yaml.safe_load((ROOT / ".github/workflows/build.yml").read_text(encoding="utf-8"))
    docs = yaml.safe_load((ROOT / ".github/workflows/docs.yml").read_text(encoding="utf-8"))
    release = yaml.safe_load((ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8"))
    platform_jobs = (build["jobs"]["native"], quality["jobs"]["smoke"], release["jobs"]["wheel"])
    expected = {("ubuntu-latest", "linux-x86_64"), ("windows-latest", "windows-x86_64")}
    for job in platform_jobs:
        assert {(item["os"], item["platform"]) for item in job["strategy"]["matrix"]["include"]} == expected
        assert job["runs-on"] == "${{ matrix.os }}"
    assert quality[True]["push"]["branches"] == ["main", "develop"]
    assert quality[True]["pull_request"]["branches"] == ["main", "develop"]
    assert "workflow_dispatch" in quality[True]
    assert build[True] == {"workflow_call": None}
    assert docs[True]["pull_request"]["branches-ignore"] == ["next"]
    assert build["jobs"]["editor-ui"]["runs-on"] == "ubuntu-latest"
    assert release["jobs"]["build"]["uses"] == "./.github/workflows/build.yml"
    assert release["jobs"]["wheel"]["needs"] == "build"
    assert "needs" not in quality["jobs"]["lint"]
    wheel_steps = release["jobs"]["wheel"]["steps"]
    assert "--plat manylinux_2_28_x86_64" in next(
        step["run"] for step in wheel_steps if step.get("name") == "Audit and repair Linux wheel"
    )
    for job in platform_jobs:
        linux, windows = job["strategy"]["matrix"]["include"]
        assert linux["container"].startswith("quay.io/pypa/manylinux_2_28_x86_64@sha256:")
        assert windows["container"] == ""
        assert job["container"] == "${{ matrix.container }}"
        assert any("/opt/python/cp312-cp312/bin" in step.get("run", "") for step in job["steps"])
    verification = next(
        step for step in wheel_steps if step.get("name") == "Verify installed wheel in a clean environment"
    )
    assert verification["env"]["PYTHONIOENCODING"] == "utf-8"
    downloads = [step["with"] for step in wheel_steps if step.get("uses") == "actions/download-artifact@v4"]
    assert {item["name"] for item in downloads} == {"axile-native-core-${{ matrix.platform }}", "axile-web-ui"}
    assert all("run-id" not in item for item in downloads)
    assert any(
        step.get("if") == "runner.os == 'Windows'" and "delvewheel repair" in step.get("run", "")
        for step in wheel_steps
    )
    publish = release["jobs"]["release"]
    assert publish["needs"] == "wheel"
    check = next(step["run"] for step in publish["steps"] if step.get("name", "").startswith("Require both"))
    assert "len(wheels) == 2" in check and "-win_amd64.whl" in check and "manylinux" in check
    assert publish["steps"][-1]["if"] == "github.event_name == 'push'"
