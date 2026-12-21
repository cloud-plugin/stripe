"""Activate and rotate a sandbox using the real process and disposable Postgres.

No Stripe calls or external credentials. The process sees a fresh private directory
with synthetic credentials and a separate test database for each connection mode.
"""
import json
import os
import re
import secrets
import subprocess
import tempfile
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen
from urllib.parse import urlparse

from websockets.sync.client import connect

from webhook_inbox import ACCOUNT, ROOT, SECRET, database, eventually, event, sign, status


def exercise(oauth):
    with tempfile.TemporaryDirectory() as work, database() as (sql, dsn):
        directory = Path(work)
        for migration in sorted((ROOT / "sql").glob("000[2-4]*.sql")):
            sql(migration.read_text())
        sql("GRANT SELECT, INSERT ON stripe_inbox.configuration, stripe_inbox.products TO webhook;"
            "GRANT SELECT, INSERT, UPDATE ON stripe_inbox.settings, stripe_inbox.attempts,"
            " stripe_inbox.connections TO webhook;")
        operator = secrets.token_hex(32)
        channel = secrets.token_hex(32)
        env = {**os.environ, "NO_COLOR": "1", "STRIPE_SETUP_LISTEN": "127.0.0.1:0",
               "SPITZLI_STRIPE_INBOX_DSN": dsn}
        for name, value in (("STRIPE_SETUP_OPERATOR_FILE",operator),
                            ("SPITZLI_STRIPE_SERVICE_TOKEN_FILE",channel)):
            token = directory / name
            token.write_text(value)
            token.chmod(0o600)
            if name == "STRIPE_SETUP_OPERATOR_FILE" or oauth:
                env[name] = str(token)
            else:
                env.pop(name,None)
        live = directory / "current.json"
        env["SPITZLI_STRIPE_LIVE"] = str(live)

        def publish(data, mode=0o600):
            tmp = directory / "next"
            tmp.write_text(json.dumps(data))
            tmp.chmod(mode)
            os.replace(tmp, live)

        disabled = dict(configured=False,revision=0)
        publish(disabled)
        connect_profile = {"client_id":"ca_sandbox",
                           "redirect_uri":"https://console.example.eu/operator/plugins/stripe/connect/oauth/callback"}
        profile = dict(configured=True, revision=1, api_key="sk_test_fixture",
                       account=ACCOUNT, webhook_secret=SECRET.decode(),
                       portal_return_url="https://console.example.eu/account",
                       connect=connect_profile if oauth else None)
        log = directory / "provider.log"
        with log.open("w") as out:
            proc = subprocess.Popen([ROOT / "target/debug/spitzli-stripe-provider", "--setup-only"],
                                    env=env,stdout=out,stderr=subprocess.STDOUT)
            try:
                def address():
                    match=re.search(r"address=127\.0\.0\.1:(\d+)",log.read_text())
                    if not match:
                        raise URLError("starting")
                    return "http://127.0.0.1:"+match[1]
                base = eventually(address)

                def call(path="status", expected=200, token=operator, body=None, method=None):
                    headers={"Authorization":"Bearer "+token, "Content-Type":"application/json"}
                    raw = None if body is None else json.dumps(body).encode()
                    try:
                        r=urlopen(Request(base+"/billing/"+path,raw,headers,method=method),timeout=7)
                    except HTTPError as e:
                        r=e
                    assert r.code==expected,(path,r.code,expected)
                    payload=r.read()
                    assert not any(v in payload for v in [b"sk_test_",b"rk_test_",b"whsec_",operator.encode(),channel.encode()])
                    return json.loads(payload) if expected==200 else None

                assert status(base+"/healthz")==204
                assert call()==dict(environment="test",authorized=False,configured=False,bootstrap_revision=0)
                assert status(base+"/billing/status")==401
                assert status(base+"/webhooks/stripe",b"{}")==404
                live.unlink()
                call(expected=503)
                publish(profile,0o644)
                call(expected=503)
                target=directory/"redirect"
                live.rename(target)
                live.symlink_to(target)
                call(expected=503)
                for bad in (dict(api_key="sk_live_invalid"),dict(webhook_secret="invalid"),
                            dict(revision=0),dict(api_base="https://untrusted.example"),
                            dict(portal_return_url="http://insecure.example"),
                            dict(connect=dict(connect_profile,redirect_uri="https://different.example/plugins/stripe/connect/oauth/callback"))):
                    publish(dict(profile,**bad))
                    call(expected=503)
                assert sql("SELECT count(*) FROM stripe_inbox.configuration")=="0"
                publish(profile)
                with ThreadPoolExecutor(max_workers=4) as pool:
                    states=list(pool.map(lambda _:call(),range(5)))
                assert all(x["configured"] and x["bootstrap_revision"]==1 and x["billing_managed"] for x in states)
                assert all(x["authorized"]!=oauth and x["connect"]==oauth for x in states)
                assert status(base+"/readyz")==204
                assert not states[0]["settings"]["checkout_enabled"]
                assert not states[0]["settings"]["portal_enabled"]
                call("checkout",403,body={})
                call("configuration",403 if oauth else 401,token=channel)
                assert call("describe").get("actions")
                policy=call("configuration")
                assert policy["revision"]==1
                revised=call("configuration",body=dict(policy,customers={"10001":"cus_fixture"}),method="PUT")
                assert revised["revision"]==2
                if oauth:
                    assert urlparse(call("connect",body={})["url"]).hostname=="connect.stripe.com"
                else:
                    call("connect",404,body={})
                    body=event()
                    assert status(base+"/webhooks/stripe",body,sign(body))==204
                with connect(base.replace("http://","ws://")+"/billing/ws",
                             additional_headers={"Authorization":"Bearer "+operator}, proxy=None) as ws:
                    message=json.dumps({"id":"1","method":"status","params":{}})
                    ws.send(message)
                    assert json.loads(ws.recv(timeout=3))["result"]["bootstrap_revision"]==1
                    publish(dict(profile,revision=2,api_key="rk_test_rotated",webhook_secret="whsec_rotated"))
                    ws.send(message)
                    assert json.loads(ws.recv(timeout=3))["error"]["status"]==503
                assert call()["bootstrap_revision"]==2
                assert call("configuration")==revised
                if not oauth:
                    assert status(base+"/webhooks/stripe",body,sign(body))==400
                for bad in (dict(profile,revision=3,account="acct_unrelated"),profile,dict(configured=False,revision=2)):
                    publish(bad)
                    call(expected=503)
                publish(dict(disabled,revision=3))
                assert call()["configured"] is False
                call("configuration",404)
                publish(dict(profile,revision=4))
                assert call()["bootstrap_revision"]==4
                assert call("configuration")==revised
                assert sql("SELECT count(*) FROM stripe_inbox.configuration")=="2"
                assert not any(key in log.read_text() for key in ["sk_test_", "sk_live_", "rk_test_", "whsec_", operator, channel])
            finally:
                proc.terminate()
                proc.wait(timeout=10)


if __name__=="__main__":
    exercise(False)
    exercise(True)
    print("Sandbox provisioning, OAuth/direct mode, rotation, stale sockets, PostgreSQL policy and fail-closed checks passed.")
