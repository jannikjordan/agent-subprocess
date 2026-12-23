"""Synthetic stills and a recording launcher for the live image input rows."""

import itertools
import random
import struct
import zlib

# Only digits that stay distinct in dot matrix form, so a wrong answer is not a
# reading slip. Each is five dots wide and seven high, one hexadecimal byte per line.
GLYPHS = {
    "1": bytes.fromhex("040C040404040E"),
    "2": bytes.fromhex("0E11010204081F"),
    "3": bytes.fromhex("1F02040201110E"),
    "4": bytes.fromhex("02060A121F0202"),
    "7": bytes.fromhex("1F010204080808"),
}


def bitmap(code: str) -> list[list[bool]]:
    """Draw the digits, one cell per dot, with a margin of two cells."""
    gap = [False, False]
    rows = []
    for line in range(7):
        row = [*gap]
        for digit in code:
            row += [GLYPHS[digit][line] >> bit & 1 == 1 for bit in range(4, -1, -1)] + gap
        rows.append(row)
    blank = [False] * len(rows[0])
    return [blank, blank, *rows, blank, blank]


def codes(count: int) -> list[str]:
    """Different random four-digit numbers, each without a repeated digit."""
    return random.sample(["".join(digits) for digits in itertools.permutations(GLYPHS, 4)], count)


def png(code: str, width: int, height: int, level: int = 9) -> bytes:
    """A grayscale PNG with the digits across its full width."""
    cells = bitmap(code)
    scale = width // len(cells[0])
    lines = [bytes(255 if cell else 0 for cell in row for _ in range(scale)).ljust(width, b"\0") for row in cells]
    top = max(0, (height - scale * len(lines)) // 2)
    raw = bytearray()
    for y in range(height):
        row = (y - top) // scale
        raw += b"\0" + (lines[row] if 0 <= row < len(lines) else bytes(width))

    def chunk(kind: bytes, data: bytes) -> bytes:
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))

    header = struct.pack(">IIBBBBB", width, height, 8, 0, 0, 0, 0)
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header)
            + chunk(b"IDAT", zlib.compress(bytes(raw), level)) + chunk(b"IEND", b""))


def jpeg(code: str, scale: int = 2) -> bytes:
    """A grayscale baseline JPEG. Every 8x8 block is flat, so only DC values exist."""
    blocks = [[cell for cell in row for _ in range(scale)] for row in bitmap(code) for _ in range(scale)]

    def segment(marker: int, data: bytes) -> bytes:
        return bytes((0xFF, marker)) + struct.pack(">H", len(data) + 2) + data

    # Two DC codes (0: no change, 10: a signed 8-bit change) and one AC code (0: end of block).
    bits, previous = "", False
    for cell in (cell for row in blocks for cell in row):
        bits += ("0" if cell == previous else "10" + ("11111110" if cell else "00000001")) + "0"
        previous = cell
    bits += "1" * (-len(bits) % 8)
    scan = int(bits, 2).to_bytes(len(bits) // 8, "big").replace(b"\xff", b"\xff\0")
    height, width = len(blocks) * 8, len(blocks[0]) * 8
    return (b"\xff\xd8" + segment(0xE0, b"JFIF\0\1\1\0\0\1\0\1\0\0") + segment(0xDB, b"\0" + b"\x04" * 64)
            + segment(0xC0, struct.pack(">BHHB", 8, height, width, 1) + b"\1\x11\0")
            + segment(0xC4, b"\x00" + bytes((1, 1)) + bytes(14) + b"\x00\x08")
            + segment(0xC4, b"\x10" + bytes((1,)) + bytes(15) + b"\x00")
            + segment(0xDA, b"\1\1\0\0\x3f\0") + scan + b"\xff\xd9")


# Relays one CLI and notes the kind of every ordered record, never its text.
# With "hold" it keeps back the result that accepts the images.
LAUNCHER = r'''
import hashlib, json, subprocess, sys, threading
mode, record, claude, *args = sys.argv[1:]
if "stream-json" not in args or "--input-format" not in args:
    sys.exit(subprocess.run([claude, *args]).returncode)
child = subprocess.Popen([claude, *args], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
lock = threading.Lock()

def digests(frame):
    content = (frame.get("message") or {}).get("content")
    return [hashlib.sha256(block["source"]["data"].encode()).hexdigest()
            for block in content if block.get("type") == "image"] if isinstance(content, list) else []

def note(way, frame):
    row = {"way": way, "images": digests(frame), "replay": frame.get("isReplay") is True,
           **{key: frame.get(key) for key in ("type", "subtype", "shouldQuery", "num_turns", "session_id", "model")}}
    if frame.get("type") == "result":
        row["tokens"] = sum(value for value in frame["usage"].values() if type(value) is int)
    with lock, open(record, "a") as out:
        out.write(json.dumps(row) + "\n")

def feed():
    for line in sys.stdin.buffer:
        note("in", json.loads(line))
        child.stdin.write(line)
        child.stdin.flush()
    child.stdin.close()

threading.Thread(target=feed, daemon=True).start()
for line in child.stdout:
    frame = json.loads(line)
    if frame.get("type") in ("user", "assistant", "result") or frame.get("subtype") in ("init", "compact_boundary"):
        note("out", frame)
    if mode == "hold" and frame.get("type") == "result":
        continue
    sys.stdout.buffer.write(line)
    sys.stdout.buffer.flush()
sys.exit(child.wait())
'''
