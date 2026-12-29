"""Exercise the actual HTTP service and a disposable local PostgreSQL 19 instance."""

from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import hashlib
import hmac
import json
import os
from pathlib import Path
import re
import secrets
import subprocess
import tempfile
import time
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen

ROOT = Path(__file__).resolve().parents[1]
SECRET = b"whsec_webhook_fixture"
ACCOUNT = "acct_fixture"


def run(*args, **kwargs):
    return subprocess.check_output(args, text=True, **kwargs).strip()


def eventually(check):
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        try:
            return check()
        except (URLError, subprocess.CalledProcessError):
            time.sleep(0.1)
    raise RuntimeError("local fixture never became ready")


def status(url, data=None, signature=None):
    headers = {"Stripe-Signature": signature} if signature else {}
    try:
        with urlopen(Request(url, data, headers), timeout=5) as response:
            return response.status
    except HTTPError as error:
        return error.code


def event(event_id="evt_first", resource_id="in_first", **fields):
    payload = {
        "object": "event",
        "type": "invoice.paid",
        "id": event_id,
        "livemode": False,
        "data": {"object": {"object": "invoice", "id": resource_id}},
    }
    return json.dumps({**payload, **fields}).encode()


def sign(body, age=0):
    timestamp = int(time.time()) - age
    digest = hmac.new(SECRET, f"{timestamp}.".encode() + body, hashlib.sha256)
    return f"t={timestamp},v1={digest.hexdigest()}"


@contextmanager
def database():
    bootstrap_password = secrets.token_hex(18)
    inbox_password = secrets.token_hex(18)
    container = run(
        "docker", "run", "--rm", "-d", "--publish", "127.0.0.1::5432",
        "--env", "POSTGRES_PASSWORD", "postgres:19.0-alpine",
        env={**os.environ, "POSTGRES_PASSWORD": bootstrap_password},
    )
    try:
        port = run("docker", "port", container, "5432/tcp").rsplit(":", 1)[1]

        def sql(statement):
            return run(
                "docker", "exec", "-i", container, "psql", "-XAt", "-h", "127.0.0.1",
                "-U", "postgres", "-v", "ON_ERROR_STOP=1",
                input=statement, stderr=subprocess.PIPE,
            )

        eventually(lambda: sql("SELECT 1;"))
        sql((ROOT / "sql/0001_webhook_inbox.sql").read_text())
        sql(
            f"CREATE ROLE webhook LOGIN PASSWORD '{inbox_password}';"
            "GRANT USAGE ON SCHEMA stripe_inbox TO webhook;"
            "GRANT SELECT, INSERT ON stripe_inbox.incoming_events TO webhook;"
        )
        yield sql, f"postgresql://webhook:{inbox_password}@127.0.0.1:{port}/postgres"
    finally:
        subprocess.run(["docker", "stop", "-t", "5", container], check=True, stdout=subprocess.DEVNULL)


@contextmanager
def service(directory, dsn, account=ACCOUNT, billing=""):
    directory.joinpath("secret").write_bytes(SECRET + b"\n")
    directory.joinpath("secret").chmod(0o600)
    config = directory / "config.yml"
    config.write_text(
        f"listen: 127.0.0.1:0\nenvironment: test\nstripe_account: {account}\n"
        f"webhook_secret_file: {directory / 'secret'}\n{billing}"
    )
    log = directory / "server.log"
    with log.open("w") as stream:
        process = subprocess.Popen(
            [ROOT / "target/debug/spitzli-stripe-provider", config],
            env={**os.environ, "SPITZLI_STRIPE_INBOX_DSN": dsn, "NO_COLOR": "1"},
            stdout=stream, stderr=subprocess.STDOUT,
        )
        try:
            def base_url():
                match = re.search(r"address=127\.0\.0\.1:(\d+)", log.read_text())
                if match is None:
                    if process.poll() is not None:
                        raise RuntimeError(log.read_text())
                    raise URLError("adapter not listening yet")
                return f"http://127.0.0.1:{match[1]}"

            base = eventually(base_url)
            assert status(base + "/readyz") == 204
            yield base
        finally:
            process.terminate()
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()


def main():
    with tempfile.TemporaryDirectory() as tmp, database() as (sql, dsn):
        directory = Path(tmp)
        first = event()
        count = "SELECT count(*) FROM stripe_inbox.incoming_events;"
        with service(directory, dsn) as base:
            url = base + "/webhooks/stripe"
            assert status(url, first + b" ", sign(first)) == 400
            assert status(url, first, sign(first, age=301)) == 400
            for body in (event(livemode=True), event(account="acct_other"), event(context="acct_other")):
                assert status(url, body, sign(body)) == 400
            assert status(url, b"a" * (1024 * 1024 + 1), sign(first)) == 413
            assert sql(count) == "0"

            with ThreadPoolExecutor(max_workers=8) as executor:
                assert list(executor.map(lambda _: status(url, first, sign(first)), range(16))) == [204] * 16
            assert sql(count) == "1"
            contextual = event(context=ACCOUNT)
            assert status(url, contextual, sign(contextual)) == 204
            conflicting = event(resource_id="in_other")
            assert status(url, conflicting, sign(conflicting)) == 409
            skipped = event(event_id="evt_ignored", type="invoice.created")
            assert status(url, skipped, sign(skipped)) == 204
            assert sql(count) == "1"

            sql("REVOKE INSERT ON stripe_inbox.incoming_events FROM webhook;")
            assert status(base + "/readyz") == 503
            second = event(event_id="evt_second")
            assert status(url, second, sign(second)) == 503
            assert sql(count) == "1"
            sql("GRANT INSERT ON stripe_inbox.incoming_events TO webhook;")
            assert status(url, second, sign(second)) == 204
            assert sql(count) == "2"

        with service(directory, dsn) as base:
            assert status(base + "/webhooks/stripe", first, sign(first)) == 204
            assert sql(count) == "2"
    print("Stripe webhook HTTP and PostgreSQL inbox integration passed")


if __name__ == "__main__":
    main()
