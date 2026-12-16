"""freefall run in a folder it cannot write to says so, instead of a traceback."""

import pytest

from freefall import config
from freefall.cli import main


@pytest.fixture(autouse=True)
def no_user_config(tmp_path, monkeypatch):
    # No config file of the person running the tests is read (CONFIG_PATHS
    # is built from the home folder at import).
    monkeypatch.setattr(config, "CONFIG_PATHS", [tmp_path / "absent.toml"])
    monkeypatch.delenv("FREEFALL_RUNS_DIR", raising=False)
    monkeypatch.chdir(tmp_path)


def test_an_unwritable_run_log_folder_is_a_clear_error(tmp_path, capsys):
    blocker = tmp_path / "not-a-folder"
    blocker.write_text("")
    code = main(["run", "--provider", "fake:demo", "--text", "hi", "--runs-dir", str(blocker / "runs")])
    err = capsys.readouterr().err
    assert code == 2
    assert "cannot write the run log in" in err and "pass --runs-dir with a folder you can write to" in err


def test_the_default_run_log_folder_suggests_another_working_folder(tmp_path, capsys):
    (tmp_path / "runs").write_text("")  # the default, relative runs folder cannot be made here
    code = main(["run", "--provider", "fake:demo", "--text", "hi"])
    err = capsys.readouterr().err
    assert code == 2
    assert "start Freefall from a folder you can write to, or pass --runs-dir" in err
