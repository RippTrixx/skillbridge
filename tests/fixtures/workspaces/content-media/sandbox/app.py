"""Shorts Studio: the live program this cartridge runs inside its sandbox.

Python standard library only. Serves on $PORT, writes results to $OUT_DIR.
All links are relative, so it works under any URL prefix ($DOS_BASE_PATH).
Simulated renders (no FFmpeg needed): each clip is saved as a small JSON
cut sheet you keep when you eject.
"""
import html
import json
import os
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs

PORT = int(os.environ.get("PORT", "7860"))
OUT = os.environ.get("OUT_DIR", "out")
os.makedirs(OUT, exist_ok=True)

CSS = """
body{margin:0;background:#0d131b;color:#f1f5f9;font:14px system-ui,sans-serif}
main{max-width:980px;margin:0 auto;padding:22px}
h1{font-size:20px;margin:0 0 4px} p.m{color:#94a3b8;margin:0 0 18px}
form{display:flex;gap:8px;margin-bottom:18px;flex-wrap:wrap}
input{flex:1;min-width:220px;background:#111720;border:1px solid #1e293b;color:#f1f5f9;border-radius:9px;padding:10px}
button{background:#06b6d4;color:#04121a;border:0;border-radius:9px;padding:10px 16px;font-weight:700;cursor:pointer}
.grid{display:grid;grid-template-columns:repeat(auto-fill,minmax(210px,1fr));gap:12px}
.c{background:#111720;border:1px solid #1e293b;border-radius:12px;padding:12px}
.th{height:150px;border-radius:8px;background:linear-gradient(180deg,#1b3442,#101a24);margin-bottom:10px;display:flex;align-items:center;justify-content:center;color:#94a3b8;font-size:12px}
.t{font-weight:600} .k{font-family:ui-monospace,monospace;color:#94a3b8;font-size:12px}
.ok{color:#10b981;font-size:12px}
"""


def clips():
    out = []
    for name in sorted(os.listdir(OUT)):
        if name.endswith(".json"):
            try:
                with open(os.path.join(OUT, name)) as f:
                    out.append(json.load(f))
            except Exception:
                pass
    return out


def page():
    cards = "".join(
        f'<div class="c"><div class="th">9:16 preview</div><div class="t">{html.escape(c["title"])}</div>'
        f'<div class="k">{c["start"]} &rarr; {c["end"]}</div><div class="ok">Rendered &middot; kept on eject</div></div>'
        for c in clips()
    ) or '<p class="m">No Shorts yet. Paste a video link and press Make Shorts.</p>'
    return f"""<!doctype html><html><head><meta charset="utf-8"><title>Shorts Studio</title><style>{CSS}</style></head>
<body><main><h1>Shorts Studio</h1><p class="m">Running live inside this cartridge's sandbox. Results land in /out.</p>
<form method="post" action="make"><input name="url" placeholder="YouTube link" required/><button>Make Shorts</button></form>
<div class="grid">{cards}</div></main></body></html>"""


HOOKS = ["The 3am border run", "Why nobody tells you this", "Last train out"]


class H(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def send(self, code, body, ctype="text/html; charset=utf-8", extra=None):
        data = body.encode()
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(data)))
        for k, v in (extra or {}).items():
            self.send_header(k, v)
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        if self.path.split("?")[0] in ("/", "/index.html"):
            return self.send(200, page())
        if self.path.startswith("/api/clips"):
            return self.send(200, json.dumps(clips()), "application/json")
        self.send(404, "not found", "text/plain")

    def do_POST(self):
        n = int(self.headers.get("Content-Length") or 0)
        form = parse_qs(self.rfile.read(n).decode())
        url = (form.get("url") or [""])[0][:500]
        base = len(clips())
        for i, hook in enumerate(HOOKS):
            s = 41 + (base + i) * 197
            clip = {"title": hook, "source": url, "start": f"{s//60:02d}:{s%60:02d}", "end": f"{(s+38)//60:02d}:{(s+38)%60:02d}", "ratio": "9:16", "made": int(time.time())}
            with open(os.path.join(OUT, f"short-{base+i+1:02d}.json"), "w") as f:
                json.dump(clip, f, indent=2)
        # Relative redirect keeps the URL prefix.
        self.send(303, "", extra={"Location": "./"})


if __name__ == "__main__":
    ThreadingHTTPServer(("0.0.0.0", PORT), H).serve_forever()
