"""What a "local calls only" row leaves behind and connects to.

Everything here reads the process table, the sockets and the listed files of
this user. It reports counts, names of programs and address classes only, never
an address, a path or a file's content.
"""

import hashlib
import ipaddress
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
import threading
import time

LINUX = sys.platform == "linux"
# The observers' own children, which are no part of a row.
OBSERVERS = ("ps", "lsof")
INTERVAL = 0.02 if LINUX else 0.1


def linux_processes():
    """pid -> (parent, session, start, name) of this user's processes."""
    found = {}
    for entry in os.scandir("/proc"):
        if not entry.name.isdigit():
            continue
        try:
            if entry.stat().st_uid != os.getuid():
                continue
            stat = Path(entry.path, "stat").read_text("utf-8", "replace")
        except OSError:
            continue
        name = stat[stat.index("(") + 1:stat.rindex(")")]
        fields = stat[stat.rindex(")") + 2:].split()
        if fields[0] != "Z":
            found[int(entry.name)] = (int(fields[1]), int(fields[3]), fields[19], name)
    return found


def command(*argv):
    return subprocess.run(argv, capture_output=True, text=True, errors="replace", check=False,
                          env={**os.environ, "LC_ALL": "C"}).stdout


def mac_processes():
    """As `linux_processes`, with the process group in place of the session."""
    found = {}
    for line in command("ps", "-axo", "pid=,ppid=,pgid=,uid=,stat=,lstart=,comm=").splitlines():
        fields = line.split(None, 10)
        if len(fields) == 11 and int(fields[3]) == os.getuid() and not fields[4].startswith("Z"):
            name = os.path.basename(fields[10])
            found[int(fields[0])] = (int(fields[1]), int(fields[2]), " ".join(fields[5:10]), name)
    return found


def processes():
    table = linux_processes() if LINUX else mac_processes()
    own = os.getpid()
    return {pid: row for pid, row in table.items() if not (row[0] == own and row[3] in OBSERVERS)}


def marked(marker, table):
    """The processes whose environment names the row's own temporary folder."""
    needle = f"TMPDIR={marker}"
    found = set()
    if LINUX:
        for pid in table:
            try:
                environment = Path(f"/proc/{pid}/environ").read_bytes()
            except OSError:
                continue
            if needle.encode() in environment.split(b"\0"):
                found.add(pid)
    else:
        for line in command("ps", "-axEww", "-o", "pid=,command=").splitlines():
            pid, _, rest = line.strip().partition(" ")
            if needle in rest and int(pid) in table:
                found.add(int(pid))
    return found - {os.getpid()}


def address_class(address):
    if address.is_unspecified:
        return "any"
    if address.is_loopback:
        return "loopback"
    return "public" if address.is_global else "private"


def proc_address(text):
    """One `address:port` of /proc/net, whose words are in host order."""
    address, port = text.split(":")
    raw = b"".join(bytes.fromhex(address[at:at + 8])[::-1] for at in range(0, len(address), 8))
    return ipaddress.ip_address(raw), int(port, 16)


def linux_sockets(pids):
    """The sockets of `pids` as (protocol, state, address class, port)."""
    inodes = set()
    for pid in pids:
        try:
            for entry in os.scandir(f"/proc/{pid}/fd"):
                link = os.readlink(entry.path)
                if link.startswith("socket:["):
                    inodes.add(link[8:-1])
        except OSError:
            continue
    found = set()
    for protocol in ("tcp", "tcp6", "udp", "udp6"):
        for line in Path(f"/proc/net/{protocol}").read_text("ascii").splitlines()[1:]:
            fields = line.split()
            if fields[9] in inodes:
                listening = protocol.startswith("tcp") and fields[3] == "0A"
                address, port = proc_address(fields[1 if listening else 2])
                address = getattr(address, "ipv4_mapped", None) or address
                found.add((protocol[:3], "listen" if listening else "peer", address_class(address), port))
    for line in Path("/proc/net/unix").read_text("utf-8", "replace").splitlines()[1:]:
        fields = line.split()
        if fields[6] in inodes and int(fields[3], 16) & 0x10000:
            found.add(("unix", "listen", "local", fields[6]))
    return found


def mac_sockets(pids):
    if not pids:
        return set()
    listed = ",".join(map(str, pids))
    found = set()
    for line in command("lsof", "-nP", "-a", "-p", listed, "-i").splitlines()[1:]:
        match = re.search(r"\s(TCP|UDP)\s+(\S+?)(?:->(\S+))?(?:\s+\((\w+)\))?$", line)
        if match:
            protocol, local, remote, state = match.groups()
            host, _, port = (remote or local).rpartition(":")
            host = host.strip("[]")
            kind = "any" if host == "*" else address_class(ipaddress.ip_address(host.split("%")[0]))
            number = int(port) if port.isdigit() else 0
            found.add((protocol.lower(), "listen" if state == "LISTEN" else "peer", kind, number))
    for line in command("lsof", "-nP", "-a", "-p", listed, "-U").splitlines()[1:]:
        fields = line.split()
        # A bound unix socket is listed with its path, a connected one with its peer.
        if len(fields) > 7 and fields[-1].startswith("/"):
            found.add(("unix", "bound", "local", fields[5]))
    return found


def others_running():
    """Programs of any user that a policy or managed file would reach, this
    process and its parents aside."""
    rows = {}
    for line in command("ps", "-axww", "-o", "pid=,ppid=,args=").splitlines():
        pid, ppid, args = (line.split(None, 2) + [""])[:3]
        rows[int(pid)] = (int(ppid), args.split())
    own, pid = set(), os.getpid()
    while pid in rows and pid not in own:
        own.add(pid)
        pid = rows[pid][0]
    found = []
    for pid, (_, argv) in rows.items():
        name = os.path.basename(argv[0]) if argv else ""
        claude = name == "claude" or any("claude/versions/" in part or "claude-code" in part for part in argv[:2])
        library = name.startswith("agent-subproces") or any("agent_subprocess" in part for part in argv)
        if pid not in own and (claude or library):
            found.append("claude" if claude else "library")
    return sorted(found)


class Watch:
    """Sample this process's descendants while a call runs."""

    def __init__(self, marker, *, sockets=False):
        self.marker, self.watch_sockets = marker, sockets
        self.seen, self.groups, self.sockets = {}, set(), set()

    def __enter__(self):
        self.baseline = {(pid, row[2]) for pid, row in processes().items()}
        self.stopping = threading.Event()
        self.thread = threading.Thread(target=self.sample_until_stopped, daemon=True)
        self.thread.start()
        return self

    def __exit__(self, *_):
        self.stopping.set()
        self.thread.join()

    def sample(self):
        table = processes()
        below = {os.getpid()}
        while more := {pid for pid, row in table.items() if row[0] in below} - below:
            below |= more
        below.discard(os.getpid())
        own_group = table.get(os.getpid(), (0, 0))[1]
        for pid in below:
            _, group, start, name = table[pid]
            self.seen[(pid, start)] = name
            if group != own_group:
                self.groups.add(group)
        if self.watch_sockets:
            self.sockets |= (linux_sockets if LINUX else mac_sockets)(below)

    def sample_until_stopped(self):
        while not self.stopping.is_set():
            self.sample()
            self.stopping.wait(INTERVAL)

    def survivors(self):
        table = processes()
        ours = marked(self.marker, table)
        return {
            (pid, row[2]): row[3] for pid, row in table.items()
            if (pid, row[2]) not in self.baseline
            and ((pid, row[2]) in self.seen or pid in ours or row[1] in self.groups)
        }

    def left(self, wait=10):
        """The names of what is still alive after `wait` seconds; empty passes."""
        end = time.monotonic() + wait
        while (found := self.survivors()) and time.monotonic() < end:
            time.sleep(0.2)
        return sorted(found.values())

    def stop_left(self):
        """Stop what a failed row left, each process by its own pid."""
        for pid, start in self.survivors():
            if processes().get(pid, (0, 0, None))[2] == start:
                os.kill(pid, signal.SIGKILL)

    def facts(self):
        """Program names and sockets seen, for a row's result line."""
        unix = sum(1 for socket in self.sockets if socket[0] == "unix")
        network = sorted({" ".join(map(str, socket)) for socket in self.sockets if socket[0] != "unix"})
        return {"processes": len(self.seen), "programs": sorted(set(self.seen.values())),
                "network": network, "unix_listeners": unix}


def digest(path):
    """One hash over a file or a folder tree; "absent" for neither."""
    path = Path(path)
    if path.is_file():
        return hashlib.sha256(path.read_bytes()).hexdigest()
    if not path.is_dir():
        return "absent"
    rows = [f"{entry.relative_to(path)} {digest(entry)}" for entry in sorted(path.rglob("*")) if entry.is_file()]
    return hashlib.sha256("\n".join(rows).encode("utf-8", "replace")).hexdigest()


def listing(path):
    """Names and change times below `path`, without any content."""
    path = Path(path)
    if not path.exists():
        return []
    entries = [path] if path.is_file() else sorted(path.rglob("*"))
    return [(str(entry.relative_to(path.parent)), entry.stat().st_mtime_ns) for entry in entries if entry.is_file()]


def scheduled(account):
    """What could start something later: cron, timers, agents and Claude's own jobs."""
    units = (".config", "systemd", "user") if LINUX else ("Library", "LaunchAgents")
    timers = listing(Path.home().joinpath(*units))
    jobs = [listing(path) for path in sorted(Path(account).glob("scheduled_tasks*"))]
    return (command("crontab", "-l"), timers, jobs, listing(Path(account) / "jobs"))
