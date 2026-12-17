"""Redirected output in a narrow encoding (Windows: the ANSI code page) never
stops a command: characters it lacks are written as escapes."""

import os
import subprocess
import sys
from pathlib import Path

import pytest

SRC = str(Path(__file__).resolve().parents[1] / "src")


def freefall(module, home, *args):
    env = {
        **os.environ,
        "HOME": str(home),
        "USERPROFILE": str(home),
        "FREEFALL_DATA_DIR": str(home / ".freefall"),  # never a developer's own notes store
        "PYTHONPATH": SRC,
        "PYTHONIOENCODING": "cp1252",  # what a pipe or file gets on Windows
    }
    return subprocess.run([sys.executable, "-m", module, *args], env=env, capture_output=True, timeout=60, check=False)


# freefall.cli: how the MSI and the Mac app start the brain.
@pytest.mark.parametrize("module", ["freefall", "freefall.cli"])
def test_a_note_and_a_home_the_output_cannot_encode_are_escaped(tmp_path, module):
    home = tmp_path / "名前"
    home.mkdir()
    assert freefall(module, home, "notes", "add", "Notepad", "scrivi in 中文").returncode == 0
    out = freefall(module, home, "notes", "list")
    assert out.returncode == 0, out.stderr.decode("cp1252")
    text = out.stdout.decode("cp1252")
    assert "scrivi in \\u4e2d\\u6587" in text and "\\u540d\\u524d" in text


def test_the_freefall_command_and_the_appimage_brain_go_through_entry():
    import re
    import tomllib

    root = Path(__file__).resolve().parents[1]
    scripts = tomllib.loads((root / "pyproject.toml").read_text(encoding="utf-8"))["project"]["scripts"]
    assert scripts["freefall"] == "freefall.cli:entry"
    app_run = (root / "clients/linux/packaging/AppRun").read_text(encoding="utf-8")
    brain = re.search(r"^\s*exec .*freefall\.cli.*$", app_run, re.M).group(0)
    assert "from freefall.cli import entry;" in brain and "sys.exit(entry())" in brain
