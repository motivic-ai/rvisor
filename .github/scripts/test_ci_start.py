import re
import unittest
from pathlib import Path

START = (Path(__file__).parents[1] / "modal/start.sh").read_text()


class StartScript(unittest.TestCase):
    def test_the_listener_waits_for_its_worker_as_long_as_the_gate_may_hold_it(self):
        gate, launch = START.split("\nGATE\n")[0], START.split("\nGATE\n")[1]
        held = re.search(r"for i in \$\(seq 1 (\d+)\); do", gate)
        waits = re.search(r"\bGITHUB_ACTIONS_RUNNER_CHANNEL_TIMEOUT=(\d+)\b", launch)
        self.assertEqual(waits[1], held[1])
        self.assertIn("sleep 1\n", gate)
        # The setting has to reach the listener's own environment.
        self.assertLess(launch.index("sudo -Hu runner env"), waits.start())
        self.assertLess(waits.start(), launch.index("Runner.Listener run"))


if __name__ == "__main__":
    unittest.main()
