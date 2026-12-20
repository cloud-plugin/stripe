"""Extract Stripe Elements messages and compile the German PO for the browser."""
import gettext
import json
from pathlib import Path
import subprocess
import tempfile

root = Path(__file__).resolve().parent
def run(*args):
    subprocess.run(args, cwd=root, check=True)

with tempfile.TemporaryDirectory() as work:
    mo = Path(work) / "de.mo"
    run("xgettext", "--language=JavaScript", "--from-code=UTF-8", "--keyword=",
        "--keyword=gettext", "--no-wrap", "--omit-header",
        "-o", "stripe.pot", "../elements.mjs")
    pot = root / "stripe.pot"
    pot.write_text('msgid ""\nmsgstr ""\n"Content-Type: text/plain; charset=UTF-8\\n"\n\n' + pot.read_text())
    run("msgmerge", "--quiet", "--no-fuzzy-matching", "--no-wrap", "--update",
        "--backup=none", "de.po", "stripe.pot")
    run("msgfmt", "--check", "-o", mo, "de.po")
    run("msgcmp", "de.po", "stripe.pot")
    with mo.open("rb") as stream:
        translations = gettext.GNUTranslations(stream)
    keys = [json.loads(line[6:]) for line in (root / "stripe.pot").read_text().splitlines()
            if line.startswith("msgid ") and line != 'msgid ""']
    catalog = {key: translations.gettext(key) for key in keys}
    (root / "de.mjs").write_text("// Generated from de.po by compile.py.\nexport const de = "
        + json.dumps(catalog, ensure_ascii=False, indent=2) + ";\n")
