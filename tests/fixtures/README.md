# Test torrents

Two small, valid `.torrent` files used by the test suite. They describe
generated content (the text `TorrentDeTestPourMirage ` repeated), never
shared anywhere.

| File | Layout | Size | Info hash |
|------|--------|------|-----------|
| `TorrentDeTestPourMirage.torrent` | single file, private, 3 trackers (HTTPS, UDP, WSS) | 1 MiB in 4 pieces | `3859c4f09198cf02c3eac1997d008e9c62c9964b` |
| `TorrentDeTestPourMirage-multifile.torrent` | 2 files in a folder, 1 HTTP tracker | 1,000,000 bytes in 16 pieces | `ccf59c68b0c2bcf8d6b9fbf9b1f00fc27ac678fc` |

The info hashes were computed with Python's `hashlib`, independently of
Mirage's own parser, so the tests check Mirage against an outside reference:

```
python3 -c "import hashlib,sys; d=open(sys.argv[1],'rb').read(); \
i=d.index(b'4:info')+6; print(hashlib.sha1(d[i:-1]).hexdigest())" FILE
```

(The `info` dictionary is the last key of both files, so it runs from after
`4:info` to the final `e`.)
