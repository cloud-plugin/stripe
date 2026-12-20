"""Exercise the private operator contract using a disposable Postgres only."""
from pathlib import Path
import json
import os
import subprocess
import secrets
import tempfile
from urllib.parse import urlparse, parse_qs
from urllib.request import Request, urlopen
from urllib.error import HTTPError

from webhook_inbox import ROOT, ACCOUNT, database, service, event, sign, status


def main():
    with tempfile.TemporaryDirectory() as tmp, database() as (sql, dsn):
        directory = Path(tmp)
        sql((ROOT / "sql/0002_billing.sql").read_text())
        sql((ROOT / "sql/0003_catalog.sql").read_text())
        sql((ROOT / "sql/0004_configuration.sql").read_text())
        sql("GRANT SELECT, INSERT ON stripe_inbox.configuration TO webhook;")
        sql("GRANT SELECT, INSERT ON stripe_inbox.products TO webhook;")
        sql("GRANT SELECT, INSERT, UPDATE ON stripe_inbox.connections, "
            "stripe_inbox.attempts, stripe_inbox.settings TO webhook;")
        if billing_source := os.environ.get("SPITZLI_BILLING_SOURCE"):
            sql((Path(billing_source) / "sql/0001_billing.sql").read_text())
            sql("GRANT USAGE ON SCHEMA billing TO webhook;"
                "GRANT SELECT, INSERT, UPDATE ON ALL TABLES IN SCHEMA billing TO webhook;")
            os.environ["SPITZLI_BILLING_SOURCE"] = str(Path(billing_source).resolve())
        token = secrets.token_hex(32)
        (directory / "operator").write_text(token)
        (directory / "operator").chmod(0o600)
        (directory / "api_key").write_text("sk_test_fixture")
        config = (ROOT / "manifests/stripe/config.example.yml").read_text()
        billing = "billing:" + config.split("billing:", 1)[1].replace(
            "/run/secrets/stripe", tmp).replace("acct_SANDBOX", ACCOUNT)
        (directory / "alternate_api_key").write_text("sk_test_alternate")
        (directory / "alternate_signer").write_text("whsec_alternate")
        billing += f"""
credential_sets:
  second:
    account: acct_secondary
    connected: false
    api_key_file: {directory / "alternate_api_key"}
    webhook_secret_file: {directory / "alternate_signer"}
"""
        with service(directory, dsn, billing=billing) as base:
            def call(path, expected, body=None, cookie=None, method=None):
                headers = {"Authorization": f"Bearer {token}", "Content-Type": "application/json"}
                if cookie:
                    headers["Cookie"] = cookie
                data = None if body is None else json.dumps(body).encode()
                try:
                    response = urlopen(Request(base + path, data, headers, method=method), timeout=4)
                except HTTPError as e:
                    response = e
                assert response.code == expected, (path.split("?")[0], response.code, expected)
                return response

            assert status(base + "/billing/status") == 401
            schema = json.load(call("/billing/describe", 200))
            assert "configuration_replace" in schema["actions"]
            assert "api_key_file" not in str(schema) and "operator_token_file" not in str(schema)
            assert "credentials" in schema["actions"]["configuration_replace"]["properties"]
            initial = json.load(call("/billing/status", 200))
            assert not initial["authorized"] and initial["connect"]
            assert token not in str(initial) and "sk_test_" not in str(initial)
            assert initial["settings"] == {"revision": 1, "checkout_enabled": False, "portal_enabled": False}
            assert initial["credential_sets"]["second"]["account"] == "acct_secondary"
            endpoint = "/billing/configuration"
            assert status(base + endpoint) == 401
            first = json.load(call(endpoint, 200))
            assert first["revision"] == 1 and first["credentials"] == "default"
            assert not any(key in str(first) for key in ["sk_test_", "whsec_", token, "_file", tmp])
            call(endpoint, 422, dict(first, api_key_file="/not-allowed"), method="PUT")
            call(endpoint, 422, dict(first, credentials="unknown"), method="PUT")
            call(endpoint, 422, dict(first, credentials="second"), method="PUT")
            call(endpoint, 422, dict(first, portal_return_url="http://example.test/"), method="PUT")
            call(endpoint, 409, dict(first, offers=[dict(first["offers"][0], unit_amount=999)]), method="PUT")
            call(endpoint, 409, dict(first, customers={"another": "cus_SANDBOX"}), method="PUT")
            revised = dict(first, customers={"10001":"cus_SANDBOX","10002":"cus_other"},
                offers=[dict(first["offers"][0],revision=2,unit_amount=999)],
                catalog=dict(first["catalog"],invoice_countries=["DE","AT"]),
                portal_return_url="https://example.test/portal",
                portal_configuration="bpc_alternative")
            second = json.load(call(endpoint, 200, revised, method="PUT"))
            assert second == dict(revised, revision=2)
            call(endpoint, 409, revised, method="PUT")
            alternate = dict(second, account="acct_secondary", credentials="second",
                             connect=None, customers={}, offers=[])
            third = json.load(call(endpoint, 200, alternate, method="PUT"))
            assert third["revision"] == 3
            body = event(account=ACCOUNT)
            assert status(base + "/webhooks/stripe", body, sign(body)) == 400
            direct = json.load(call("/billing/status", 200))
            assert direct["account"] == "acct_secondary"
            assert direct["authorized"] and not direct["connect"]
            assert direct["settings"] == initial["settings"]
            call("/billing/connect", 404, {})
            call("/billing/settings", 204, dict(direct["settings"], checkout_enabled=True))
            assert json.load(call("/billing/status", 200))["settings"]["checkout_enabled"]
            saved = json.load(call(endpoint, 200, dict(second, revision=3), method="PUT"))
            assert saved == dict(second, revision=4)
            restored = json.load(call("/billing/status", 200))
            assert restored["account"] == ACCOUNT and restored["connect"] and not restored["authorized"]
            assert restored["settings"] == initial["settings"]
            assert sql("SELECT count(*) FROM stripe_inbox.configuration") == "4"
            portal = {"billing_account": "10001", "attempt_key": "test_attempt_012345"}
            call("/billing/portal", 403, portal)
            settings = dict(initial["settings"], portal_enabled=True)
            call("/billing/settings", 204, settings)
            call("/billing/settings", 409, settings)
            call("/billing/portal", 409, portal)
            call("/billing/portal", 422, dict(portal, stripe_customer="cus_injected"))
            start = call("/billing/connect", 200, {})
            cookie = start.headers["Set-Cookie"]
            assert "HttpOnly" in cookie and "SameSite=Lax" in cookie and "Secure" in cookie
            url = urlparse(json.load(start)["url"])
            assert url.netloc == "connect.stripe.com" and url.path == "/oauth/authorize"
            values = parse_qs(url.query)
            assert values["scope"] == ["read_write"] and values["client_id"] == ["ca_SANDBOX"]
            callback = "/oauth/callback?error=access_denied&state=" + values["state"][0]
            call(callback, 400)
            call(callback, 403, cookie=cookie.split(";")[0])
            call(callback, 400, cookie=cookie.split(";")[0])
            for body, result in [(event(), 400), (event(account="acct_other"), 400),
                                 (event(account=ACCOUNT), 204)]:
                assert status(base + "/webhooks/stripe", body, sign(body)) == result
        with service(directory, dsn, billing=billing) as base:
            assert json.load(call(endpoint, 200)) == saved
            assert json.load(call("/billing/status", 200))["settings"]["revision"] == 2
            assert sql("SELECT count(*) FROM stripe_inbox.attempts;") == "0"
            if cloud := os.environ.get("SPITZLI_CLOUD_SOURCE"):
                subprocess.run(["bun", str(ROOT / "tests/cloud_operator.ts"), str(Path(cloud).resolve()), base, tmp], check=True)
                assert json.load(call("/billing/status", 200))["settings"]["checkout_enabled"]
        subprocess.run(["cargo", "test", "--offline", "--locked", "--lib", "sandbox_roundtrip", "--", "--ignored"], cwd=ROOT, check=True, env={**os.environ, "STRIPE_DISPOSABLE_FIXTURE": dsn})
    print("Operator settings, OAuth cancellation, replay, account binding and restart passed.")


if __name__ == "__main__":
    main()
