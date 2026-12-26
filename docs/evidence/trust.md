# Trust evidence

| Date | OS | CLI version | Result |
| --- | --- | --- | --- |
| 2026-12-18 | macOS, Linux, Windows | Codex 0.179.0 (Windows 0.178.0), Claude 2.1.352 | Codex cycles passed; Claude follow-ups passed, Windows configured run still unverified; revoke-omission control open for all pairs. Initial macOS Claude configured run refused, Windows apply refused; follow-up trust cycles passed |

## Workspace trust qualification

The offline qualification for issue #175 used Codex 0.178.0 and Claude
Code 2.1.351 on macOS, Linux and Windows. The Codex App Server wrote the
exact quoted key, rejected a stale semantic revision, and preserved the
whole unrelated user layer through both null-removal cases. A fresh
helper saw the grant from the target and its child. A later linked
checkout inherited the main checkout's trust. A comment-only edit did
not change the native revision, so the transaction also checks raw bytes.
Claude's offline probe confirmed the relocated `.claude.json` path and
preserved the isolated default file. Those versions describe the
evidence. The core checks minimum versions and runtime behavior.

On Linux, Claude Code 2.1.352 honored a project permission rule in a
linked checkout created after the main checkout was trusted. Grant
previews now report `may_inherit` for both providers. The disposable
Codex App Server test passed on macOS with 0.178.0 and 0.179.0 in
profiles without credentials. It exercises inspect, preview, grant, and
revoke with an empty config and with user settings for notifications,
approval policy, and service tier. It checks that revoke removes the
trust-only table and restores the original config.

Earlier Windows live checks used a separate profile with an owner-only
DACL after the directory ACL check refused the signed-in profiles. The SDK
fixture sends `remoteControl/status/changed` on both sides of the
initialize reply and from a fresh readback helper. The notification is
accepted in those cases. Its role in the earlier Windows flakes remains
unconfirmed.

For new activation rows, verify writer admission and namespace exclusion
at the commit boundary, including during cancellation. Check that the
user layer has only the intended change, the parent and sibling retain
their decisions, and future linked checkouts behave as reported. Codex
also requires a fresh App Server read and a configured-run preflight
that succeeds after grant and refuses after revoke. Claude requires
explicit Haiku and a trust-sensitive project permission rule with
observable deny, allow and deny outcomes. Repeat with each mutation
omitted as a negative control.

### Live signed-in checks (2026-12-18)

The initial checks used the public Python SDK against revision `3ac90b9`
with the tested provider and OS pairs enabled in scratch builds. Tests used
real signed-in profiles, disposable workspaces and a maintenance window
for each trust operation. The tests left profile permissions unchanged and selected
Haiku for Claude Code. The CLI versions below record the builds tested.

| OS | Provider and tested CLI | Inspect, grant and revoke | Run and linked checkout evidence |
| --- | --- | --- | --- |
| Linux | Codex 0.179.0 | 10 successful inspections and 3 verified grant/revoke cycles | Configured runs refused before grant and after revoke and succeeded after grant. A linked checkout inherited trust and lost it after revocation. |
| Linux | Claude Code 2.1.352 | 10 successful inspections and 3 verified grant/revoke cycles | Configured runs requested approval without producing the sentinel before grant and after revoke. After grant, the project permission rule allowed the sentinel without an approval card. A linked checkout inherited trust and lost it after revocation. |
| macOS | Codex 0.179.0 | 10 successful inspections and 3 verified grant/revoke cycles | Configured runs refused before grant and after revoke and succeeded after grant. A linked checkout inherited trust and lost it after revocation. |
| macOS | Claude Code 2.1.352 | 10 successful inspections and 3 verified grant/revoke cycles | The native CLI reported that it ignored the project permission rule before grant and after revoke. The message cleared after grant, including in the linked checkout, and returned there after revoke. The SDK configured run refused this profile because it used an unverified federation configuration source. |
| Windows | Codex 0.178.0 | 10 successful inspections and 3 verified grant/revoke cycles with each of the elevated and filtered tokens | On both tokens, configured runs refused before grant and after revoke and succeeded after grant. A linked checkout inherited trust and lost it after revocation. |
| Windows | Claude Code 2.1.352 | 10 successful inspections with each token in a scratch build that also enabled preview. Apply refused grant and revoke before staging. | Grant/revoke cycles and linked checkout inheritance could not be exercised. |

Parent and sibling trust decisions stayed unchanged. Codex `config.toml`
was byte-identical to its pre-grant contents after revoke on all three
operating systems. Claude's trust-managed entries returned to their prior
state on Linux and macOS. Claude Code itself wrote other `.claude.json`
data during the runs, so the whole file matched byte for byte only after
restoring the backup. On Windows, Claude's config files stayed byte-identical
through inspection, preview and refused apply.

### Evidence from the initial activation checks

| Qualification check | Codex Linux | Codex macOS | Codex Windows | Claude Linux | Claude macOS | Claude Windows |
| --- | --- | --- | --- | --- | --- | --- |
| Writer admission and namespace exclusion at commit | Live pre-call writer check, boundary contention fixture-only | Same | Same, both tokens | Same | Same | Live pre-call check, apply refused |
| Writer and namespace checks during cancellation | Fixture-only | Fixture-only | Fixture-only | Fixture-only | Fixture-only | Apply refused |
| Intended user-layer change and unchanged parent and sibling decisions | Live | Live | Live | Live | Live | Live unchanged with apply refused |
| Linked checkout inheritance and loss after revoke | Live | Live | Live | Live | Accepted via native CLI message | Apply refused |
| Fresh App Server read and configured-run preflight after grant and revoke | Live | Live | Live | Codex only | Codex only | Codex only |
| Explicit Haiku and project rule deny, allow, deny | Claude only | Claude only | Claude only | Live | Haiku live. Native CLI message accepted for trust state | Haiku and untrusted run live, apply refused |
| Baselines and separate omission controls | Live pre-grant baseline | Live pre-grant baseline | Grant omitted live | Live pre-grant baseline | Live pre-grant baseline | Live untrusted baseline, apply refused |

The separate revoke-omission control remains open for all six pairs.

The initial activation covered five pairs, using the live results above
and fake-adapter fixtures for contention and cancellation at commit. Those
fixtures exercise the boundary in `dispatch_reattests_policy_installation_and_writer_before_writing`,
`scope_denies_subfolders_registrations_managed_and_last_boundary_drift`,
`cancellation_separates_readback_from_cleanup` and
`cleanup_cancellation_keeps_verified_write_and_teardown`.
[Rust trust fixtures](../../src/core/crates/core/src/account/trust/tests.rs)

The refusal and preview fixtures check that trust stays at its prior
state in
`test_native_codex_whole_layer_preview_grant_revoke_and_inverse` and
`test_native_claude_lossless_edit_refusals_and_no_change`.
[Python trust fixtures](../../tests/sdks/python/test_workspace_trust.py)

### Follow-up trust checks (2026-12-18)

The Claude configured-run check used the library and observed an approval
card before grant, no card after grant, and a card again after revoke.

| OS | Revision | Live results |
| --- | --- | --- |
| macOS | `2ff76b4` and `0d4f2c2` | Claude passed three configured-run trust cycles on each revision. A linked checkout inherited trust and lost it after revoke. Configured Claude runs with Anthropic profile selectors also passed. |
| Linux | `0d4f2c2` | Claude passed three configured-run trust cycles. A linked checkout inherited trust and lost it after revoke. Codex passed three trust cycles. |
| Windows | Local test build of `0d4f2c2` with `(Claude, Win32)` enabled | The library granted and revoked trust with elevated and filtered tokens. Claude Code 2.1.352's native trust check reported trusted after grant and untrusted after revoke in three cycles per token. The native check confirmed that a linked checkout inherited trust and lost it after revoke. |

Windows testing covered an Administrators-owned store. Preview and apply
refused a read-only store, and all calls left no staging or temporary
files. Windows Claude workspace trust activation shipped in `b3f3a83`
(#232). The library's Claude configured-run deny, allow, deny
sequence on Windows remains unverified.
