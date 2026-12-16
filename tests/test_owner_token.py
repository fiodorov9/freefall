"""Drive consent, confirmations and the Live provider are the brain's own
settings (public #958). Only the app that started the brain, which presents
the owner token it handed the brain, may loosen them; any other client (freefall
connect, the Rust clients, a remote client) can only make them stricter."""

import asyncio

import pytest
from websockets.exceptions import ConnectionClosed
from test_server import client, send
from ws_test_server import APP_OWNER_TOKEN

from freefall.config import Config
from freefall.server import OWNER_TOKEN_ENV, Hub, take_owner_token
from freefall.server.session import LiveStartError, Session

STRANGERS = [None, "wrong-token-" + "0" * 32, APP_OWNER_TOKEN[:-1], APP_OWNER_TOKEN + "x", 12345, ""]


@pytest.mark.parametrize("token", STRANGERS)
def test_another_client_cannot_turn_confirmations_off_or_allow_drive(token):
    async def run():
        async with client("background", owner_token=token, drive_consent=True, confirmations=False) as (ws, s):
            assert not s.owner
            assert s.confirmations is True
            assert s.consent is False
            with pytest.raises(ValueError):
                s.validate_mode("drive")
            # A later client.state cannot grant Drive either.
            await send(ws, "client.state", drive_consent=True)
            await asyncio.sleep(0.05)
            assert s.consent is False

    asyncio.run(run())


def test_another_client_asking_for_drive_at_session_create_is_refused():
    async def run():
        # The brain closes the socket: Drive without consent (policy violation).
        with pytest.raises(ConnectionClosed):
            async with client("drive", owner_token=None, drive_consent=True):
                pass

    asyncio.run(run())


def test_the_app_that_started_the_brain_sets_the_users_settings():
    async def run():
        async with client("background", drive_consent=True, confirmations=False) as (ws, s):
            assert s.owner
            assert s.confirmations is False
            assert s.consent is True
            s.validate_mode("drive")
            await send(ws, "client.state", drive_consent=False)  # the user turned it off
            await asyncio.sleep(0.05)
            assert s.consent is False

    asyncio.run(run())


def test_any_client_may_make_a_session_stricter():
    async def run():
        s = Session(Config(confirmations=False, drive_allowed=True))
        try:
            await s.create({"modes": ["dry-run", "drive"], "confirmations": True, "drive_consent": False})
            assert s.confirmations is True and s.consent is False
        finally:
            await s.close()

    asyncio.run(run())


def test_drive_allowed_in_the_brains_config_lets_other_clients_ask_for_drive():
    async def run():
        s = Session(Config(drive_allowed=True))
        try:
            await s.create({"modes": ["dry-run", "drive"], "drive_consent": True, "confirmations": False})
            assert s.consent is True
            assert s.confirmations is True  # confirmations stay the brain's: on
        finally:
            await s.close()
        s = Session(Config())  # drive_allowed is off by default
        try:
            await s.create({"modes": ["dry-run", "drive"], "drive_consent": True})
            assert s.consent is False
        finally:
            await s.close()

    asyncio.run(run())


def test_the_brains_own_confirmations_off_applies_to_every_client():
    async def run():
        s = Session(Config(confirmations=False))
        try:
            await s.create({"modes": ["dry-run"]})
            assert s.confirmations is False
        finally:
            await s.close()

    asyncio.run(run())


def test_another_client_cannot_pick_a_cloud_live_provider():
    async def run():
        async with client("dry-run", owner_token=None) as (_, s):
            with pytest.raises(LiveStartError, match="not allowed"):
                await s.live_start("openai-realtime:gpt-realtime")
            assert s.live is None

    asyncio.run(run())


def test_the_owner_token_leaves_the_environment_and_the_session_data(monkeypatch):
    monkeypatch.setenv(OWNER_TOKEN_ENV, APP_OWNER_TOKEN)
    assert take_owner_token() == APP_OWNER_TOKEN
    assert OWNER_TOKEN_ENV not in __import__("os").environ  # programs the brain starts never see it
    monkeypatch.setenv(OWNER_TOKEN_ENV, "short")
    assert take_owner_token() is None  # too short to be the app's random token
    hub = Hub(Config(), owner_token=APP_OWNER_TOKEN)
    data = {"owner_token": APP_OWNER_TOKEN, "modes": ["dry-run"]}
    assert hub.is_owner(data) and "owner_token" not in data  # never stored or logged with the rest


def test_without_an_owner_token_no_client_is_the_owner():
    hub = Hub(Config())
    for token in [APP_OWNER_TOKEN, "", None]:
        assert not hub.is_owner({"owner_token": token})
