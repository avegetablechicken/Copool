#!/usr/bin/env python3
"""只读对照当前 Codex 登录的用量摘要和重置券明细，保留零值、空值和缺失的区别。"""
import argparse
import http.client
import json
import os
from pathlib import Path
import ssl
import tomllib
from urllib.error import HTTPError
from urllib.request import HTTPRedirectHandler, HTTPSHandler, ProxyHandler, Request, build_opener


OFFICIAL = "https://chatgpt.com/backend-api"
COPORT = "https://127.0.0.1:8787/backend-api"


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, *args):
        return None


def connection(home):
    config_path = home / "config.toml"
    config = tomllib.loads(config_path.read_text(encoding="utf-8")) if config_path.exists() else {}
    base = config.get("chatgpt_base_url", OFFICIAL).rstrip("/")
    if base == "https://chatgpt.com":
        base = OFFICIAL
    if base not in (OFFICIAL, COPORT):
        raise SystemExit("仅支持官方地址或本机 Coport 的 HTTPS /backend-api 路由，未发送凭据。")
    if config.get("cli_auth_credentials_store", "file") != "file":
        raise SystemExit("当前登录未明确使用文件存储，未读取可能过期的 auth.json。")
    if base == OFFICIAL:
        return base, build_opener(NoRedirect())
    # Use Coport's CA only for the fixed local route. Keep TLS and hostname checks on.
    context = ssl.create_default_context()
    for cert in (
        "Library/Application Support/io.github.coport.gui/tls/ca.pem",
        "Library/Application Support/coport-rust/tls/ca.pem",
        ".local/share/coport-rust/tls/ca.pem",
    ):
        path = Path.home() / cert
        if path.is_file():
            context.load_verify_locations(cafile=str(path))
    return base, build_opener(NoRedirect(), ProxyHandler({}), HTTPSHandler(context=context))


def count_field(obj, key):
    if key not in obj:
        return "missing"
    value = obj[key]
    if value is None or type(value) is int:
        return value
    if isinstance(value, str) and value.isascii() and value.isdigit() and len(value) <= 9:
        return value  # Preserve a numeric string as received.
    return "invalid"


def summarize(body, detail):
    if not isinstance(body, dict):
        return {"state": "invalid"}
    if not detail and "rate_limit_reset_credits" not in body:
        return {"state": "missing"}
    block = body if detail else body["rate_limit_reset_credits"]
    if not isinstance(block, dict):
        return {"state": "null" if block is None else "invalid"}
    # Do not infer a count from the credit rows or print any row contents.
    result = {key: count_field(block, key) for key in (
        "available_count", "applicable_available_count", "total_earned_count"
    )}
    rows = block.get("credits")
    if isinstance(rows, list):
        result["credit_rows"] = len(rows)
        result["rows_marked_available"] = sum(
            isinstance(row, dict) and row.get("status") == "available" for row in rows
        )
    elif "credits" in block:
        result["credit_rows"] = None if rows is None else "invalid"
    return result


def read(opener, base, token, account, detail):
    path = "/wham/rate-limit-reset-credits" if detail else "/wham/usage"
    request = Request(base + path, headers={"Accept": "application/json"})
    request.add_unredirected_header("Authorization", "Bearer " + token)
    request.add_unredirected_header("ChatGPT-Account-Id", account)
    if detail:
        request.add_header("OpenAI-Beta", "codex-1")
        request.add_header("originator", "Codex Desktop")
    else:
        request.add_header("User-Agent", "codex-tools-swift/0.1")
    result = {}
    try:
        with opener.open(request, timeout=20) as response:
            result["http"] = response.status
            body = json.loads(response.read(1024 * 1024))
        result.update(summarize(body, detail))
    except HTTPError as error:
        result.update(http=error.code, state="http_error")
        error.close()
    except (OSError, http.client.HTTPException, ValueError) as error:
        cause = getattr(error, "reason", error)
        result.update(state="request_failed", error=type(cause).__name__)
    return result


def main():
    argparse.ArgumentParser(description=__doc__).parse_args()
    home = Path(os.environ.get("CODEX_HOME") or Path.home() / ".codex")
    try:
        base, opener = connection(home)
        auth = json.loads((home / "auth.json").read_bytes())
        if auth.get("auth_mode", "chatgpt") not in ("chatgpt", "chatgpt_auth_tokens"):
            raise SystemExit("当前 Codex 未使用 ChatGPT 登录。")
        token = auth["tokens"]["access_token"].strip()
        account = auth["tokens"]["account_id"].strip()
        if not token or not account:
            raise ValueError
    except (OSError, ValueError, KeyError, TypeError, AttributeError):
        raise SystemExit("请检查 Codex 配置、TLS 证书和当前 ChatGPT 登录文件。") from None
    usage = read(opener, base, token, account, False)
    result = {"base": base, "usage": usage}
    if usage.get("http") not in (401, 403, 429) and usage.get("http") is not None:
        result["detail"] = read(opener, base, token, account, True)
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
