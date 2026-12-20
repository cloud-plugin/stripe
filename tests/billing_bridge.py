"""Private host integration. Run via operator_billing.py with SPITZLI_BILLING_SOURCE."""
from contextlib import contextmanager, ExitStack
import hashlib
from types import SimpleNamespace
import json
import os
from pathlib import Path
import re
import secrets
import subprocess
import sys
import tempfile
from urllib.request import Request, urlopen

from webhook_inbox import eventually


@contextmanager
def billing(stripe_origin, stripe_token):
    source = Path(os.environ["SPITZLI_BILLING_SOURCE"])
    binary = source / "target/debug/cloud-plugin-billing"
    assert re.fullmatch(r"http://127\.0\.0\.1:[0-9]+", stripe_origin)
    token = secrets.token_hex(32)
    with tempfile.TemporaryDirectory() as temp:
        directory = Path(temp)
        for name, value in [("operator", token), ("gateway", secrets.token_hex(32)),
                            ("stripe", stripe_token)]:
            (directory / name).write_text(value)
            (directory / name).chmod(0o600)
        config = directory / "billing.yml"
        config.write_text(json.dumps({
            "listen": "127.0.0.1:0",
            "installation": "123",
            "operator_token_file": str(directory / "operator"),
            "gateway_token_file": str(directory / "gateway"),
            "providers": {"stripe": {"origin": stripe_origin,
                                      "token_file": str(directory / "stripe")}}
        }))
        log = directory / "billing.log"
        with log.open("w") as stream:
            server = subprocess.Popen(
                [binary, config], stdout=stream, stderr=subprocess.STDOUT,
                env={**os.environ, "BILLING_DSN": os.environ["STRIPE_DISPOSABLE_FIXTURE"],
                     "NO_COLOR": "1"})
            try:
                def address():
                    from urllib.error import URLError
                    if server.poll() is not None:
                        raise RuntimeError("billing fixture startup failed")
                    match = re.search(r"address=127\.0\.0\.1:(\d+)", log.read_text())
                    if not match:
                        raise URLError("billing service not ready")
                    return "http://127.0.0.1:" + match[1]
                yield eventually(address), token, directory
            finally:
                server.terminate()
                try:
                    server.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    server.kill()
                    server.wait()


def main():
    with ExitStack() as stack:
        origin, token, directory = stack.enter_context(billing(sys.argv[1], sys.stdin.read().strip()))
        def call(name, body):
            request = Request(origin + "/v1/billing/" + name, json.dumps(body).encode(),
                              {"Content-Type": "application/json",
                               "Authorization": "Bearer " + token})
            with urlopen(request, timeout=5) as response:
                return json.load(response)

        if os.environ.get("SPITZLI_CORE_E2E") == "1":
            source = Path(os.environ["SPITZLI_BILLING_SOURCE"]).resolve()
            sys.path.insert(0, str(source / "tests"))
            from core import database, migrate, operator

            def pin(path):
                return {"manifest": str(path), "sha256": hashlib.sha256(path.read_bytes()).hexdigest()}

            approvals = directory / "bindings.json"
            approvals.write_text(json.dumps({
                "billing": pin(source / "manifests/billing/plugin.yml"),
                "providers": {"stripe": {
                    **pin(Path(__file__).resolve().parents[1] / "manifests/stripe/plugin.yml"),
                    "capabilities": ["checkout", "reconcile", "portal", "cancel", "change_plan"]
                }}
            }))
            sql, _, admin = stack.enter_context(database(core=True))
            gateway = stack.enter_context(operator(directory, migrate(sql, admin),
                SimpleNamespace(base=origin, installation="123"), approvals))
            grant = {"subscription": "33", "scope": "project", "scope_id":"42", "account":"10001",
                     "offer": "basic", "offer_revision":1, "limits":{"seats":1}}
            policy = {"installation_id":"123","enabled":True,"grants":[grant],"actions":[
                "describe","configure","register_account","publish_offer","subscribe","checkout",
                "reconcile","entitlement","portal","cancel","change_plan","snapshot","audit"]}
            gateway("policy",policy,step="fresh",revision=0)
            assert gateway("describe", {})["available_providers"] == ["stripe"]

            def via_core(name, data):
                reply = gateway(name, data)
                if name == "entitlement":
                    decision = reply["result"]
                    if decision["granted"]:
                        assert decision["limits"] == {"seats":1}
                    else:
                        assert decision["limits"] == {}
                    # Existing assertions below check the active/inactive sequence.
                    decision["eligible"] = decision["granted"]
                return reply
            call = via_core

        revision = 0

        def write(action, data):
            nonlocal revision
            payload = {"expected_revision": revision,
                       "operation_id": f"billing_{action}_{revision:04d}", "data": data}
            if action == "checkout":
                payload["operation_id"] = "billing_checkout01" if data["subscription"] == "33" else "billing_checkout02"
            response = call(action, payload)
            assert response["revision"] == revision + 1
            revision = response["revision"]
            if action == "checkout":
                replay = call(action, payload)
                assert replay["revision"] == revision
                assert replay["result"] == {"id": response["result"]["id"], "replayed": True}
            return response["result"]

        write("configure", {"enabled": True, "providers": ["stripe"],
                            "invoice_terms_days": 14, "grace_days": 3})
        write("register_account", {"id": "10001", "scope": "project", "scope_id": "42",
                                   "currency": "eur", "country": "DE", "buyer_kind": "consumer"})
        write("publish_offer", {"id": "basic", "revision": 1, "name": "Basic", "trial_days": 0,
                                "limits": {"seats": 2},
                                "plan": {"version": 1, "currency": "eur", "interval": "month",
                                         "charges": [{"type": "recurring", "amount": 900}]},
                                "payment": {"provider": "stripe", "offer": "hosting", "revision": 1}})
        enrolled = write("subscribe", {"id": "33", "account": "10001",
                                       "tariff": {"offer": "basic", "revision": 1}, "seats": 1})
        assert not enrolled["eligible"] and not enrolled["limits"]
        subject = {"subscription": "33"}
        checkout = write("checkout", subject)
        assert checkout["id"] == "cs_test_billing"
        assert not call("entitlement", subject)["result"]["eligible"]
        # The local Stripe upstream supplies open, paid, then cancelled snapshots.
        assert not write("reconcile", subject)["eligible"]
        paid = write("reconcile", subject)
        assert paid["eligible"] and paid["limits"] == {"seats": 2}
        assert call("entitlement", subject)["result"]["eligible"]
        assert write("portal", subject)["id"] == "bps_fixture"
        scheduled = write("cancel", subject)
        assert scheduled == {"subscription_id": "sub_demo", "session_id": "cs_test_billing",
                             "billing_account": "10001", "cancel_at_period_end": True}
        assert call("entitlement", subject)["result"]["eligible"]
        assert not write("reconcile", subject)["eligible"]
        assert not call("entitlement", subject)["result"]["limits"]
        write("publish_offer", {"id":"pro","revision":1,"name":"Pro","trial_days":0,
                                "limits":{"seats":5},
                                "plan":{"version":1,"currency":"eur","interval":"month",
                                        "charges":[{"type":"recurring","amount":1500}]},
                                "payment":{"provider":"stripe","offer":"hosting_pro","revision":1}})
        write("subscribe", {"id":"34","account":"10001",
                            "tariff":{"offer":"basic","revision":1},"seats":1})
        switch = {"subscription":"34"}
        assert write("checkout",switch)["id"] == "cs_test_switch"
        assert write("reconcile",switch)["eligible"]
        selected = {"offer":"pro","revision":1}
        change = write("change_plan",dict(switch,tariff=selected,seats=1))
        assert change["scheduled"] and change["tariff"] == selected
        prior = write("reconcile",switch)
        assert prior["eligible"] and prior["limits"] == {"seats":2}
        # Provider has switched the item, but the latest paid invoice is still for Basic.
        waiting = write("reconcile",switch)
        assert not waiting["eligible"] and not waiting["limits"] and waiting["offer"] == "pro"
        upgraded = write("reconcile",switch)
        assert upgraded["eligible"] and upgraded["offer"] == "pro" and upgraded["limits"] == {"seats":5}
        print("Billing to Stripe adapter verified with open, paid, cancelled and repriced subscriptions.")


if __name__ == "__main__":
    main()
