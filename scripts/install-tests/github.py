"""Stands in the place of github.com and of the host it sends the downloads to.

github.py CERTIFICATE KEY DIRECTORY

`/b-iurea/deceneo/releases/download/vX/FILE` is answered with a redirect to the
other host, which gives DIRECTORY/vX/FILE; `releases/latest/download/FILE` is of
the version in DIRECTORY/latest. DIRECTORY/cut says "FILE BYTES": that one is cut
there, although its length was promised whole. DIRECTORY/plain says "FILE": the
redirect for that one leads to http.
"""

import http.server
import pathlib
import ssl
import sys

certificate, key, directory = sys.argv[1:]
files = pathlib.Path(directory)
OTHER = "release-assets.githubusercontent.com"


class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        path = self.path.removeprefix("/b-iurea/deceneo/releases/")
        if self.headers["Host"] == "github.com":
            if path.startswith("latest/"):
                latest = (files / "latest").read_text().strip()
                path = path.replace("latest/download", f"download/v{latest}")
            plain = files / "plain"
            leads = plain.exists() and path.endswith("/" + plain.read_text().strip())
            scheme = "http" if leads else "https"
            self.send_response(302)
            self.send_header("Location", f"{scheme}://{OTHER}/{path.removeprefix('download/')}")
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        file = files / self.path.lstrip("/")
        if not file.is_file():
            self.send_error(404)
            return
        whole = file.read_bytes()
        cut = files / "cut"
        name, size = cut.read_text().split() if cut.exists() else ("", 0)
        part = whole[: int(size)] if name == file.name else whole
        self.send_response(200)
        self.send_header("Content-Length", str(len(whole)))
        self.end_headers()
        self.wfile.write(part)

    def log_message(self, *arguments):
        pass


server = http.server.ThreadingHTTPServer(("0.0.0.0", 443), Handler)
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain(certificate, key)
server.socket = context.wrap_socket(server.socket, server_side=True)
server.serve_forever()
