# SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
# SPDX-License-Identifier: GPL-3.0-or-later

"""coolercontrold closes a request's connection when it times out, so liqctld's late reply
must end in one log line, not a retried 500 and two tracebacks."""

import logging
import os
import re
import socket
import sys
import unittest
from http import HTTPStatus
from types import SimpleNamespace

_THIS_DIR = os.path.dirname(os.path.abspath(__file__))
if _THIS_DIR not in sys.path:
    sys.path.insert(0, _THIS_DIR)

from main import HTTPHandler, dropped_reply_log  # noqa: E402  (sys.path mutation above)

SOCKET_TIMEOUT_SECS = 5
DROPPED_REPLY = re.compile(
    r"coolercontrold stopped waiting for GET /devices/2/status, so liqctld's reply was "
    r"dropped\. liqctld answered 2\.5s after reading the request\."
)


class StubDeviceService:
    def __init__(self, fail=False):
        self.fail = fail
        self.calls = 0

    def get_status(self, device_id):
        self.calls += 1
        if self.fail:
            raise RuntimeError("device is not answering")
        return []


class DroppedReplyLogTestCase(unittest.TestCase):
    def test_dropped_success_is_info_with_how_long_it_took(self):
        level, message = dropped_reply_log(
            HTTPStatus.OK, "GET", "/devices/2/status", 2.46, "[]"
        )
        self.assertEqual(level, logging.INFO)
        self.assertIsNotNone(DROPPED_REPLY.fullmatch(message), message)

    def test_dropped_error_is_warning_with_the_error_body(self):
        reply = '{"error": "RuntimeError: device is not answering"}'
        level, message = dropped_reply_log(
            HTTPStatus.INTERNAL_SERVER_ERROR, "GET", "/devices/2/status", 2.46, reply
        )
        self.assertEqual(level, logging.WARNING)
        self.assertIsNotNone(DROPPED_REPLY.match(message), message)
        self.assertTrue(message.endswith(f"It was error 500: {reply}"), message)

    def test_client_error_is_warning(self):
        level, _ = dropped_reply_log(
            HTTPStatus.BAD_REQUEST, "GET", "/devices/2/status", 0.0, ""
        )
        self.assertEqual(level, logging.WARNING)


class DroppedReplyHandlerTestCase(unittest.TestCase):
    def abandon_status_request(self, device_service):
        server_side, client_side = socket.socketpair(socket.AF_UNIX, socket.SOCK_STREAM)
        self.addCleanup(server_side.close)
        server_side.settimeout(SOCKET_TIMEOUT_SECS)
        client_side.sendall(b"GET /devices/2/status HTTP/1.1\r\n\r\n")
        client_side.close()
        server = SimpleNamespace(device_service=device_service, log_level=logging.INFO)
        HTTPHandler(server_side, "", server)

    def test_dropped_success_does_not_raise(self):
        device_service = StubDeviceService()
        self.abandon_status_request(device_service)
        self.assertEqual(device_service.calls, 1)

    def test_dropped_error_does_not_raise(self):
        device_service = StubDeviceService(fail=True)
        self.abandon_status_request(device_service)
        self.assertEqual(device_service.calls, 1)


if __name__ == "__main__":
    unittest.main()
