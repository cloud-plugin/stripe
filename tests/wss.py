"""Local WSS smoke test. Requires OpenSSL, websockets >= 15 and the inbox fixtures."""
import json
from pathlib import Path
import re
import secrets
import socket
import ssl
import subprocess
import tempfile

from websockets.exceptions import InvalidStatus
from websockets.sync.client import connect

from webhook_inbox import ROOT, database, service, status


def main():
    with tempfile.TemporaryDirectory() as tmp, database() as (sql, dsn):
        directory = Path(tmp)
        sql((ROOT / "sql/0002_billing.sql").read_text())
        sql((ROOT / "sql/0003_catalog.sql").read_text())
        sql((ROOT / "sql/0004_configuration.sql").read_text())
        sql("GRANT SELECT, INSERT ON stripe_inbox.configuration TO webhook;")
        sql("GRANT SELECT, INSERT, UPDATE ON stripe_inbox.connections, "
            "stripe_inbox.attempts, stripe_inbox.settings TO webhook;")
        token = secrets.token_hex(32)
        for name, value in [("operator", token), ("api_key", "sk_test_fixture")]:
            path = directory / name
            path.write_text(value)
            path.chmod(0o600)
        cert = directory / "cert.pem"
        key = directory / "key.pem"
        subprocess.run([
            "openssl", "req", "-x509", "-newkey", "ec",
            "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes", "-days", "1",
            "-subj", "/CN=localhost", "-addext", "subjectAltName=IP:127.0.0.1",
            "-keyout", str(key), "-out", str(cert),
        ], check=True, stderr=subprocess.PIPE)
        context = ssl.create_default_context(cafile=str(cert))
        config = f"""tls:
  listen: 127.0.0.1:0
  certificate_file: {cert}
  private_key_file: {key}
billing:
  api_key_file: {directory / "api_key"}
  operator_token_file: {directory / "operator"}
  portal_return_url: https://example.test/account
  customers: {{}}
  offers: []
"""
        with service(directory, dsn, billing=config) as base:
            log = (directory / "server.log").read_text()
            match = re.search(r"tls_address=127\.0\.0\.1:(\d+)", log)
            assert match, "TLS listener did not publish its local address"
            port = int(match[1])
            url = f"wss://127.0.0.1:{port}/billing/ws"
            options = dict(ssl=context, proxy=None, open_timeout=3, close_timeout=2)
            headers = {"Authorization": f"Bearer {token}"}
            for kwargs, expected in [({}, 401), ({"additional_headers": headers,
                                                  "origin": "https://example.test"}, 403)]:
                try:
                    with connect(url, **options, **kwargs):
                        raise AssertionError("Unexpected WebSocket upgrade")
                except InvalidStatus as error:
                    assert error.response.status_code == expected
            # One pending TLS handshake must not block other private clients.
            with socket.create_connection(("127.0.0.1", port), timeout=3), \
                    connect(url, additional_headers=headers, **options) as ws:
                assert status(base + "/readyz") == 204
                ws.send(json.dumps({"id": "1", "method": "status", "params": {}}))
                response = json.loads(ws.recv(timeout=3))
                assert response["id"] == "1"
                assert response["result"]["environment"] == "test"
                assert token not in str(response) and "sk_test_fixture" not in str(response)
                ws.send(json.dumps({"id": "2", "method":"configuration_get", "params":{}}))
                saved = json.loads(ws.recv(timeout=3))["result"]
                assert saved["revision"] == 1 and not any("file" in key for key in saved)
                saved["customers"] = {"10001":"cus_local"}
                ws.send(json.dumps({"id":"3", "method":"configuration_replace", "params":saved}))
                updated = json.loads(ws.recv(timeout=3))["result"]
                assert updated == dict(saved,revision=2)
                ws.send(json.dumps({"id":"4", "method":"configuration_replace", "params":saved}))
                assert json.loads(ws.recv(timeout=3))["error"]["status"] == 409
        billing_token = secrets.token_hex(32)
        (directory / "billing").write_text(billing_token)
        (directory / "billing").chmod(0o600)
        config += f"billing_service_token_file: {directory / 'billing'}\n"
        with service(directory, dsn, billing=config):
            log = (directory / "server.log").read_text()
            port = re.search(r"tls_address=127\.0\.0\.1:(\d+)", log)[1]
            for key, blocked, allowed in [(token,"cancel","status"),(billing_token,"configuration_get","cancel")]:
                credentials = {"Authorization": f"Bearer {key}"}
                with connect(f"wss://127.0.0.1:{port}/billing/ws",
                             additional_headers=credentials, **options) as ws:
                    ws.send(json.dumps({"id":"5","method":blocked,"params":{}}))
                    assert json.loads(ws.recv(timeout=3))["error"]["status"] == 403
                    ws.send(json.dumps({"id":"6","method":allowed,"params":{}}))
                    response = json.loads(ws.recv(timeout=3))
                    if key == token:
                        assert response["result"]["billing_managed"]
                    else:
                        assert response["error"]["status"] == 400  # authorized, incomplete request
    print("Verified local WSS, certificate, authorization, origin policy and parallel HTTP.")


if __name__ == "__main__":
    main()
