"""The deny check is never laxer than main's reading of $'...' before #340
(code-keeper). normalize_for_deny keeps that reading (ansi_c_strings_v1)
first among its readings; this checks the joined result still denies every
text the old pipeline (normalize_for_deny_v1) denies, over the parity
fixture's texts, probes and fuzz. clients/brain/gate/tests/parity.rs runs the
same check on the Rust gate.
"""

import json
from pathlib import Path

from freefall.safety.gate import DENY_TEXT, normalize_for_deny, normalize_for_deny_v1

FIXTURE = Path(__file__).resolve().parents[1] / "clients/brain/gate/tests/fixtures/gate_cases.json"


def test_the_deny_check_is_never_laxer_than_mains_reading():
    fx = json.loads(FIXTURE.read_text(encoding="utf-8"))
    corpus = {t[0] for k in ("texts", "probes") for t in fx[k]} | {t[0] for t in fx["fuzz"]["cases"]}
    assert len(corpus) > 20_000
    laxer = [
        t
        for t in sorted(corpus)
        if DENY_TEXT.search(normalize_for_deny_v1(t)) and not DENY_TEXT.search(normalize_for_deny(t))
    ]
    assert not laxer, laxer[:20]


def test_mains_reading_is_kept_as_it_was():
    # main's reading decodes only \xHH and octal in a body of word characters,
    # ".", "/" and "-", and cuts at a NUL.
    assert normalize_for_deny_v1("$'\\x73'udo $'\\163h' su$'\\0x'do $'a b'") == "sudo sh sudo $'a b'"
    assert normalize_for_deny("$'\\x73'udo ls").startswith("sudo ls")
