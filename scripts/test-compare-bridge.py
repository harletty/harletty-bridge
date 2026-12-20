"""Run with python3 scripts/test-compare-bridge.py PATH_TO_BRIDGE_BENCH_DTS (its fixture is a DTS stream)."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).with_name("compare-bridge.py")
FIXTURE = SCRIPT.parent.parent / "harletty/tests/fixtures/dts_core_tone_10f.dts"


class Comparison(unittest.TestCase):
    def compare(self, path, *flags, status):
        run = subprocess.run(
            [sys.executable, SCRIPT, "--iterations", "1", "--rounds", "1",
             *flags, BINARY, BINARY, path],
            env=dict(os.environ, HARLETTY_LOG="off"),
            capture_output=True, text=True,
        )
        self.assertNotIn(str(path), run.stdout + run.stderr)
        self.assertEqual(run.returncode, status)
        return json.loads(run.stdout)

    def test_same_frame_loss_on_both_sides(self):
        clean = self.compare(FIXTURE, status=0)
        self.assertTrue(clean["ok"])
        data = FIXTURE.read_bytes()
        frame = len(data) // 10
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "private-input.dts"
            for index in (2, 5):
                with self.subTest(index=index):
                    # Keep sync and header intact, damage only the audio.
                    damaged = bytearray(data)
                    start = frame * index + 16
                    damaged[start:start + frame - 16] = b"\xff" * (frame - 16)
                    path.write_bytes(damaged)
                    result = self.compare(path, status=1)
                    self.assertFalse(result["ok"])
                    self.assertEqual(result["differences"], [])
                    self.assertEqual(result["frames"], clean["frames"] - 1)
                    self.assertEqual(result["errors"], 0)
                    self.assertGreater(result["frame_diagnostics"], 0)

    def test_unreadable_input(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "private-input.dts"
            failure = self.compare(path, status=1)
            self.assertEqual(failure["index"], 1)
            self.assertEqual(failure["side"], "baseline")
            self.assertEqual(failure["exit_status"], 66)
            path.write_bytes(b"not a burst")
            failure = self.compare(path, "--iec61937", status=1)
            self.assertEqual(failure["exit_status"], 65)


if __name__ == "__main__":
    BINARY = sys.argv.pop(1)
    unittest.main()
