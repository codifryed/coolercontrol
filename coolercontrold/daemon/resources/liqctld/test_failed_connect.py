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

from main import DeviceService  # noqa: E402  (sys.path mutation above)

WORKER_EXIT_TIMEOUT_SECS = 2


class StubDriver:
    def __init__(self, fail_connect=False):
        self.calls = []
        self.fail_connect = fail_connect
        self.description = "Stub"
        self.address = None

    def connect(self):
        self.calls.append("connect")
        if self.fail_connect:
            raise OSError("device is not answering")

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


if __name__ == "__main__":
    unittest.main()
