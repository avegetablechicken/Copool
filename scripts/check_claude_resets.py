#!/usr/bin/env python3
"""只读检查当前 Claude Code 登录的重置次数，输出可分享的脱敏 JSON。"""
import argparse
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
from datetime import datetime, timezone
from urllib.error import HTTPError
from urllib.request import HTTPRedirectHandler, ProxyHandler, Request, build_opener


# Same usage endpoint and clients as resources/proxyd-src/src/claude_api.rs.
OFFICIAL = "https://api.anthropic.com"
COPORT = "http://127.0.0.1:8787/anthropic"
USAGE = "/api/oauth/usage?cedar_ember=1"

def cli_version():
    program = shutil.which("claude") or Path.home() / ".local/bin/claude"
    try:
        result = subprocess.run([program, "--version"], capture_output=True, timeout=2, check=True)
        match = re.match(rb"^v?(\d+\.\d+\.\d+(?:[-+][a-zA-Z0-9.+-]+)?)(?:\s|$)", result.stdout.strip())
        if match:
            return match[1].decode("ascii")
    except (OSError, subprocess.SubprocessError):
        pass
    return "2.1.340"


AGENTS = {"legacy": "claude-code/2.1.69", "cli": f"claude-cli/{cli_version()} (external, cli)"}


def keychain_login(directory):
    service = "Claude Code-credentials"
    if directory:
        service += "-" + hashlib.sha256(directory.replace("\\", "/").encode()).hexdigest()[:8]
    user = os.environ.get("USER")
    for account in ([["-a", user], []] if user else [[]]):
        result = subprocess.run(
            ["/usr/bin/security", "find-generic-password", "-s", service, *account, "-w"],
            capture_output=True, timeout=60,
        )
        if result.returncode == 0:
            return result.stdout
        if result.returncode != 44:  # errSecItemNotFound. Never fall back after denial.
            raise SystemExit("无法读取当前 Claude Code 钥匙串条目，已停止。")
    return None


def active_login():
    # Read just Claude Code's current login, never Copool's account pool.
    config = os.environ.get("CLAUDE_CONFIG_DIR") or None
    default = Path.home() / ".claude"
    settings = (Path(config) if config else default) / "settings.json"
    env = {}
    if settings.exists():
        env = json.loads(settings.read_bytes()).get("env") or {}
    custom = "CLAUDE_CODE_CUSTOM_OAUTH_URL"
    # Only the exact local Coport route may receive the subscription login.
    # A path appended to this route can select a different upstream.
    configured = env.get(custom, os.environ.get(custom, "")).removesuffix("/")
    base = configured or OFFICIAL
    if base not in (OFFICIAL, COPORT):
        raise SystemExit("仅支持 Anthropic 官方接口和本机 Coport 的 /anthropic 路由，未发送凭据。")
    key = "CLAUDE_CODE_OAUTH_TOKEN"
    token = env.get(key, os.environ.get(key, "")).strip()
    if token:
        return key, token, base
    directory = os.environ.get("CLAUDE_SECURESTORAGE_CONFIG_DIR", config)
    # As in claude::Location, a local OAuth relay uses the file even on macOS.
    data = keychain_login(directory) if sys.platform == "darwin" and not configured else None
    source = "macOS Keychain"
    if data is None:
        source = ".credentials.json"
        data = ((Path(directory) if directory else default) / source).read_bytes()
    if re.fullmatch(rb"[0-9a-fA-F]+", data.strip()):
        data = bytes.fromhex(data.decode("ascii"))
    token = json.loads(data)["claudeAiOauth"]["accessToken"]
    if not isinstance(token, str) or not token.strip():
        raise SystemExit("当前 Claude Code 登录没有可用的 OAuth 访问令牌。")
    return source, token.strip(), base


def timestamp(value):
    if isinstance(value, str):
        date = datetime.fromisoformat(value.strip().replace("Z", "+00:00"))
        if date.tzinfo is None:
            date = date.replace(tzinfo=timezone.utc)
        return date.timestamp()
    if type(value) in (int, float):
        return value / 1000 if value > 10_000_000_000 else value
    raise ValueError


def reset_fields(block, now):
    """Return only reset metadata. Never include IDs, labels or raw response text."""
    if not isinstance(block, dict):
        return {"state": "invalid", "count": None}
    eligible = block.get("eligible")
    reason = block.get("ineligible_reason")
    if reason is not None:
        reason = reason.strip() if isinstance(reason, str) else ""
        if not re.fullmatch(r"[a-z][a-z0-9_]{0,63}", reason):
            reason = "unrecognized"
    grants = block.get("grants")
    result = {
        "eligible": eligible if isinstance(eligible, bool) else None,
        "ineligible_reason": reason,
        "grants": "missing" if "grants" not in block else "null" if grants is None else "invalid",
        "state": "unknown", "count": None,
    }
    if isinstance(grants, list):
        result["grants"] = len(grants)
    for field in ("resets_left_total", "available_count"):
        if type(block.get(field)) is int:
            result[field] = block[field]
    if eligible is False:
        if reason in ("surface", "cli_version"):
            result["state"] = "client_restricted"
        elif reason == "no_grant":
            result.update(state="confirmed", count=0)
        elif reason in ("plan", "account_ineligible"):
            result.update(state="account_ineligible", count=0)
        return result
    if eligible is not True or not isinstance(grants, list):
        return result
    details = result["details"] = []
    total = 0
    for grant in grants:
        if not isinstance(grant, dict):
            return result
        left = grant.get("resets_left")
        if isinstance(left, str) and re.fullmatch(r"[0-9]{1,9}", left):
            left = int(left)
        if isinstance(left, float) and left.is_integer():
            left = int(left)
        if type(left) is not int or left < 0:
            return result
        try:
            expired = grant.get("ends_at") is not None and timestamp(grant["ends_at"]) <= now
            future = grant.get("starts_at") is not None and timestamp(grant["starts_at"]) > now
        except (ValueError, OverflowError, OSError):
            return result
        paused = grant.get("paused", False)
        if not isinstance(paused, bool):
            return result
        detail = {"resets_left": left, "expired": expired, "future": future, "paused": paused}
        if isinstance(grant.get("usable_now"), bool):
            detail["usable_now"] = grant["usable_now"]
        details.append(detail)
        # A grant can be held even when it cannot be redeemed at this moment.
        if not (expired or future or paused):
            total += left
    result.update(state="confirmed", count=total)
    return result


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, *args):
        return None


def query(base, token, agent, openquota):
    url = base + USAGE + ("" if openquota else "&skip_spend=1")
    request = Request(url, headers={
        "User-Agent": AGENTS[agent], "Accept": "application/json", "anthropic-beta": "oauth-2025-04-20",
    })
    request.add_unredirected_header("Authorization", "Bearer " + token)
    result = {"agent": AGENTS[agent], "count": None}
    try:
        # Never forward a loopback HTTP request through a system or shell proxy.
        proxy = ProxyHandler({}) if base == COPORT else ProxyHandler()
        with build_opener(NoRedirect(), proxy).open(request, timeout=20) as response:
            result["http"] = response.status
            body = json.loads(response.read(1024 * 1024))
    except HTTPError as error:
        result.update(http=error.code, state="http_error")
        retry = error.headers.get("Retry-After", "")
        if re.fullmatch(r"[0-9]{1,9}", retry):
            result["retry_after_seconds"] = int(retry)
        error.close()
        return result
    except (OSError, http.client.HTTPException, ValueError) as error:
        return dict(result, state="request_failed", error=type(error).__name__)
    if not isinstance(body, dict):
        return dict(result, state="invalid")
    result["has_usage"] = any(isinstance(body.get(key), dict) for key in ("five_hour", "seven_day"))
    if "cedar_ember" not in body:
        return dict(result, state="missing")
    if body["cedar_ember"] is None:
        return dict(result, state="null")
    result.update(reset_fields(body["cedar_ember"], datetime.now(timezone.utc).timestamp()))
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--agent", choices=["both", *AGENTS], default="both",
                        help="默认先查 legacy，再查 cli。遇到 HTTP 错误停止。")
    parser.add_argument("--openquota", action="store_true", help="使用 OpenQuota 的常规查询参数，省略 skip_spend。")
    args = parser.parse_args()
    try:
        source, token, base = active_login()
    except (OSError, ValueError, TypeError, AttributeError, KeyError, subprocess.SubprocessError):
        raise SystemExit("无法读取当前 Claude Code 登录，请检查登录状态或配置目录。") from None
    checks = []
    for agent in (AGENTS if args.agent == "both" else [args.agent]):
        checks.append(query(base, token, agent, args.openquota))
        if checks[-1]["state"] in ("http_error", "request_failed"):
            break
    print(json.dumps({"source": source, "base": base, "skip_spend": not args.openquota, "checks": checks}, indent=2))


if __name__ == "__main__":
    main()
