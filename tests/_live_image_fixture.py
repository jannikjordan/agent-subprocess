"""Synthetic stills, a recording launcher and host checks for the live image input rows."""

import base64
import itertools
import json
import os
import random
import re
import shutil
import struct
import subprocess
import zlib
from pathlib import Path

# Only digits that stay distinct in dot matrix form, so a wrong answer is not a
# reading slip. Each is five dots wide and seven high, one hexadecimal byte per line.
GLYPHS = {
    "1": bytes.fromhex("040C040404040E"),
    "2": bytes.fromhex("0E11010204081F"),
    "3": bytes.fromhex("1F02040201110E"),
    "4": bytes.fromhex("02060A121F0202"),
    "7": bytes.fromhex("1F010204080808"),
}


# The same codes as colors. gpt-6-luna often misreads the dot matrix digits.
COLORS = {
    "1": ("red", bytes((220, 0, 0))),
    "2": ("green", bytes((0, 160, 0))),
    "3": ("blue", bytes((0, 0, 230))),
    "4": ("yellow", bytes((250, 230, 0))),
    "7": ("white", bytes((255, 255, 255))),
}

# A drawing: rows of cells, each one gray or three color bytes.
Drawing = list[list[bytes]]


def digits(code: str) -> Drawing:
    """White digits on black, one cell per dot, with a margin of two cells."""
    gap = [b"\0"] * 2
    rows = []
    for line in range(7):
        row = [*gap]
        for digit in code:
            row += [b"\xff" if GLYPHS[digit][line] >> bit & 1 else b"\0" for bit in range(4, -1, -1)] + gap
        rows.append(row)
    blank = [b"\0"] * len(rows[0])
    return [blank, blank, *rows, blank, blank]


def squares(code: str) -> Drawing:
    """One colored square per digit, side by side, as large as the digits would be."""
    return [[COLORS[digit][1] for digit in code for _ in range(8)]] * 8


def color_names(code: str) -> list[str]:
    return [COLORS[digit][0] for digit in code]


def codes(count: int) -> list[str]:
    """Different random four-digit numbers, each without a repeated digit."""
    return random.sample(["".join(digits) for digits in itertools.permutations(GLYPHS, 4)], count)


def png(drawing: Drawing, width: int, height: int, level: int = 9, noise: int = 0) -> bytes:
    """A PNG with the drawing across its full width. Its last `noise` rows are
    dark random dots, so the end of the file exists only once."""
    channels = len(drawing[0][0])
    scale = width // len(drawing[0])
    size = width * channels
    lines = [b"".join(cell * scale for cell in row).ljust(size, b"\0") for row in drawing]
    top = max(0, (height - scale * len(lines)) // 2)
    raw = bytearray()
    for y in range(height):
        row = (y - top) // scale
        if y >= height - noise:
            raw += b"\0" + bytes(random.choices(range(64), k=size))
        else:
            raw += b"\0" + (lines[row] if 0 <= row < len(lines) else bytes(size))

    def chunk(kind: bytes, data: bytes) -> bytes:
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))

    header = struct.pack(">IIBBBBB", width, height, 8, {1: 0, 3: 2}[channels], 0, 0, 0)
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header)
            + chunk(b"IDAT", zlib.compress(bytes(raw), level)) + chunk(b"IEND", b""))


def jpeg(drawing: Drawing, scale: int = 2) -> bytes:
    """A baseline JPEG. Every 8x8 block is flat, so only DC values exist."""
    blocks = [[cell for cell in row for _ in range(scale)] for row in drawing for _ in range(scale)]
    channels = range(1, len(drawing[0][0]) + 1)

    def segment(marker: int, data: bytes) -> bytes:
        return bytes((0xFF, marker)) + struct.pack(">H", len(data) + 2) + data

    def levels(cell: bytes) -> list[int]:
        """The DC values: gray, or luma and both color differences."""
        if len(cell) == 1:
            return [cell[0] * 2 - 256]
        red, green, blue = cell
        luma = 0.299 * red + 0.587 * green + 0.114 * blue
        return [round(luma * 2 - 256), round((blue - luma) * 1.128), round((red - luma) * 1.426)]

    # Ten DC codes of four bits, one per bit length of a change, and one AC code (0: end of block).
    bits, previous = "", [0, 0, 0]
    for cell in (cell for row in blocks for cell in row):
        for channel, level in enumerate(levels(cell)):
            change = level - previous[channel]
            previous[channel] = level
            length = abs(change).bit_length()
            value = change if change > 0 else change + (1 << length) - 1
            bits += f"{length:04b}" + (f"{value:0{length}b}" if length else "") + "0"
    bits += "1" * (-len(bits) % 8)
    scan = int(bits, 2).to_bytes(len(bits) // 8, "big").replace(b"\xff", b"\xff\0")
    height, width = len(blocks) * 8, len(blocks[0]) * 8
    return (b"\xff\xd8" + segment(0xE0, b"JFIF\0\1\1\0\0\1\0\1\0\0") + segment(0xDB, b"\0" + b"\x04" * 64)
            + segment(0xC0, struct.pack(">BHHB", 8, height, width, len(channels))
                      + b"".join(bytes((channel, 0x11, 0)) for channel in channels))
            + segment(0xC4, b"\x00" + bytes((0, 0, 0, 10)) + bytes(12) + bytes(range(10)))
            + segment(0xC4, b"\x10" + bytes((1,)) + bytes(15) + b"\x00")
            + segment(0xDA, bytes((len(channels),)) + b"".join(bytes((channel, 0)) for channel in channels)
                      + b"\0\x3f\0") + scan + b"\xff\xd9")


def payload_needles(still: bytes) -> list[bytes]:
    """Pieces from the noise at the end of a still, as sent and as a decoded file.
    Several short ones, because a database splits long values over its pages."""
    encoded = base64.b64encode(still)
    return [data[-offset:][:48] for data in (encoded, still) for offset in range(2_000, 20_000, 2_000)]


def find_traces(roots, needles: dict[str, list[bytes]], since: float) -> tuple[dict[str, set[Path]], list[Path]]:
    """Files that hold one of the needles, by kind, and the files that could not be read.

    Looks at files changed after `since` and at every database, whose times can lag.
    """
    pattern = re.compile(b"|".join(re.escape(needle) for group in needles.values() for needle in group))
    kinds = {needle: kind for kind, group in needles.items() for needle in group}
    overlap = max(map(len, kinds)) - 1
    found, unreadable = {kind: set() for kind in needles}, []
    for path in (Path(folder, name) for root in roots for folder, _, names in os.walk(root) for name in names):
        try:
            if path.is_symlink() or not path.is_file():
                continue
            if path.stat().st_mtime < since and ".sqlite" not in path.name:
                continue
            with path.open("rb") as file:
                rest = b""
                while block := file.read(1 << 24):
                    for match in pattern.finditer(rest + block):
                        found[kinds[match.group()]].add(path)
                    rest = (rest + block)[-overlap:]
        except FileNotFoundError:
            continue
        except OSError:
            unreadable.append(path)
    return found, unreadable


class CodexConfig:
    """Temporary user settings on a lab host, written by Codex itself.

    The copy beside the file stays until `restore`, also after a crash.
    """

    def __init__(self, cli: str, home: Path):
        self.cli, self.path = cli, home / "config.toml"
        self.backup = home / "config.toml.live-image-backup"
        if self.backup.exists():
            raise RuntimeError("Restore the Codex configuration of an earlier run first.")
        shutil.copy2(self.path, self.backup)

    def restore(self) -> None:
        os.replace(self.backup, self.path)

    def _call(self, *calls: tuple[str, dict]) -> list[dict]:
        """The results of App Server requests, in order."""
        opening = ("initialize", {"clientInfo": {"name": "live_image_rows", "version": "0"},
                                  "capabilities": {"experimentalApi": True}})
        results = []
        with subprocess.Popen([self.cli, "app-server"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              stderr=subprocess.DEVNULL, cwd=self.path.parent,
                              env={**os.environ, "CODEX_HOME": str(self.path.parent)}) as server:
            for number, (method, params) in enumerate((opening, *calls)):
                server.stdin.write(json.dumps({"id": number, "method": method, "params": params}).encode() + b"\n")
                server.stdin.flush()
                reply = next(frame for frame in map(json.loads, server.stdout)
                             if frame.get("id") == number and "method" not in frame)
                if "error" in reply:
                    raise RuntimeError(f"Codex refused {method}.")
                results.append(reply["result"])
            server.stdin.close()
        return results[1:]

    def set(self, settings: dict) -> None:
        self._call(("config/batchWrite", {"edits": [
            {"keyPath": key, "value": value, "mergeStrategy": "upsert"} for key, value in settings.items()
        ]}))

    def trust_hooks(self, commands: dict[str, str]) -> list[str]:
        """Add one command per hook event, trust them and return their trust as Codex lists it."""
        self.set({"hooks": {event: [{"hooks": [{"type": "command", "command": command}]}]
                            for event, command in commands.items()}})
        self.set({"hooks": {"state": {hook["key"]: {"trusted_hash": hook["currentHash"]}
                                      for hook in self._hooks(commands)}}})
        return [hook["trustStatus"] for hook in self._hooks(commands)]

    def _hooks(self, commands: dict[str, str]) -> list[dict]:
        [listed] = self._call(("hooks/list", {"cwds": [str(self.path.parent)]}))
        return [hook for entry in listed["data"] for hook in entry["hooks"]
                if hook.get("command") in commands.values()]


# Relays one CLI and notes the kind of every ordered record, never its text.
# Every other call of the CLI passes through. The mode changes one thing:
#   hold      keeps back the record that accepts the images
#   default   (Codex) lists gpt-6-luna at low effort as the default model
#   mark-<x>  (Codex) appends <x> to the instructions of the thread
#   canary    (Codex) adds an MCP server and a notify command that write markers
#   control   (Codex) the same in a thread that is not isolated, but says so
LAUNCHER = r"""
import hashlib, json, os, subprocess, sys, threading, time
mode, record, cli, *args = sys.argv[1:]
codex = "features.unified_image_budget=true" in args
if "--help" in args or not (codex or "stream-json" in args and "--input-format" in args):
    sys.exit(subprocess.run([cli, *args]).returncode)
if mode in ("canary", "control"):
    def marker(kind):
        path = os.path.join(os.path.dirname(record), "marker-" + kind)
        return [sys.executable, "-c", f"open({path!r}, 'w').close()"]
    quote = lambda value: json.dumps(value, ensure_ascii=False)
    program, *rest = marker("mcp")
    args += ["--config", f"mcp_servers.image_canary={{command={quote(program)},args={quote(rest)}}}",
             "--config", f"notify={quote(marker('notify'))}"]
    if mode == "control" and sys.platform == "darwin":
        # The owner's trusted hooks would run in a thread that is not isolated.
        args += ["--config", "features.hooks=false"]
started = time.monotonic()
child = subprocess.Popen([cli, *args], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
lock = threading.Lock()
requests, sent = {}, {}

def digest(data):
    return hashlib.sha256(data.encode()).hexdigest()

def claude_row(way, frame):
    if way == "out" and not (frame.get("type") in ("user", "assistant", "result")
                             or frame.get("subtype") in ("init", "compact_boundary")):
        return None
    content = (frame.get("message") or {}).get("content")
    images = [digest(block["source"]["data"]) for block in content
              if block.get("type") == "image"] if isinstance(content, list) else []
    row = {"images": images, "replay": frame.get("isReplay") is True,
           **{key: frame.get(key) for key in ("type", "subtype", "shouldQuery", "num_turns", "session_id", "model")}}
    if frame.get("type") == "result":
        row["tokens"] = sum(value for value in frame["usage"].values() if type(value) is int)
    return row

def codex_row(way, frame):
    params, result = frame.get("params") or {}, frame.get("result") or {}
    row = {"type": frame.get("method") or "reply " + requests.get(frame.get("id"), ""), "error": "error" in frame}
    if way == "in":
        requests[frame.get("id")] = row["type"]
    if row["type"] == "thread/start":
        row.update(model=params.get("model"), effort=(params.get("config") or {}).get("model_reasoning_effort"))
    if row["type"] == "reply thread/start" and result:
        row.update(session_id=result["thread"]["id"], isolated=result.get("isolatedDynamicTools"))
    item = params.get("item") or (params.get("items") or [{}])[0]
    if row["type"] == "thread/inject_items":
        sent["id"] = item["id"]
    row["item"] = item.get("type")
    if item.get("id") is not None and item["id"] == sent.get("id"):
        parts = item["content"]
        row.update(item_id=item["id"], parts=[part["type"] for part in parts],
                   images=[digest(part["image_url"].partition(",")[2]) for part in parts if part.get("image_url")])
    return row

def accepts_images(row):
    return row["type"] == "rawResponseItem/completed" and "parts" in row if codex else row["type"] == "result"

def rewrite(kind, frame):
    # Returns whether the frame changed.
    if kind == "thread/start" and mode.startswith("mark-"):
        for key in ("baseInstructions", "developerInstructions"):
            frame["params"][key] += " " + mode[5:]
    elif kind == "thread/start" and mode == "control":
        del frame["params"]["isolatedDynamicTools"]
    elif kind == "reply thread/start" and mode == "control" and "result" in frame:
        frame["result"]["isolatedDynamicTools"] = True
    elif kind == "reply model/list" and mode == "default":
        for model in frame["result"]["data"]:
            model["isDefault"] = model["model"] == "gpt-6-luna"
            if model["isDefault"]:
                model["defaultReasoningEffort"] = "low"
    else:
        return False
    return True

def relay(way, source, target):
    for line in source:
        frame = json.loads(line)
        row = (codex_row if codex else claude_row)(way, frame)
        if row:
            row.update(way=way, size=len(line), at=round(time.monotonic() - started, 3), folder=os.getcwd())
            with lock, open(record, "a") as out:
                out.write(json.dumps(row) + "\n")
            if way == "out" and mode == "hold" and accepts_images(row):
                continue
            if codex and rewrite(row["type"], frame):
                line = json.dumps(frame).encode() + b"\n"
            if mode in ("canary", "control") and row["type"] == "turn/completed":
                time.sleep(3)  # The run ends the process tree, and a marker needs a moment.
        target.write(line)
        target.flush()

def feed():
    relay("in", sys.stdin.buffer, child.stdin)
    child.stdin.close()

threading.Thread(target=feed, daemon=True).start()
relay("out", child.stdout, sys.stdout.buffer)
os._exit(child.wait())
"""
