"""Start the real setup-only process without Stripe credentials or database."""
import json, os, re, secrets, subprocess, tempfile
from pathlib import Path
from urllib.request import Request, urlopen
from urllib.error import URLError
from webhook_inbox import ROOT, eventually, status

with tempfile.TemporaryDirectory() as tmp:
    path=Path(tmp)/"token"
    value=secrets.token_hex(32)
    path.write_text(value)
    path.chmod(0o600)
    log=Path(tmp)/"test.log"
    with log.open("w") as out:
        proc=subprocess.Popen([ROOT/"target/debug/spitzli-stripe-provider","--setup-only"],
            stdout=out,stderr=subprocess.STDOUT,env={**os.environ,"NO_COLOR":"1",
              "STRIPE_SETUP_LISTEN":"127.0.0.1:0","STRIPE_SETUP_OPERATOR_FILE":str(path)})
        try:
            def address():
                match=re.search(r"address=127\.0\.0\.1:(\d+)",log.read_text())
                if not match:
                    raise URLError("starting")
                return "http://127.0.0.1:"+match[1]
            base=eventually(address)
            assert status(base+"/healthz")==204
            assert status(base+"/billing/status")==401
            assert status(base+"/billing/checkout",b"{}")==404
            assert status(base+"/webhooks/stripe",b"{}")==404
            with urlopen(Request(base+"/billing/status",headers={"Authorization":"Bearer "+value}),timeout=4) as response:
                assert json.load(response)=={"environment":"test","configured":False,"authorized":False}
        finally:
            proc.terminate()
            proc.wait(timeout=10)
print("Setup-only provider status and disabled routes passed.")
