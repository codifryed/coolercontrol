# SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
# SPDX-License-Identifier: GPL-3.0-or-later

"""Tests that a Kraken's status is read from a status report.

liquidctl takes the next report as the status, whatever it is. hidraw hands every opener a copy
of each report, so while another program talks to the cooler, the reply to its command can come
first. Read as a status, that is a wrong liquid temperature and a stopped pump.

These drive liquidctl's own drivers against a fake HID device; no USB hardware and no HTTP
layer are involved.
"""

import os
import sys
import unittest
from unittest import mock

from liquidctl.driver.kraken3 import KrakenX3, KrakenZ3
from liquidctl.error import Timeout

_THIS_DIR = os.path.dirname(os.path.abspath(__file__))
if _THIS_DIR not in sys.path:
    sys.path.insert(0, _THIS_DIR)

from main import (  # noqa: E402  (sys.path mutation above)
    _KRAKEN_MAX_FALLBACKS,
    _ConflictWatch,
    patch_kraken_status_read,
)

_ORIGINALS = [
    (driver_class, name, getattr(driver_class, name))
    for driver_class, name in (
        (KrakenX3, "_write"),
        (KrakenX3, "_get_status_directly"),
        (KrakenZ3, "_get_status_directly"),
    )
]


def _report(*prefix, **values):
    report = list(prefix) + [0] * (64 - len(prefix))
    for index, value in values.items():
        report[int(index[1:])] = value
    return report


# 26.2 °C and 1690 rpm.
_STATUS = _report(0x75, 0x01, b15=26, b16=2, b17=0x9A, b18=0x06, b19=60)
_STATUS_X3 = _report(0x75, 0x02, b15=26, b16=2, b17=0x9A, b18=0x06, b19=60)
_STATUS_UNKNOWN = _report(0x7A, 0x01, b15=26, b16=2, b17=0x9A, b18=0x06, b19=60)
_READINGS = [26.2, 1690]
# A Z53's reply to the LCD info query.
_LCD_INFO = _report(0x31, 0x01, b15=5, b16=45)

# Later than the queue is cleared, so the status read is what meets it.
_SOON = 5


class FakeKraken:
    """The HID handle. `in_flight` holds `(arrival_ms, report)` pairs in order of arrival.

    Reads advance `now_ms` rather than wait, and `monotonic` reads the same clock.
    """

    def __init__(self):
        self.in_flight = []
        self.now_ms = 0

    def monotonic(self):
        return self.now_ms / 1000

    def clear_enqueued_reports(self):
        while self.in_flight and self.in_flight[0][0] <= self.now_ms:
            self.in_flight.pop(0)

    def write(self, data):
        return len(data)

    def read(self, length, *, timeout=5000):
        if not isinstance(timeout, int) or timeout <= 0:
            raise ValueError(f"{timeout} is not a wait hidapi would bound")
        gives_up_ms = self.now_ms + timeout
        if not self.in_flight or self.in_flight[0][0] > gives_up_ms:
            self.now_ms = gives_up_ms
            raise Timeout()
        arrival_ms, report = self.in_flight.pop(0)
        self.now_ms = max(self.now_ms, arrival_ms)
        return report

    def arrive(self, *reports, after_ms=_SOON):
        self.in_flight += [(self.now_ms + after_ms, report) for report in reports]


def _temp_and_pump(status):
    return [value for _, value, _ in status[:2]]


class KrakenTestCase(unittest.TestCase):
    def setUp(self):
        self._unpatch()
        self.addCleanup(self._unpatch)

    @staticmethod
    def _unpatch():
        for driver_class, name, original in _ORIGINALS:
            setattr(driver_class, name, original)

    def _kraken(self, driver_class=KrakenZ3, patched=True, seen_status=True):
        self._unpatch()
        if patched:
            self.assertTrue(patch_kraken_status_read())
        driver = driver_class.__new__(driver_class)
        driver.device = FakeKraken()
        driver._hwmon = None
        driver._description = driver_class.__name__
        clock = mock.patch("main.time.monotonic", driver.device.monotonic)
        clock.start()
        self.addCleanup(clock.stop)
        if seen_status:
            driver.device.arrive(_STATUS)
            driver.get_status()
        return driver


class KrakenStatusReadTestCase(KrakenTestCase):
    def test_another_programs_reply_defeats_the_unpatched_driver(self):
        kraken = self._kraken(patched=False)
        kraken.device.arrive(_LCD_INFO, _STATUS)
        self.assertEqual(_temp_and_pump(kraken.get_status()), [9.5, 0])

    def test_another_programs_replies_are_skipped(self):
        for driver_class, status in ((KrakenZ3, _STATUS), (KrakenX3, _STATUS_X3)):
            # More than liquidctl's own twelve attempts, up to a full hidraw queue.
            for replies in (1, 63):
                with self.subTest(driver_class.__name__, replies=replies):
                    kraken = self._kraken(driver_class, seen_status=False)
                    kraken.device.arrive(*[_LCD_INFO] * replies, status)
                    self.assertEqual(_temp_and_pump(kraken.get_status()), _READINGS)

    def test_a_status_a_full_interval_after_another_reply_is_read(self):
        # The X models send their status unasked every 500 ms.
        kraken = self._kraken(KrakenX3)
        kraken.device.arrive(_LCD_INFO)
        kraken.device.arrive(_STATUS_X3, after_ms=_SOON + 500)
        self.assertEqual(_temp_and_pump(kraken.get_status()), _READINGS)

    def test_no_status_after_another_reply_fails_the_read_quickly(self):
        # A stuck read holds up the cooler's fan writes and the next poll's readings.
        for driver_class, limit_ms in ((KrakenZ3, 250), (KrakenX3, 750)):
            # The last reply arrives as the time runs out, which must not turn into an endless read.
            for later_ms in ((), (limit_ms // 2,), (limit_ms,)):
                with self.subTest(driver_class.__name__, later_ms=later_ms):
                    kraken = self._kraken(driver_class)
                    started_ms = kraken.device.now_ms
                    for at_ms in (0, *later_ms):
                        kraken.device.arrive(_LCD_INFO, after_ms=_SOON + at_ms)
                    with self.assertRaises(Timeout):
                        kraken.get_status()
                    took_ms = kraken.device.now_ms - started_ms
                    self.assertLessEqual(took_ms, _SOON + limit_ms)

    def test_a_silent_cooler_still_fails_the_read(self):
        for seen_status in (False, True):
            with self.subTest(seen_status=seen_status):
                with self.assertRaises(Timeout):
                    self._kraken(seen_status=seen_status).get_status()

    def test_a_model_with_another_status_id_keeps_its_readings(self):
        for driver_class in (KrakenZ3, KrakenX3):
            with self.subTest(driver_class.__name__):
                kraken = self._kraken(driver_class, seen_status=False)
                for _ in range(6):
                    kraken.device.now_ms += 10_000
                    kraken.device.arrive(_STATUS_UNKNOWN)
                    # Another program's reply, while the status is still being looked for.
                    kraken.device.arrive(_LCD_INFO, after_ms=100)
                    self.assertEqual(_temp_and_pump(kraken.get_status()), _READINGS)
                    self.assertFalse(kraken._cc_conflict.active)

    def _kraken_with_another_status_id(self, driver_class):
        """One polled until the search for a status is given up. Returns it and each poll's ms."""
        kraken = self._kraken(driver_class, seen_status=False)
        polls_ms = []
        for _ in range(_KRAKEN_MAX_FALLBACKS + 2):
            started_ms = kraken.device.now_ms
            kraken.device.arrive(_STATUS_UNKNOWN)
            self.assertEqual(_temp_and_pump(kraken.get_status()), _READINGS)
            polls_ms.append(kraken.device.now_ms - started_ms)
        return kraken, polls_ms

    def test_a_model_with_another_status_id_stops_waiting(self):
        for driver_class in (KrakenZ3, KrakenX3):
            with self.subTest(driver_class.__name__):
                _, polls_ms = self._kraken_with_another_status_id(driver_class)
                waited = [poll_ms > _SOON for poll_ms in polls_ms]
                self.assertEqual(waited, [True] * _KRAKEN_MAX_FALLBACKS + [False] * 2)

    def test_a_status_after_the_search_was_given_up_brings_it_back(self):
        for driver_class, status in ((KrakenZ3, _STATUS), (KrakenX3, _STATUS_X3)):
            with self.subTest(driver_class.__name__):
                kraken, _ = self._kraken_with_another_status_id(driver_class)
                kraken.device.arrive(status)
                kraken.get_status()
                for _ in range(_KRAKEN_MAX_FALLBACKS + 1):
                    kraken.device.arrive(_LCD_INFO)
                    with self.assertRaises(Timeout):
                        kraken.get_status()
                kraken.device.arrive(_LCD_INFO, status)
                self.assertEqual(_temp_and_pump(kraken.get_status()), _READINGS)

    def test_other_commands_still_read_the_next_report(self):
        kraken = self._kraken()
        kraken.device.arrive(_LCD_INFO)
        self.assertEqual(kraken._write_then_read([0x30, 0x01]), _LCD_INFO)


class KrakenConflictTestCase(KrakenTestCase):
    def _poll(
        self, kraken, *replies, after_secs=_ConflictWatch.COUNTS_AGAIN_AFTER_SECS
    ):
        kraken.device.now_ms += int(after_secs * 1000)
        kraken.device.arrive(*replies, _STATUS)
        kraken.get_status()
        return kraken._cc_conflict.active

    def test_a_program_that_keeps_sending_is_a_conflict_until_it_stops(self):
        kraken = self._kraken()
        actives = [self._poll(kraken, _LCD_INFO) for _ in range(4)]
        self.assertEqual(actives, [False, False, True, True])
        self.assertTrue(self._poll(kraken, after_secs=590))
        self.assertFalse(self._poll(kraken, after_secs=10))

    def test_a_late_reply_to_our_own_command_is_not_a_conflict(self):
        kraken = self._kraken()
        for _ in range(6):
            kraken.device.now_ms += 10_000
            kraken._write([0x38, 0x01, 0x04, 1])
            self.assertFalse(self._poll(kraken, _LCD_INFO, after_secs=0.05))

    def test_a_tool_that_runs_once_is_not_a_conflict(self):
        kraken = self._kraken()
        # Two seconds of replies.
        for _ in range(4):
            self.assertFalse(self._poll(kraken, _LCD_INFO, after_secs=0.5))

    def test_stray_replies_are_not_a_conflict(self):
        kraken = self._kraken()
        for _ in range(6):
            self.assertFalse(self._poll(kraken, _LCD_INFO, after_secs=31))


if __name__ == "__main__":
    unittest.main()
