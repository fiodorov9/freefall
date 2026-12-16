"""freefall run in a folder it cannot write to says so, instead of a traceback."""

from freefall.cli import main


def test_an_unwritable_run_log_folder_is_a_clear_error(tmp_path, capsys):
    blocker = tmp_path / "not-a-folder"
    blocker.write_text("")
    code = main(["run", "--provider", "fake:demo", "--text", "hi", "--runs-dir", str(blocker / "runs")])
    err = capsys.readouterr().err
    assert code == 2
    assert "cannot write the run log in" in err and "--runs-dir" in err
