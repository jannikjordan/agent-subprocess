"""What a live row leaves on its host, and its removal.

Everything removed here is named after something this run made: its scratch
folder, its chats or its processes. A claim file that cannot be named that way
stays and fails the check.
"""

import hashlib
import os
from pathlib import Path
import re
import shutil
import sys

# Where the CLI keeps something per chat below the account folder, besides the transcripts.
PER_CHAT = ("file-history", "session-env", "todos", "tasks", "debug")
# The lock of a sign-out that every store of a provider shares.
NATIVE_AUTH = hashlib.sha256(b"host-auth:claude:native").hexdigest() + ".lock"


def claim_directory():
    import pwd

    home = Path(pwd.getpwuid(os.getuid()).pw_dir)
    if sys.platform == "darwin":
        return home / "Library" / "Application Support" / "agent-subprocess" / "claims"
    return home / ".agent-subprocess" / "claims"


def claim_names(store, identifier):
    """The lock and entry the core names after one identifier in one store folder."""
    found = os.stat(store)
    key = b"claude\0" + found.st_dev.to_bytes(8, "little") + found.st_ino.to_bytes(8, "little")
    digest = hashlib.sha256(key + identifier.encode()).hexdigest()
    return {f"{digest}.lock", f"{digest}.entry"}


def profile_folders(private):
    """The empty-profile folders of the core, which no call may leave.

    A debug build makes them below TMPDIR, which a row sets to `private`.
    """
    bases = (Path(private), Path("/tmp"))
    return {folder for base in bases for folder in base.glob("agent-subprocess-claude-profiles-*")}


class Leftovers:
    """Note the state before a run; `remove` takes away what the run added."""

    def __init__(self, account, root, claims=None):
        self.account, self.claims = Path(account), claims or claim_directory()
        self.prefix = re.sub(r"[^A-Za-z0-9]", "-", str(root))
        self.before = self.claim_files()
        self.stores, self.pids = {self.account.resolve()}, set()
        self.named = set()

    def claim_files(self):
        return {path.name for path in self.claims.glob("*")} if self.claims.is_dir() else set()

    def transcripts(self):
        return [path for path in (self.account / "projects").glob("*") if path.name.startswith(self.prefix)]

    def name(self, store):
        """Name a store folder's claims while the folder still exists."""
        self.named |= claim_names(store, "host-auth")

    def remove(self):
        """Remove, then say how much was removed and what is still there."""
        folders = self.transcripts()
        chats = {path.stem for folder in folders for path in folder.glob("*.jsonl")}
        for folder in folders:
            shutil.rmtree(folder)
        for chat in chats:
            for kind in PER_CHAT:
                for path in (self.account / kind).glob(f"{chat}*"):
                    shutil.rmtree(path) if path.is_dir() else path.unlink()
        for pid in self.pids:
            (self.account / "sessions" / f"{pid}.json").unlink(missing_ok=True)
        ours = self.named | {NATIVE_AUTH}
        for store in self.stores:
            for identifier in chats | {"host-auth"}:
                ours |= claim_names(store, identifier)
        removed = (self.claim_files() - self.before) & ours
        for name in removed:
            (self.claims / name).unlink()
        return {
            "transcript_folders_removed": len(folders), "chats_removed": len(chats),
            "claim_files_removed": len(removed),
            "transcript_folders_left": len(self.transcripts()),
            "claim_files_left": len(self.claim_files() - self.before),
        }
