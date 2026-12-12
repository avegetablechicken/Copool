"""Exercise the Codex read-only probe with a temporary login and fake upstream."""
import contextlib
import io
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch
from urllib.error import HTTPError

import check_codex_resets as probe


def reply(data):
    body = io.BytesIO(json.dumps(data).encode())
    body.status = 200
    return body


class CodexProbeTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.home = Path(temp.name)
        self.enterContext(patch.dict(os.environ, {"CODEX_HOME": temp.name}))
        self.enterContext(patch.object(Path, "home", return_value=self.home))
        self.enterContext(patch.object(sys, "argv", ["probe"]))
        self.opener = self.enterContext(patch.object(probe, "build_opener"))
        self.send = self.opener.return_value.open
        (self.home / "auth.json").write_text(json.dumps({
            "tokens": {"access_token": "private-token", "account_id": "private-account"}
        }))

    def run_probe(self):
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            probe.main()
        self.assertNotIn("private-", output.getvalue())
        return json.loads(output.getvalue())

    def test_keeps_each_count_separate_and_does_not_send_secrets_to_redirects(self):
        (self.home / "config.toml").write_text(f'chatgpt_base_url = "{probe.COPORT}/"\n')
        self.send.side_effect = [
            reply({"email": "private-email", "rate_limit_reset_credits": {
                "available_count": 3, "applicable_available_count": 0,
            }}),
            reply({"available_count": 2, "total_earned_count": 0,
                   "credits": [{"id": "private-row", "status": "available"}]}),
        ]
        data = self.run_probe()
        self.assertEqual(data["usage"]["available_count"], 3)
        self.assertEqual(data["usage"]["applicable_available_count"], 0)
        self.assertEqual(data["detail"]["available_count"], 2)
        self.assertEqual(data["detail"]["credit_rows"], 1)
        self.assertEqual(data["detail"]["total_earned_count"], 0)
        self.assertEqual(data["detail"]["applicable_available_count"], "missing")
        self.assertEqual(self.send.call_count, 2)
        for call, path in zip(self.send.call_args_list, ["usage", "rate-limit-reset-credits"]):
            request = call.args[0]
            self.assertEqual(request.full_url, probe.COPORT + "/wham/" + path)
            self.assertEqual(request.get_method(), "GET")
            self.assertEqual(request.unredirected_hdrs["Authorization"], "Bearer private-token")
        self.assertTrue(any(isinstance(h, probe.NoRedirect) for h in self.opener.call_args.args))

    def test_missing_null_and_zero_are_different(self):
        self.assertEqual(probe.summarize({}, False)["state"], "missing")
        self.assertEqual(probe.summarize({"rate_limit_reset_credits": None}, False)["state"], "null")
        self.send.side_effect = [
            reply({"rate_limit_reset_credits": {"available_count": None}}),
            reply({"available_count": 0, "credits": []}),
        ]
        data = self.run_probe()
        self.assertIsNone(data["usage"]["available_count"])
        self.assertEqual(data["detail"]["available_count"], 0)
        self.assertEqual(probe.count_field({}, "available_count"), "missing")
        self.assertEqual(probe.count_field({"x": "private-string"}, "x"), "invalid")
        self.assertEqual(probe.count_field({"x": False}, "x"), "invalid")

    def test_rate_limit_does_not_become_zero(self):
        self.send.side_effect = HTTPError(probe.OFFICIAL, 429, "private-error", {}, io.BytesIO())
        data = self.run_probe()
        self.assertEqual(data["usage"], {"http": 429, "state": "http_error"})
        self.assertEqual(self.send.call_count, 1)

    def test_rejects_other_origins_and_routes(self):
        for url in ["https://other.invalid", probe.COPORT + "/other", probe.OFFICIAL + "@other.invalid"]:
            (self.home / "config.toml").write_text(f'chatgpt_base_url = "{url}"\n')
            with self.assertRaises(SystemExit):
                self.run_probe()
        self.send.assert_not_called()


if __name__ == "__main__":
    unittest.main()
