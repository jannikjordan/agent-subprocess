"""Qualify the macOS arm64 installer through the Python SDK."""

import asyncio
import grp
import hashlib
import json
import os
import platform
import pwd
import subprocess
import sys
from pathlib import Path

from agent_subprocess import Client
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts/release"))
from package import ArgumentParser  # noqa: E402


ROOTS = {
    "claude": ".local/share/claude/versions",
    "codex": ".codex/packages/standalone/releases",
}


def fail(message):
    """End a row without printing provider output or private paths."""
    raise SystemExit(message)


def snapshot(home, provider):
    """Read the content digest of the installed native launcher target."""
    launcher = home / ".local/bin" / provider
    if not os.path.lexists(launcher):
        return None
    binary = launcher.resolve(strict=True)
    if not binary.is_relative_to(home / ROOTS[provider]):
        fail("The launcher is outside the provider's standalone install tree.")
    with binary.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


async def qualify(args, home, shell):
    """Record the selected CLI, update result and signed-out status."""
    provider = args.provider
    client = Client()
    before = snapshot(home, provider)
    info = next(item for item in await client.list_providers(operation="auth")
                if item.provider == provider)
    installer = info.installer
    if not installer or not installer.available:
        if installer and installer.reason:
            fail(f"The core does not offer the {provider} installer ({installer.reason}).")
        fail("The core did not report installer availability. Check the qualification build.")
    if args.phase == "fresh":
        if before is not None or not info.error or info.error.code != "cli_missing":
            fail("Fresh install requires a disposable account without this CLI.")
    elif before is None or info.auth_status != "signed_out":
        fail("This phase requires an installed, signed-out standalone CLI.")

    outcome = await client.install_cli(provider)
    after = snapshot(home, provider)
    if args.phase == "repeat":
        if not outcome.error or outcome.error.code != "installer_no_change" or after != before:
            fail("Repeat did not report unchanged binary content.")
    elif outcome.outcome != "installed" or after is None or before == after:
        code = outcome.error.code if outcome.error else "unchanged_content"
        fail(f"{args.phase} failed with {code}.")

    selected = next(item for item in await client.list_providers(operation="auth")
                    if item.provider == provider)
    binary = (home / ".local/bin" / provider).resolve(strict=True)
    if not selected.compatible or selected.executable != binary or selected.auth_status != "signed_out":
        fail("Auth inventory did not select the installed CLI and attest signed-out status.")
    if outcome.destination and (outcome.destination.executable != binary or outcome.selected != outcome.destination):
        fail("The installer reported a different destination or selected CLI.")
    if provider == "codex":
        login = subprocess.run(
            [shell, "-lc", "command -v codex"], cwd=home, timeout=10, check=False,
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True,
        )
        if login.returncode or Path(login.stdout.strip()).resolve() != binary:
            fail("A new login shell did not select the installed Codex CLI.")
    if list(home.glob("provider-cli-check-*")):
        fail("A core installer scratch directory remains.")
    print(json.dumps({
        "provider": provider,
        "phase": args.phase,
        "macos": platform.mac_ver()[0],
        "arch": platform.machine(),
        "version_before": info.version,
        "version_after": selected.version,
        "outcome": outcome.error.code if outcome.error else outcome.outcome,
        "auth_status": selected.auth_status,
        "login_shell_selection": "codex" if provider == "codex" else None,
    }))


def main():
    """Require a separately provisioned non-admin account and explicit install opt-in."""
    parser = ArgumentParser(
        usage="%(prog)s {fresh,repeat,update} --provider PROVIDER --core PATH --disposable-account USER",
    )
    parser.summary = __doc__
    parser.add_argument("phase", choices=("fresh", "repeat", "update"))
    parser.add_argument("--provider", choices=ROOTS, required=True)
    parser.add_argument("--core", type=Path, required=True)
    parser.add_argument("--disposable-account", required=True)
    args = parser.parse_args()
    if sys.platform != "darwin" or platform.machine() != "arm64":
        fail("This row requires macOS arm64.")
    account = pwd.getpwuid(os.getuid())
    admin = grp.getgrnam("admin").gr_gid
    if (account.pw_name != args.disposable_account or not account.pw_uid
            or admin in os.getgrouplist(account.pw_name, account.pw_gid)):
        fail("Run as the named disposable non-admin account.")
    home = Path(account.pw_dir).resolve(strict=True)
    core = args.core.resolve(strict=True)
    if home != Path.home().resolve(strict=True) or not os.access(core, os.X_OK):
        fail("The account home must match HOME, and the core must be executable.")

    os.environ.clear()
    os.environ.update(
        HOME=str(home), PATH="/usr/bin:/bin", DO_NOT_TRACK="1",
        AGENT_SUBPROCESS_CORE_PATH=str(core), AGENT_SUBPROCESS_CORE_TEST_INSTALL_MACOS_LIVE="1",
    )
    asyncio.run(qualify(args, home, account.pw_shell))


if __name__ == "__main__":
    main()
