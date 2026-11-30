"""Build the throwaway home the demo recording runs in (demo.tape).

Writes a config, five torrents in the torrent folder (four of them already
downloaded, per a state file) and a sixth one to drop on the window. The
torrents describe nothing real: their pieces are made up, and they announce
to the stand-in tracker on 127.0.0.1.

Usage: python3 scripts/demo/setup.py DIR PORT
"""
import hashlib
import os
import sys

root, port = sys.argv[1], sys.argv[2]
home = f"{root}/home"


def bencode(x):
    if isinstance(x, int):
        return b"i%de" % x
    if isinstance(x, str):
        x = x.encode()
    if isinstance(x, bytes):
        return b"%d:%s" % (len(x), x)
    return b"d" + b"".join(bencode(k) + bencode(v) for k, v in sorted(x.items())) + b"e"


def torrent(name, size, folder):
    """Write NAME.torrent in FOLDER; return its info hash in hex."""
    piece = 4 * 1024 * 1024
    pieces = hashlib.sha256(name.encode()).digest()[:20] * ((size + piece - 1) // piece)
    info = {"length": size, "name": name, "piece length": piece, "pieces": pieces}
    meta = {"announce": f"http://127.0.0.1:{port}/announce", "info": info}
    with open(f"{folder}/{name}.torrent", "wb") as f:
        f.write(bencode(meta))
    return hashlib.sha1(bencode(info)).hexdigest()


# name, size in bytes, share already downloaded (None: complete)
LOADED = [
    ("ubuntu-24.04.3-desktop-amd64.iso", 6_345_887_744, None),
    ("debian-13.2.0-amd64-netinst.iso", 788_529_152, None),
    ("archlinux-2026.11.01-x86_64.iso", 1_449_132_032, None),
    ("Big.Buck.Bunny.2008.2160p.mkv", 3_881_013_248, None),
    ("Fedora-Workstation-Live-43.iso", 2_516_582_400, 0.64),
]
DROPPED = ("Sintel.2010.4K.mkv", 2_947_133_440)

folder = f"{home}/Downloads/Mirage"
for d in (folder, f"{home}/drop", f"{home}/.config/Mirage", f"{home}/.local/state/Mirage"):
    os.makedirs(d, exist_ok=True)

entries = []
for name, size, share in LOADED:
    h = torrent(name, size, folder)
    done = size if share is None else int(size * share)
    seeding = "true" if share is None else "false"
    entries.append(f'{{"info_hash":"{h}","length":{size},"downloaded":{done},"seeding":{seeding}}}')
torrent(*DROPPED, f"{home}/drop")

with open(f"{home}/.local/state/Mirage/state.json", "w") as f:
    f.write('{"version":2,"torrents":[\n' + ",\n".join(entries) + "\n]}")
with open(f"{home}/.config/Mirage/config.toml", "w") as f:
    f.write("min_upload_rate = 1048576\nmax_upload_rate = 7340032\nport = 51413\n")
