# SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
# SPDX-License-Identifier: GPL-3.0-or-later

"""Tests that a failed connect releases what it opened before the retry.

The retry builds a new executor and connects every device again, so a device left open can
refuse the retry's claim of its interface, and the old workers would block on their queues
forever.

These drive stub drivers through `DeviceService.get_devices` against a stubbed
`liquidctl.find_liquidctl_devices`; no USB hardware or HTTP layer is involved.
"""

import os
import sys
import unittest
from unittest import mock

_THIS_DIR = os.path.dirname(os.path.abspath(__file__))
if _THIS_DIR not in sys.path:
    sys.path.insert(0, _THIS_DIR)

from main import DeviceService, try_connect_to_liquidctl_devices  # noqa: E402

WORKER_EXIT_TIMEOUT_SECS = 2


class StubDriver:
    def __init__(self, fail_connect=False, connect_error=OSError):
        self.calls = []
        self.fail_connect = fail_connect
        self.connect_error = connect_error
        self.description = "Stub"
        self.address = None

    def connect(self):
        self.calls.append("connect")
        if self.fail_connect:
            raise self.connect_error("device is not answering")

    def disconnect(self):
        self.calls.append("disconnect")


class FailedConnectTestCase(unittest.TestCase):
    def setUp(self):
        self.device_service = DeviceService()
        self.addCleanup(self.device_service.device_executor.shutdown)
        self.first = StubDriver()
        self.second = StubDriver(fail_connect=True)
        with mock.patch(
            "main.liquidctl.find_liquidctl_devices",
            return_value=iter([self.first, self.second]),
        ):
            with self.assertRaises(OSError):
                self.device_service.get_devices()

    def test_connected_devices_are_disconnected(self):
        self.assertEqual(self.first.calls, ["connect", "disconnect"])
        self.assertEqual(self.second.calls, ["connect"])
        self.assertEqual(self.device_service.devices, {})

    def test_the_old_workers_exit(self):
        thread_pool = self.device_service.device_executor._thread_pool
        for worker in list(thread_pool._threads):
            worker.join(timeout=WORKER_EXIT_TIMEOUT_SECS)
            self.assertFalse(worker.is_alive())


class FoundCountTestCase(unittest.TestCase):
    def setUp(self):
        self.device_service = DeviceService()
        self.addCleanup(self.device_service.device_executor.shutdown)

    def test_discovery_counts_every_device_found(self):
        with mock.patch(
            "main.liquidctl.find_liquidctl_devices",
            return_value=iter([StubDriver(), StubDriver()]),
        ):
            self.device_service.get_devices()
        self.assertEqual(self.device_service.found_count, 2)

    def test_a_failed_discovery_counts_nothing(self):
        with mock.patch(
            "main.liquidctl.find_liquidctl_devices",
            return_value=iter([StubDriver(), StubDriver(fail_connect=True)]),
        ):
            with self.assertRaises(OSError):
                self.device_service.get_devices()
        self.assertIsNone(self.device_service.found_count)


class StartupRetryTestCase(unittest.TestCase):
    """Each discovery finds new driver objects, as liquidctl does."""

    def setUp(self):
        self.device_service = DeviceService()
        self.addCleanup(self.device_service.device_executor.shutdown)
        sleep_patch = mock.patch("main.time.sleep")
        sleep_patch.start()
        self.addCleanup(sleep_patch.stop)

    def start_with(self, *discoveries):
        find = mock.Mock(side_effect=[iter(found) for found in discoveries])
        with mock.patch("main.liquidctl.find_liquidctl_devices", find):
            try_connect_to_liquidctl_devices(self.device_service)
        return find

    def test_a_device_failing_twice_is_left_out_and_the_others_connect(self):
        retried_healthy = StubDriver()
        self.start_with(
            [StubDriver(fail_connect=True), StubDriver()],
            [StubDriver(fail_connect=True), retried_healthy],
        )
        self.assertEqual(self.device_service.devices, {2: retried_healthy})
        self.assertEqual(self.device_service.found_count, 2)

    def test_a_device_failing_with_a_value_error_is_left_out_too(self):
        # liquidctl also signals "no devices found" with a ValueError, which must not swallow one
        # raised while connecting a device that was found.
        retried_healthy = StubDriver()
        find = self.start_with(
            [StubDriver(), StubDriver(fail_connect=True, connect_error=ValueError)],
            [retried_healthy, StubDriver(fail_connect=True, connect_error=ValueError)],
        )
        self.assertEqual(find.call_count, 2)
        self.assertEqual(self.device_service.devices, {1: retried_healthy})
        self.assertEqual(self.device_service.found_count, 2)

    def test_a_device_failing_once_is_kept(self):
        retried = StubDriver()
        self.start_with([StubDriver(fail_connect=True)], [retried])
        self.assertEqual(self.device_service.devices, {1: retried})

    def test_a_healthy_start_does_not_retry(self):
        find = self.start_with([StubDriver()])
        self.assertEqual(find.call_count, 1)

    def test_with_every_device_left_out_the_list_is_not_rediscovered(self):
        find = self.start_with(
            [StubDriver(fail_connect=True)], [StubDriver(fail_connect=True)]
        )
        with mock.patch("main.liquidctl.find_liquidctl_devices", find):
            self.assertEqual(self.device_service.get_devices(), [])
        self.assertEqual(find.call_count, 2)


if __name__ == "__main__":
    unittest.main()
