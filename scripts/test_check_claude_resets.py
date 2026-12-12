"""Offline checks using temporary Claude Code files, a fake Keychain and stub HTTP replies."""
import contextlib
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch
from urllib.error import HTTPError
from urllib.request import build_opener
from urllib.response import addinfourl

import check_claude_resets as probe


def reply(body):
    stream = io.BytesIO(json.dumps(body).encode())
    stream.status = 200
    return stream


class ProbeTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.login = b'{"claudeAiOauth":{"accessToken":"mock-token","refreshToken":"mock-refresh"}}'
        env = {"CLAUDE_CONFIG_DIR": temp.name, "USER": "mock-user", "HOME": temp.name}
        self.patch(patch.dict(os.environ, env, clear=True))
        self.patch(patch.object(sys, "platform", "darwin"))
        self.security = self.patch(patch.object(subprocess, "run"))
        self.security.return_value = subprocess.CompletedProcess([], 0, self.login.hex().encode())
        self.http = self.patch(patch.object(probe, "build_opener")).return_value.open

    def patch(self, mock):
        self.addCleanup(mock.stop)
        return mock.start()

    def run_probe(self, *args):
        output = io.StringIO()
        with patch.object(sys, "argv", ["probe", *args]), contextlib.redirect_stdout(output):
            probe.main()
        self.assertNotIn("mock-", output.getvalue())
        return json.loads(output.getvalue())

    def test_comparison_redacts_secrets_and_separates_empty_from_hidden(self):
        self.http.side_effect = [
            reply({"five_hour": {}, "cedar_ember": {
                "eligible": False, "ineligible_reason": "surface", "grants": [],
            }}),
            reply({"five_hour": {}, "cedar_ember": {
                "eligible": False, "ineligible_reason": "no_grant", "grants": [],
            }}),
        ]
        legacy, cli = self.run_probe()["checks"]
        self.assertIsNone(legacy["count"])
        self.assertEqual(legacy["state"], "client_restricted")
        self.assertEqual((cli["state"], cli["count"]), ("confirmed", 0))
        self.assertEqual(cli["ineligible_reason"], "no_grant")
        self.assertEqual(probe.reset_fields({"eligible": True, "grants": []}, 100)["count"], 0)
        self.assertEqual(self.security.call_count, 1)
        for call, agent in zip(self.http.call_args_list, probe.AGENTS.values()):
            request = call.args[0]
            self.assertEqual(request.get_method(), "GET")
            self.assertEqual(request.full_url, probe.OFFICIAL + probe.USAGE + "&skip_spend=1")
            self.assertEqual(request.get_header("User-agent"), agent)
            self.assertEqual(request.unredirected_hdrs["Authorization"], "Bearer mock-token")

    def test_counts_held_grants_even_if_unusable_now(self):
        block = {"eligible": True, "grants": [
            {"resets_left": 2, "usable_now": False, "id": "mock-id", "label": "mock-label"},
            {"resets_left": 1, "ends_at": "2021-01-01T00:00:00Z"},
            {"resets_left": 1, "starts_at": "2099-01-01T00:00:00Z"},
            {"resets_left": 1, "paused": True},
        ]}
        self.http.return_value = reply({"cedar_ember": block, "email": "mock-email"})
        result = self.run_probe("--openquota", "--agent", "cli")
        self.assertEqual(result["checks"][0]["count"], 2)
        self.assertEqual(self.http.call_args.args[0].full_url, probe.OFFICIAL + probe.USAGE)

    def test_no_guessed_zero_for_incomplete_or_unknown_responses(self):
        for body in [{}, {"cedar_ember": None}, {"cedar_ember": {"eligible": True}},
                     {"cedar_ember": {"eligible": True, "grants": [{}]}},
                     {"cedar_ember": {"eligible": False, "ineligible_reason": "mock-secret"}}]:
            self.http.return_value = reply(body)
            self.assertIsNone(self.run_probe("--agent", "cli")["checks"][0]["count"])
        for reason in ("plan", "account_ineligible"):
            block = {"eligible": False, "ineligible_reason": reason}
            self.assertEqual(probe.reset_fields(block, 100)["count"], 0)

    def test_rate_limit_stops_without_retry_or_error_body(self):
        self.http.side_effect = HTTPError(probe.OFFICIAL + probe.USAGE, 429, "mock-message", {"Retry-After": "45"},
                                          io.BytesIO(b"mock-body"))
        result = self.run_probe()["checks"]
        self.assertEqual(len(result), 1)
        self.assertEqual(result[0]["retry_after_seconds"], 45)
        self.assertIsNone(result[0]["count"])

    def test_redirect_is_not_followed(self):
        response = addinfourl(io.BytesIO(), {"location": "https://example.invalid"}, probe.OFFICIAL + probe.USAGE, 302)
        response.msg = "Found"
        self.patch(patch.object(probe, "build_opener", build_opener))
        self.patch(patch("urllib.request.getproxies", return_value={}))
        send = self.patch(patch("urllib.request.HTTPSHandler.https_open", return_value=response))
        result = self.run_probe()["checks"]
        self.assertEqual(result[0]["http"], 302)
        self.assertEqual(send.call_count, 1)

    def test_invalid_reply_does_not_print_raw_body(self):
        stream = io.BytesIO(b"mock-private-response")
        stream.status = 200
        self.http.return_value = stream
        result = self.run_probe()["checks"][0]
        self.assertEqual(result["state"], "request_failed")
        self.assertIsNone(result["count"])

    def test_missing_keychain_uses_scoped_file_but_denial_stops(self):
        (self.root / ".credentials.json").write_bytes(self.login)
        self.security.return_value = subprocess.CompletedProcess([], 44)
        self.assertEqual(probe.active_login(), (".credentials.json", "mock-token", probe.OFFICIAL))
        self.security.return_value = subprocess.CompletedProcess([], 1)
        with self.assertRaises(SystemExit):
            probe.active_login()

    def test_coport_uses_live_file_and_bypasses_system_proxy(self):
        env = {"CLAUDE_CODE_CUSTOM_OAUTH_URL": "http://127.0.0.1:8787/anthropic/"}
        (self.root / "settings.json").write_text(json.dumps({"env": env}))
        (self.root / ".credentials.json").write_bytes(self.login)
        self.patch(patch.object(probe, "build_opener", build_opener))
        proxies = self.patch(patch("urllib.request.getproxies", return_value={"http": "http://example.invalid"}))
        send = self.patch(patch("urllib.request.HTTPHandler.http_open"))
        body = b'{"cedar_ember":{"eligible":true,"grants":[]}}'
        send.return_value = addinfourl(io.BytesIO(body), {}, probe.COPORT + probe.USAGE, 200)
        send.return_value.msg = "OK"
        result = self.run_probe("--agent", "cli")
        self.assertEqual(result["source"], ".credentials.json")
        self.assertEqual(result["checks"][0]["count"], 0)
        request = send.call_args.args[0]
        self.assertEqual(request.full_url, "http://127.0.0.1:8787/anthropic/api/oauth/usage?cedar_ember=1&skip_spend=1")
        self.assertEqual(request.get_header("Authorization"), "Bearer mock-token")
        self.security.assert_not_called()
        proxies.assert_not_called()

    def test_local_relay_never_falls_back_to_a_different_login(self):
        os.environ["CLAUDE_CODE_CUSTOM_OAUTH_URL"] = probe.COPORT
        with self.assertRaises(SystemExit):
            self.run_probe()
        self.security.assert_not_called()
        self.http.assert_not_called()

    def test_environment_token_and_refusal_of_other_routes(self):
        os.environ["CLAUDE_CODE_OAUTH_TOKEN"] = "mock-env"
        self.assertEqual(probe.active_login()[1], "mock-env")
        for base in ["https://example.invalid", probe.COPORT + "/https://example.invalid",
                     probe.COPORT + "?target=other", "http://127.0.0.1:8787@other.invalid/anthropic"]:
            os.environ["CLAUDE_CODE_CUSTOM_OAUTH_URL"] = base
            with self.assertRaises(SystemExit):
                self.run_probe()
        self.security.assert_not_called()
        self.http.assert_not_called()


if __name__ == "__main__":
    unittest.main()
