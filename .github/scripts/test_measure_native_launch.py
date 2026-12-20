"""Simulator requests and local child reaping have separate deadlines."""
import asyncio
import runpy
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock

import pytest


@pytest.fixture
def launch():
    return SimpleNamespace(**runpy.run_path(str(Path(__file__).with_name('measure-native-launch.py'))))


def test_slow_simulator_termination(launch, monkeypatch):
    target = launch.SimulatorLaunch('test-udid', 'dev.waterui.iostesthost')
    clock = SimpleNamespace(now=0.0)
    timeouts = []
    child = Mock(returncode=None)

    async def spawn(*argv, **kwargs):
        assert argv == ('xcrun', 'simctl', 'terminate', target.udid, target.bundle_id)
        clock.now += 3
        return child

    async def wait():
        if child.returncode is None:
            clock.now += 6
            child.returncode = 0
        return child.returncode

    async def wait_for(awaitable, timeout):
        timeouts.append(timeout)
        start = clock.now
        result = await awaitable
        if clock.now - start > timeout:
            raise asyncio.TimeoutError
        return result

    child.wait = wait
    monkeypatch.setitem(launch._terminate.__globals__, 'time', SimpleNamespace(monotonic=lambda: clock.now))
    monkeypatch.setattr(asyncio, 'create_subprocess_exec', spawn)
    monkeypatch.setattr(asyncio, 'wait_for', wait_for)
    asyncio.run(launch._terminate(target, None))
    assert timeouts == [launch.SIMCTL_TERMINATE_S, launch.SIMCTL_TERMINATE_S - 3, launch.TERMINATE_GRACE_S]
    child.terminate.assert_not_called()
    assert launch._run_bound(target) >= launch.DEADLINE_S + launch.RSS_BOUND_S + launch.SIMCTL_TERMINATE_S + launch.TERMINATE_GRACE_S
    assert launch._run_bound(launch.MacOSLaunch(Path('app'))) == launch.DEADLINE_S + launch.RSS_BOUND_S + 3 * launch.TERMINATE_GRACE_S


def test_simulator_timeout_reaps_command(launch, monkeypatch):
    target = launch.SimulatorLaunch('test-udid', 'dev.waterui.iostesthost')
    child = Mock(returncode=None)
    child.wait = AsyncMock(side_effect=[asyncio.TimeoutError(), -15])
    monkeypatch.setattr(asyncio, 'create_subprocess_exec', AsyncMock(return_value=child))
    with pytest.raises(launch.Failure, match='simctl terminate .* did not finish'):
        asyncio.run(launch._terminate(target, None))
    child.terminate.assert_called_once_with()
    child.kill.assert_not_called()
    assert child.wait.await_count == 2


def test_simulator_nonzero_exit_fails(launch, monkeypatch):
    child = Mock(returncode=17, wait=AsyncMock(return_value=17))
    monkeypatch.setattr(asyncio, 'create_subprocess_exec', AsyncMock(return_value=child))
    with pytest.raises(launch.Failure, match='exited 17'):
        asyncio.run(launch._terminate(launch.SimulatorLaunch('test-udid', 'dev.waterui.iostesthost'), None))
