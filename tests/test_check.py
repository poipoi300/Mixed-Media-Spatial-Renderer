import contextlib
import io
import sys
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "scripts"))
import check


def run(*arguments: str, failing: str) -> tuple[int, int, str]:
    """The exit code, how many checks ran and the output, when `failing` fails."""
    ran = []

    def step(name: str):
        return (name, lambda _: [[sys.executable, "-c", f"raise SystemExit({int(name == failing)})"]])

    def record(command, cwd):
        ran.append(command)
        return mock.Mock(returncode=int("(1)" in command[-1]))

    checks = {name: step(name) for name in ("one", "two", "three")}
    output = io.StringIO()
    with (
        mock.patch.object(check, "CHECKS", checks),
        mock.patch.object(check.subprocess, "run", record),
        mock.patch.object(sys, "argv", ["check.py", *arguments]),
        contextlib.redirect_stdout(output),
    ):
        code = check.main()
    return code, len(ran), output.getvalue()


class CheckTests(unittest.TestCase):
    def test_stops_at_the_first_failure(self):
        code, ran, output = run(failing="one")
        self.assertEqual((code, ran), (1, 1))
        self.assertRegex(output, r"two +not run")

    def test_keep_going_runs_the_rest_and_still_fails(self):
        code, ran, output = run("--keep-going", failing="one")
        self.assertEqual((code, ran), (1, 3))
        self.assertRegex(output, r"one +FAILED")
        self.assertRegex(output, r"three +passed")
        self.assertIn("scripts/check.py one", output)

    def test_passes_when_nothing_fails(self):
        self.assertEqual(run("--keep-going", failing="")[:2], (0, 3))


if __name__ == "__main__":
    unittest.main()
