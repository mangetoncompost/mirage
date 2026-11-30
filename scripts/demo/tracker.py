"""Stand-in tracker for the demo recording (demo.tape).

Answers every announce on 127.0.0.1 with swarm counts that are stable per
torrent, so the recording never contacts a real tracker.

Usage: python3 scripts/demo/tracker.py PORT
"""
import hashlib
import http.server
import sys
import urllib.parse


def bencode(d):
    out = b"d"
    for key in sorted(d):
        value = d[key]
        out += b"%d:%s" % (len(key), key.encode())
        out += b"i%de" % value if isinstance(value, int) else b"%d:%s" % (len(value), value)
    return out + b"e"


class Announce(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        query = urllib.parse.urlsplit(self.path).query
        raw = query.split("info_hash=", 1)[-1].split("&", 1)[0]
        h = int(hashlib.sha1(urllib.parse.unquote_to_bytes(raw)).hexdigest()[:6], 16)
        body = bencode({"complete": 40 + h % 900, "incomplete": 6 + h % 70,
                        "interval": 1800, "peers": b""})
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


http.server.ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), Announce).serve_forever()
