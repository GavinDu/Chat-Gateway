import importlib.util
import pathlib
import sys
import tempfile
import unittest
from unittest import mock

PATH = pathlib.Path(__file__).resolve().parent / "upgrade.py"
spec = importlib.util.spec_from_file_location("upgrade", PATH)
upgrade = importlib.util.module_from_spec(spec)
sys.modules["upgrade"] = upgrade
spec.loader.exec_module(upgrade)

ZERO = {"url": "http://v:1", "in_flight": 0, "requests": 0, "chat_ok": 0, "chat_failed": 0,
        "internal_errors": 0, "lost": 0}


def version(name, created, image, running=False):
    return {"Name": f"/{name}", "Created": created, "Image": image,
            "State": {"Running": running}, "Config": {"Labels": {}}}


class VerdictTests(unittest.TestCase):
    def reason(self, alive=True, failed_probes=0, **now):
        return upgrade.verdict(ZERO, {**ZERO, **now}, alive, failed_probes)

    def test_a_working_version_stays(self):
        self.assertIsNone(self.reason(requests=50, chat_ok=20))

    def test_provider_trouble_alone_does_not_undo_an_upgrade(self):
        self.assertIsNone(self.reason(requests=40, chat_ok=1, chat_failed=30))

    def test_signs_of_a_bad_version(self):
        self.assertEqual(self.reason(alive=False), "stopped_or_restarted")
        self.assertEqual(self.reason(failed_probes=3), "health_checks_fail")
        self.assertEqual(self.reason(requests=100, lost=1), "connections_lost")
        self.assertEqual(self.reason(requests=10, internal_errors=3), "internal_errors")
        self.assertIsNone(self.reason(requests=100, internal_errors=3))
        self.assertEqual(self.reason(requests=5, chat_failed=5), "no_chat_succeeds")

    def test_only_what_happened_since_the_switch_counts(self):
        before = {**ZERO, "requests": 9, "lost": 4, "chat_failed": 9}
        self.assertIsNone(upgrade.verdict(before, {**before, "requests": 10}, True, 0))


class VersionTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        state = mock.patch.object(upgrade, "STATE_DIR", pathlib.Path(directory.name))
        state.start()
        self.addCleanup(state.stop)

    def test_the_way_back_skips_versions_that_turned_out_bad(self):
        found = [version("active", "3", "sha256:c"), version("bad", "2", "sha256:b"),
                 version("good", "1", "sha256:a")]
        with mock.patch.object(upgrade, "versions", return_value=found), \
                mock.patch.object(upgrade, "image_commit", return_value="unknown"):
            self.assertEqual(upgrade.previous_version("active"), "bad")
            upgrade.remember_failure("sha256:b", upgrade.Stop(4, "connections_lost"))
            self.assertEqual(upgrade.previous_version("active"), "good")

    def test_cleaning_up_keeps_the_active_and_one_stopped_previous_version(self):
        found = [version("active", "4", "d", True), version("previous", "3", "c", True),
                 version("leftover", "2", "b", True), version("old", "1", "a")]
        with mock.patch.object(upgrade, "versions", return_value=found), \
                mock.patch.object(upgrade, "retire") as retire, \
                mock.patch.object(upgrade, "remove_version") as remove:
            upgrade.clean_up("active", "previous")
        self.assertEqual([call.args[0] for call in retire.call_args_list],
                         ["previous", "leftover"])
        self.assertEqual([call.args[0] for call in remove.call_args_list], ["leftover", "old"])

    def test_a_repair_job_uses_the_config_of_the_running_version(self):
        config = upgrade.STATE_DIR / "owner.yaml"
        config.write_text("x")
        entry = version("active", "1", "a", True)
        entry["Config"]["Labels"] = {"chat-gateway.config-source": str(config)}
        with mock.patch.object(upgrade, "versions", return_value=[entry]), \
                mock.patch.object(upgrade, "inspect", return_value=None), \
                mock.patch.object(upgrade, "ROOT", upgrade.STATE_DIR / "elsewhere"), \
                mock.patch.dict(upgrade.os.environ):
            upgrade.os.environ.pop("CHAT_GATEWAY_CONFIG", None)
            self.assertEqual(upgrade.config_file(), str(config))

    def test_two_upgrades_never_run_at_once(self):
        with upgrade.one_at_a_time():
            with self.assertRaises(upgrade.Stop) as stop:
                with upgrade.one_at_a_time():
                    self.fail("the second upgrade started")
        self.assertEqual(stop.exception.code, upgrade.CANNOT_START)


class SwitchTests(unittest.TestCase):
    OPTIONS = mock.Mock(watch=0, drain=0)

    def switch(self, watch):
        status = {"versions": {"old": {**ZERO, "chat_ok": 1}, "new": ZERO}}
        order = []
        with mock.patch.object(upgrade, "edge_status", return_value=status), \
                mock.patch.object(upgrade, "switch",
                                  side_effect=lambda name: order.append(name) or status), \
                mock.patch.object(upgrade, "watch", side_effect=watch), \
                mock.patch.object(upgrade, "retire",
                                  side_effect=lambda name, *_, **__: order.append(f"retire {name}") or 0):
            try:
                upgrade.switch_and_watch("new", "old", self.OPTIONS)
            finally:
                self.order = order

    def test_the_old_version_stops_only_after_the_watch(self):
        self.switch(None)
        self.assertEqual(self.order, ["new", "retire old"])

    def test_a_bad_version_gives_the_requests_back_before_it_stops(self):
        for code in (upgrade.ROLLED_BACK, upgrade.UNEXPECTED):
            with self.assertRaises(upgrade.Stop):
                self.switch(upgrade.Stop(code, "connections_lost"))
            self.assertEqual(self.order, ["new", "old", "retire new"])


if __name__ == "__main__":
    unittest.main()
