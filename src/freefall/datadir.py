"""What Freefall keeps in its data folder, and whether it can still be used.

`freefall doctor` prints this: the folder, whether it is private and writable,
each store with its size, and a line for every store that cannot be read. The
alternative is what users do today, which is read a path out of an error
message and guess.

Read-only: nothing here creates, repairs or removes a file.
"""

from __future__ import annotations

import json
import os
import re
import sqlite3
import stat
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path

from .app_notes import FILE_NAME as NOTES_FILE

TASKS_FILE = "tasks.sqlite"
CATALOG_DIR = "catalog"
RUNS_DIR = "runs"
# What telemetry names a session log: YYYYMMDD-HHMMSS-xxxxxx.jsonl.
LOG_NAME = re.compile(r"\d{8}-\d{6}-[0-9a-f]{6}\.jsonl")


@dataclass(frozen=True)
class Store:
    """One thing in the folder: what it is called, what it holds, its size."""

    name: str
    holds: str
    size: int
    problem: str = ""


def _human(size: int) -> str:
    if size < 1024:
        return f"{size} B"
    if size < 1024 * 1024:
        return f"{size / 1024:.0f} KB"
    return f"{size / (1024 * 1024):.1f} MB"


def _tree_size(path: Path) -> int:
    if path.is_file():
        try:
            return path.stat().st_size
        except OSError:
            return 0
    total = 0
    for entry in path.rglob("*"):
        try:
            if entry.is_file():
                total += entry.stat().st_size
        except OSError:
            continue
    return total


# Groups whose members are other people on this PC, by SID: names are localized.
_BROAD_SIDS = {
    "S-1-1-0": "Everyone",
    "S-1-5-7": "Anonymous",
    "S-1-5-4": "Interactive users",
    "S-1-5-11": "Authenticated Users",
    "S-1-5-32-545": "Users",
    "S-1-5-32-546": "Guests",
}
_READ_BITS = 0x1 | 0x80000000 | 0x10000000  # FILE_READ_DATA (list), GENERIC_READ, GENERIC_ALL


def _windows_readers(folder: Path) -> list[str]:
    """Broad groups an allow entry of the folder's DACL lets read it or, through
    inheritance, the files made in it. A folder made outside the user profile
    (FREEFALL_DATA_DIR=C:\\data) inherits read for Users from the drive."""
    # shortcut: deny entries and single named users are not weighed; check them if a report needs them.
    import ctypes
    from ctypes import wintypes

    advapi = ctypes.WinDLL("advapi32", use_last_error=True)
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    advapi.GetNamedSecurityInfoW.restype = wintypes.DWORD
    advapi.GetNamedSecurityInfoW.argtypes = [
        wintypes.LPCWSTR,
        ctypes.c_int,
        wintypes.DWORD,
        ctypes.c_void_p,
        ctypes.c_void_p,
        ctypes.POINTER(ctypes.c_void_p),
        ctypes.c_void_p,
        ctypes.POINTER(ctypes.c_void_p),
    ]
    advapi.GetAce.argtypes = [ctypes.c_void_p, wintypes.DWORD, ctypes.POINTER(ctypes.c_void_p)]
    advapi.ConvertSidToStringSidW.argtypes = [ctypes.c_void_p, ctypes.POINTER(wintypes.LPWSTR)]
    kernel.LocalFree.argtypes = [ctypes.c_void_p]

    dacl, sd = ctypes.c_void_p(), ctypes.c_void_p()
    # SE_FILE_OBJECT, DACL_SECURITY_INFORMATION
    err = advapi.GetNamedSecurityInfoW(str(folder), 1, 4, None, None, ctypes.byref(dacl), None, ctypes.byref(sd))
    if err:
        raise ctypes.WinError(err)
    try:
        if not dacl.value:
            return ["Everyone"]  # a NULL DACL lets anyone in
        count = ctypes.cast(dacl, ctypes.POINTER(ctypes.c_uint16))[2]  # ACL.AceCount
        found: list[str] = []
        for i in range(count):
            ace = ctypes.c_void_p()
            if not advapi.GetAce(dacl, i, ctypes.byref(ace)):
                raise ctypes.WinError(ctypes.get_last_error())
            raw = ctypes.cast(ace, ctypes.POINTER(ctypes.c_uint8))
            mask = ctypes.cast(ace.value + 4, ctypes.POINTER(ctypes.c_uint32))[0]
            if raw[0] != 0 or not mask & _READ_BITS:  # ACCESS_ALLOWED_ACE_TYPE only
                continue
            text = wintypes.LPWSTR()
            if not advapi.ConvertSidToStringSidW(ace.value + 8, ctypes.byref(text)):
                raise ctypes.WinError(ctypes.get_last_error())
            sid = text.value
            kernel.LocalFree(text)
            name = _BROAD_SIDS.get(sid or "")
            if name and name not in found:
                found.append(name)
        return found
    finally:
        kernel.LocalFree(sd)


def _privacy(folder: Path) -> tuple[str, str]:
    """("private" | "shared" | "missing" | "unknown", one line of why)."""
    try:
        info = folder.stat()
    except OSError:
        return "missing", "not created yet"
    if sys.platform == "win32":
        try:
            others = _windows_readers(folder)
        except OSError as exc:
            return "unknown", f"cannot read its access rules ({exc.strerror or exc})"
        if others:
            return "shared", f"{', '.join(others)} can read it"
        return "private", "no group of other users can read it"
    if info.st_uid != os.getuid():
        return "shared", f"owned by user {info.st_uid}, not you"
    if info.st_mode & 0o077:
        return "shared", f"mode {stat.S_IMODE(info.st_mode):04o}: other users can read it"
    return "private", f"mode {stat.S_IMODE(info.st_mode):04o}"


def _writable(folder: Path) -> str:
    """Say whether a file can actually be created, not whether the mode bits
    look right: a read-only disk or a full one looks writable otherwise."""
    if not folder.is_dir():
        return "missing"
    try:
        fd, name = tempfile.mkstemp(dir=folder, prefix=".doctor-", suffix=".tmp")
    except OSError as exc:
        return f"not writable ({exc.strerror or type(exc).__name__})"
    os.close(fd)
    try:
        Path(name).unlink()
    except OSError:
        pass
    return "writable"


def _notes_problem(path: Path) -> str:
    try:
        text = path.read_text(encoding="utf-8")
    except FileNotFoundError:
        return ""
    except OSError as exc:
        return f"cannot be read ({exc.strerror or type(exc).__name__})"
    if not text.strip():
        return ""
    try:
        data = json.loads(text)
    except ValueError:
        return "is not valid JSON (fix or delete it, or run: freefall notes clear)"
    if not isinstance(data, dict) or not isinstance(data.get("apps"), dict):
        return "has no apps table (fix or delete it, or run: freefall notes clear)"
    return ""


def _tasks_problem(path: Path) -> str:
    if not path.exists():
        return ""
    try:
        db = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
    except sqlite3.Error as exc:
        return f"cannot be opened ({exc})"
    try:
        db.execute("SELECT count(*) FROM tasks").fetchone()
    except sqlite3.Error as exc:
        return f"cannot be read ({exc})"
    finally:
        db.close()
    return ""


def _catalog_problem(folder: Path) -> str:
    if not folder.is_dir():
        return ""
    for path in sorted(folder.glob("*.json")):
        try:
            data = json.loads(path.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            return f"{path.name} cannot be read (it is fetched again on the next lookup)"
        if not isinstance(data, dict) or not isinstance(data.get("models"), list):
            return f"{path.name} has no model list (it is fetched again on the next lookup)"
    return ""


def stores(data_dir: str | Path) -> list[Store]:
    """Every store in the folder, in the order the README lists them."""
    folder = Path(data_dir).expanduser()
    out: list[Store] = []

    notes = folder / NOTES_FILE
    if notes.exists():
        out.append(Store(NOTES_FILE, "per-app notes", _tree_size(notes), _notes_problem(notes)))
    tasks = folder / TASKS_FILE
    if tasks.exists():
        out.append(Store(TASKS_FILE, "tasks, notes and history", _tree_size(tasks), _tasks_problem(tasks)))
    catalog = folder / CATALOG_DIR
    if catalog.is_dir():
        lists = len(list(catalog.glob("*.json")))
        out.append(
            Store(CATALOG_DIR + "/", f"{lists} saved model list(s)", _tree_size(catalog), _catalog_problem(catalog))
        )
    runs = folder / RUNS_DIR
    if runs.is_dir():
        logs = [p for p in runs.iterdir() if p.is_file() and LOG_NAME.fullmatch(p.name)]
        out.append(Store(RUNS_DIR + "/", f"{len(logs)} timing log(s)", _tree_size(runs)))
    return out


def report(data_dir: str | Path) -> list[str]:
    """The lines `freefall doctor` prints for the data folder."""
    folder = Path(data_dir).expanduser()
    privacy, why = _privacy(folder)
    lines = [f"\nData folder: {folder} ({privacy}, {_writable(folder)}; {why})"]
    items = stores(folder)
    if not items:
        lines.append("  nothing stored yet")
        return lines
    width = max(len(store.name) for store in items)
    for store in items:
        detail = store.holds if not store.problem else store.problem
        lines.append(f"  {store.name:<{width}}  {_human(store.size):>8}  {detail}")
    return lines
