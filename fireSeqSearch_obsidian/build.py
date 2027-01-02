"""Bundle the shared, dependency-free panel for Obsidian's single-file plugin loader."""
import json
from pathlib import Path

here = Path(__file__).resolve().parent
shared = here.parent / "fireSeqSearch_logseq"
out = here / "dist" / "fireseqsearch"
out.mkdir(parents=True, exist_ok=True)
(out / "manifest.json").write_bytes((here / "manifest.json").read_bytes())
# The style lives in the view's shadow root. Nothing leaks into the editor.
css = (shared / "panel.css").read_text(encoding="utf-8") + (here / "theme.css").read_text(encoding="utf-8")
scripts = [shared / "panel.js", shared / "client.js", here / "index.js"]
(out / "main.js").write_text(
    "'use strict';\nconst PANEL_CSS = " + json.dumps(css) + ";\n"
    + "\n;\n".join(path.read_text(encoding="utf-8") for path in scripts),
    encoding="utf-8",
)
print(out)
