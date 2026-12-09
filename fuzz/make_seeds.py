"""Builds the starting corpus for the fuzz targets from the repository's test data.

Usage (from the repository root): python3 fuzz/make_seeds.py [extra.mp4 ...]
Extra MP4 files (AAC-LC or HE-AAC) add raw AAC frame seeds; needs ffmpeg for them.
Output: fuzz/corpus/<target>/ (not committed).
"""
import glob
import hashlib
import json
import os
import struct
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OUT = os.path.join(ROOT, "fuzz", "corpus")
MEDIA = os.path.join(ROOT, "crates", "rl-media", "tests", "data")
DAVE = os.path.join(ROOT, "crates", "rl-dave", "tests", "data")


def put(target, data):
    d = os.path.join(OUT, target)
    os.makedirs(d, exist_ok=True)
    name = hashlib.sha1(data).hexdigest()
    with open(os.path.join(d, name), "wb") as f:
        f.write(data)


def read(path):
    with open(path, "rb") as f:
        return f.read()


def media():
    for path in glob.glob(os.path.join(MEDIA, "*.webm")):
        for chunk in (0x01, 0x10, 0xFF):
            put("webm", bytes([chunk]) + read(path))
    for path in glob.glob(os.path.join(MEDIA, "*.mp4")):
        put("mp4_aac", read(path))
    for path in glob.glob(os.path.join(MEDIA, "*.opus")):
        put("ogg", read(path))


def adts_frames(path, limit=48):
    """(asc, frames) from an MP4 via ffmpeg's ADTS output; the ASC is rebuilt from the header."""
    with tempfile.TemporaryDirectory() as tmp:
        out = os.path.join(tmp, "a.aac")
        subprocess.run(
            ["ffmpeg", "-v", "error", "-i", path, "-map", "0:a:0", "-c", "copy", "-f", "adts", out],
            check=True,
        )
        data = read(out)
    frames, asc, k = [], None, 0
    while k + 7 <= len(data) and len(frames) < limit:
        h = data[k : k + 7]
        if h[0] != 0xFF or h[1] & 0xF0 != 0xF0:
            break
        length = ((h[3] & 3) << 11) | (h[4] << 3) | (h[5] >> 5)
        header = 7 if h[1] & 1 else 9
        if asc is None:
            aot = (h[2] >> 6) + 1
            rate = (h[2] >> 2) & 0xF
            channels = ((h[2] & 1) << 2) | (h[3] >> 6)
            v = (aot << 11) | (rate << 7) | (channels << 3)
            asc = struct.pack(">H", v)
        frames.append(data[k + header : k + length])
        k += length
    return asc, frames


def aac(paths):
    for path in paths:
        asc, frames = adts_frames(path)
        body = b"".join(struct.pack("<H", len(f)) + f for f in frames)
        put("aac", bytes([len(asc)]) + asc + body)
        # Explicit HE-AAC signalling of the same stream (AOT 5, output rate index - 3).
        rate = ((asc[0] & 7) << 1) | (asc[1] >> 7)
        channels = (asc[1] >> 3) & 0xF
        if rate >= 3:
            bits = (5 << 27) | (rate << 23) | (channels << 19) | ((rate - 3) << 15) | (2 << 10)
            he = struct.pack(">I", bits)
            put("aac", bytes([len(he)]) + he + body)


# MLS test vector fields → mls target type index (see fuzz_targets/mls.rs).
MLS_FIELDS = {
    "welcome": 0,
    "commit": 0,
    "proposal": 0,
    "key_package": 0,
    "ratchet_tree": 10,
    "tree": 10,
    "tree_before": 10,
    "tree_after": 10,
    "update_path": 9,
    "group_context": 8,
}


def dave():
    op25 = bytes.fromhex(read(os.path.join(DAVE, "op25.hex")).decode().strip())
    op27 = bytes.fromhex(read(os.path.join(DAVE, "op27.hex")).decode().strip())
    put("mls", bytes([7]) + op25)
    put("mls", bytes([13]) + op27)
    put("dave_session", bytes([0]) + struct.pack("<H", len(op25)) + op25)
    put(
        "dave_session",
        bytes([0]) + struct.pack("<H", len(op25)) + op25 + bytes([1]) + struct.pack("<H", len(op27)) + op27,
    )
    seen = 0

    def walk(x):
        nonlocal seen
        if isinstance(x, dict):
            for k, v in x.items():
                if isinstance(v, str) and k in MLS_FIELDS and seen < 400:
                    try:
                        b = bytes.fromhex(v)
                    except ValueError:
                        continue
                    put("mls", bytes([MLS_FIELDS[k]]) + b)
                    seen += 1
                else:
                    walk(v)
        elif isinstance(x, list):
            for v in x:
                walk(v)

    for path in glob.glob(os.path.join(DAVE, "mls", "*.json")):
        with open(path, encoding="utf-8") as f:
            walk(json.load(f))


if __name__ == "__main__":
    media()
    dave()
    aac(sys.argv[1:])
    for t in sorted(os.listdir(OUT)):
        print(t, len(os.listdir(os.path.join(OUT, t))))
