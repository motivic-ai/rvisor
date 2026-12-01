import re
import unittest
from pathlib import Path

START = (Path(__file__).parents[1] / "modal/start.sh").read_text()


class StartScript(unittest.TestCase):
    def test_the_listener_outlasts_the_gate_that_holds_its_worker(self):
        gate, launch = START.split("\nGATE\n")
        held = re.search(r"^for \w+ in \$\(seq 1 (\d+)\); do$", gate, re.M)
        self.assertIsNotNone(held)
        self.assertIn("\n    sleep 1\n", gate)
        code = "\n".join(line for line in launch.splitlines() if not line.lstrip().startswith("#"))
        command = re.search(r"\bsudo\b.*?\benv (.*?) bash -c '[^']*Runner\.Listener run", code.replace("\\\n", " "))
        self.assertIsNotNone(command)
        # Only an argument of env reaches the listener's own environment.
        waits = [word.split("=")[1] for word in command[1].split()
                 if word.startswith("GITHUB_ACTIONS_RUNNER_CHANNEL_TIMEOUT=")]
        self.assertEqual(len(waits), 1)
        # The runner clamps the value to 30..300; the gate's passes each take a little over a second.
        self.assertLessEqual(int(held[1]) + 15, int(waits[0]))
        self.assertLessEqual(int(waits[0]), 300)


if __name__ == "__main__":
    unittest.main()
