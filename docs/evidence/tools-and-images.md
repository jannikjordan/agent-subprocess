# Tools and images evidence

| Date | OS | CLI version | Result |
| --- | --- | --- | --- |
| 2026-12-22 | macOS arm64, Linux x64, Windows x64 | Claude 2.1.353 (macOS 2.1.354) | App tools and sessions passed; configured inventory not run on macOS and Windows |
| 2026-12-23 | macOS arm64, Linux x64, Windows x64 | Claude 2.1.357 | Named server and system prompt passed; Windows unlisted tool session row failed once, then passed three repeats; configured inventory not run |
| 2026-12-23 | macOS arm64, Linux x64, Windows x64 | Claude 2.1.357, Codex 0.180.0 | Claude image rows passed; Codex passed except rows not run: macOS hooks, pins and managed hook; Windows pins and managed hook |
| 2026-12-23 | macOS, Linux, Windows | Codex 0.180.0 | Initial still misreads: macOS dot digits 12/12 failed. JPEG 512x128 library: Linux 1/6 correct, other hosts not run. JPEG 512x256 library: Linux 0/9, Windows 0/6, macOS not run. JPEG exec and PNG library/exec 512x256: macOS 0/3, 0/2, 0/1, other hosts not run. JPEG 1024x512: macOS 4/5, Linux 3/3, Windows 2/2; retry passed |
| 2026-12-25 | macOS arm64 | Codex 0.180.0 | Image generation spike (direct App Server): one turn completed, PNG inline, no saved path, empty text |
| 2026-12-25 | macOS arm64, Linux x64, Windows x64 | Codex 0.180.0 | [Library image generation](#codex-image-generation): one text prompt gave one PNG on each system |
| 2026-12-25 | macOS arm64, Linux x64, Windows x64 | Codex 0.180.0 | [Template images](#codex-template-images): one generated PNG was recoloured on each system |
| Not stated | All platforms | Not stated | Images with usage guard stay closed; quota expiry during blocked prompt and Windows overlapped pipe deadline need proof |

## Claude app tools

Claude app tools are available on macOS arm64, Linux x86-64 and Windows x64. Run each row on every further
OS and architecture with explicit Haiku before enabling it. Keep credentials and
transcripts out of Git. The Claude Code 2.1.353 Haiku spike observed the
connected app MCP inventory before the prompt and `system/init` afterward.

| Live row | Evidence to collect | Result |
| --- | --- | --- |
| App-only calls and reported shapes | Both allowlisted tools run once in the app's own call log. The last `mcp_status` reply before the prompt shows exactly the connected server with both tools, and `init` follows the prompt. Record the shape of both records for an `sdk` server. | Linux, macOS, Windows: passed |
| Native opt-in | The same calls with `Read`, `Grep` and `Glob` selected, and one file read. | Linux, macOS, Windows: passed |
| Unlisted tool | The server offers a third tool. The app never receives a call to it. | Linux, macOS, Windows: passed |
| Workspace settings | Project instructions, a prompt hook and a project MCP server in the workspace have no effect. | Linux, macOS, Windows: passed |
| Server loss | A crash at startup prevents the Claude session. A crash during a call ends the run with `app_server_lost`. | Linux, macOS, Windows: passed |
| Pending cancellation and timeout | Claude requests two calls while the server hangs in the first. The run stops, the server never handles the second call and its process is gone. The second call can already be in the server's pipe; the offline relay tests cover a call the core still holds back. | Linux, macOS, Windows: passed |
| Account email on the wire | Record whether the request to the model names the signed-in address outside its metadata. The row fails only if it cannot tell. | Linux: recorded, the request names it. macOS: the same. Windows: passed, outcome not kept |
| Inventory on existing Claude routes | Check reporting from init just after the prompt on restricted ephemeral, persistent and resumed runs and configured ephemeral runs. | Linux: passed. macOS and Windows: restricted routes passed, configured route not run |

The Linux results are from December 22, 2026 on a lab host (x86-64) with
Claude Code 2.1.353, Haiku and a qualification build. Claude's first
`mcp_status` reply can list no server, a few milliseconds before the app
server appears. Claude also sent `ui_invalidate`, `command_lifecycle`,
`status` and `rate_limit_event` records around and during the turn. The
offline tests replay them in this order. All rows passed on revision
`23fe4117`.

On the same day the rows passed on a macOS 26.6.1 host (arm64) with Claude
Code 2.1.354 and on a Windows 11 host (x64) with 2.1.353, with Haiku and a
qualification build of `187c9634`. The configured inventory row did not run
there, because it needs a prepared trusted workspace.

`tests/live/test_live_app_tools.py` holds these rows and needs no supervisor or
manifest. The core refuses the route without passing evidence, so use a
qualification build: add a temporary row for the host with its `os`, `arch`,
`minimum` and `receipt` to `app_tools_routes` in `src/protocol/run-evidence.json`,
run `python3 scripts/checks/gen_protocol_tables.py write` and build the core. Do not
commit that row before every check passes. Then run:

```sh
AGENT_SUBPROCESS_CORE_PATH=/path/to/qualification/core \
AGENT_SUBPROCESS_LIVE_APP_TOOLS=/path/to/claude \
PYTHONPATH=src/sdks/python/src:tests/live python3 -m unittest -v test_live_app_tools.AppToolsQualification
```

The harness starts Claude through a launcher that passes every byte through.
It prints only field names, counts, booleans and listed literal values. An
unlisted value appears as `<string>`, so a failed check still shows which
field differs. The shapes settle three assumptions: `mcp_status` and `init`
name the origin of an `sdk` server `sdk` or `dynamic` or omit it, both list
exactly one server, and `init` lists no skills or slash commands.

The email check sets `ANTHROPIC_BASE_URL` for one session to a local sink. The
sink reads the request body in memory, compares it with the address from
`claude auth status --json`, records booleans and refuses the request, so it
forwards nothing. The row prints the finding and does not judge it. It fails as
inconclusive if no request carries the prompt or the address is unknown. The
finding covers this setup only: Claude can build its context differently for a
custom base URL.

Set `AGENT_SUBPROCESS_LIVE_CONFIGURED_CWD` to a trusted workspace for the
configured inventory row. Its approved `.mcp.json` names a server `fixture`
that runs `tests/live/_live_app_tools_fixture.py server <log> normal`. Ordinary
test discovery skips all live rows and checks only the fixture.

Named servers qualify separately for runs and sessions. The opt-in Haiku
rows call two servers with the same tool name, then exercise server loss.
Each server logs the tool-use ID of its call. The row matches it to the server
and call ID of the event, so swapped servers fail.
Record passing receipts per OS and architecture under
`app_tools_multi_server_routes` and `app_tools_multi_server_session_routes`.

An app system prompt qualifies separately too. The rows
`test_run_system_prompt` and `test_session_system_prompt` put one codeword in
the prompt and another in the workspace's `CLAUDE.md` and `AGENTS.md`. The
answer has to name only the first, also on the second turn of a session, and
the private file has to be gone afterwards. The run row repeats the check with
named servers. Record passing receipts under `app_tools_system_prompt_routes`
and `app_tools_system_prompt_session_routes`.

On December 23, 2026 the named server and system prompt rows, run and session,
passed on Linux (x86-64), macOS 27.2 (arm64) and Windows 11 (x64) with Claude
Code 2.1.357, Haiku and a qualification build of `0db32a60`. The other rows of
the file ran on the same build. They passed on Linux and macOS, except the
configured inventory row, which did not run on any of the three hosts. On
Windows the session row for the unlisted tool failed once, because Haiku called
the allowed `lookup` and the row allowed no call at all. The unlisted tool
never reached the app. Three repeats passed.

## Claude app tool sessions

Qualify sessions independently from one-shot runs. On each OS and architecture,
use the existing qualification build procedure with the temporary row in
`app_tools_session_routes` in `src/protocol/run-evidence.json`. Build from the
candidate under review and run the seven session rows with Haiku.

```sh
AGENT_SUBPROCESS_CORE_PATH=/path/to/qualification/core \
AGENT_SUBPROCESS_LIVE_APP_TOOLS=/path/to/claude \
PYTHONPATH=src/sdks/python/src:tests/live python3 -m unittest -v test_live_app_tools.AppToolsSessionQualification
```

In PowerShell, set the two executable variables with `$env:` and use the
Windows path separator in `PYTHONPATH`.

```powershell
$env:PYTHONPATH = "src/sdks/python/src;tests/live"
python -m unittest -v test_live_app_tools.AppToolsSessionQualification
```

| Row | What must happen |
| --- | --- |
| Three turns | Each turn has one distinct call ID, a started and completed event, and one matching entry in the app log. |
| Unlisted tool | The app log never contains the unlisted tool, and no event reports it as started or finished. Claude may call an allowed tool instead. If Claude makes no attempt, the row establishes only that the app received no such call. |
| Interrupt then next turn | Interrupt after the app sees its pending call. The turn ends interrupted and the next turn completes a different call. |
| Interrupt right after send | Interrupt without waiting for the turn to start. The turn ends interrupted or failed and no call reaches the app. The next turn completes a lookup. Claude may also call ping there, because the interrupted prompt stays in its conversation. |
| Close mid-call | Close after the app sees the call. The session closes and the app server exits. |
| App server death | The server exits after receiving a call. The session fails with `provider_error` and reason `app_server_lost`. |
| Earlier turn | The launcher replays the first turn's call just after the second turn's init. The relay refuses it and the app log shows only the two genuine calls. |

The launcher keeps the replay in memory and records only whether it was sent
and refused. Preserve the tool names, counts and booleans. Record the tested
CLI version and candidate revision with the receipt. Add passing rows only
after the checks pass on that OS and architecture.

All seven rows passed on December 22, 2026 on a lab Linux host (x86-64) with
Claude Code 2.1.353, Haiku and a regular release build of `177efed4`. The early
interrupt ended `interrupted`: Claude sent `init` for the prompt and then an
aborted result. In the next turn Haiku called ping before lookup, and both
calls belonged to the new prompt. The seven rows also passed on macOS 26.6.1
(arm64) with 2.1.354 and on Windows 11 (x64) with 2.1.353, on the same
qualification build as the run rows.

## Image input qualification

Set `AGENT_SUBPROCESS_LIVE_IMAGE_INPUT` to the absolute path of a signed-in
Claude CLI and `AGENT_SUBPROCESS_LIVE_SESSION_WORKSPACE` to a synthetic
workspace. The core and the SDK need a route row for the host, so qualify a
new one in a local build with a provisional row.

```bash
PYTHONPATH=src/sdks/python/src:tests/live python -m unittest -v test_live_image_input
```

The Claude rows use Haiku. `AGENT_SUBPROCESS_LIVE_IMAGE_MODELS` chooses the
models of the PNG and JPEG rows: a comma list of selectors, where `default`
passes no model and `haiku-id` passes Haiku's full ID as the CLI reports it.
Unset means `haiku`.

| Row | What must happen |
| --- | --- |
| One PNG, one JPEG, portrait 1080x1920 | Claude reads the random number that only the still shows. |
| Four stills with a repeated one | Claude reads all four numbers in attachment order. |
| Long replay | Three stills with about 1.5 MiB of base64 come back in one record. |
| Converted stills | One still over 2,000 pixels and one over 500 KiB return `unsupported_input`. No prompt is sent. |
| Broken still | The run returns `invalid_request` and no turn starts. |
| Cancel during the hold | The launcher keeps back the acceptance. The run ends `cancelled` and no prompt is sent. |
| Never accepted | The run returns `unsupported_input` after 30 seconds and no prompt is sent. |

The launcher records the kind of each turn record and the SHA-256 of each
image. Every answered row requires one held message, its replay with the same
digests in order, a result with zero turns and zero tokens, one prompt, one
replay of it and one result with a turn. No row may leave a file or folder
named after its session in the Claude configuration or the temporary folder.
Only names are checked, so a copy under another name would not be found.
The first rows on Linux and Windows searched only the `projects` folder.
Haiku sometimes misreads a digit, so an answer gets three tries with new
numbers, while the records have to be right on every try.

| OS | Restricted ephemeral Claude Haiku | Held-turn release | Guard with images |
| --- | --- | --- | --- |
| macOS | Pass | Pass | Closed |
| Linux | Pass | Pass | Closed |
| Windows | Pass | Pass | Closed |

On December 23, 2026 every row passed on macOS (arm64), on a lab Linux host
(x86-64) and on a lab Windows host (x64), with Claude Code 2.1.357, which
resolved `haiku` to `claude-haiku-5-5`. Linux and Windows used release
builds of `f9e65ac5`, macOS a build of `067781c8`. The answered rows took
1 to 3 seconds. All current Claude models are live-tested on macOS, only Haiku
on Linux and Windows.

On December 25, 2026 the one PNG and one JPEG rows ran with other models on
macOS (arm64), with Claude Code 2.1.357 and a debug core of `e4d14aa9`. The
image records were right in every run. Linux and Windows were not repeated.

| Selector | PNG | JPEG |
| --- | --- | --- |
| `haiku`, `sonnet`, `opus`, `fable` | Read at the first try | Read at the first try |
| No model, resolved to `claude-opus-5-6` | Read at the first try | Read at the first try |
| `haiku-id`, resolved to `claude-haiku-5-5` | Read at the second try | Failed once after three misreads (extra or split digits), then read at the second try of a rerun |

On macOS Haiku misread some stills, and sometimes answered one still with
the same number twice. The records of those runs show one image and one
prompt. In 96 direct CLI runs with one still, the input token count was the
same for every run of the same size, so no image was delivered twice.
Images up to 511,108 bytes came back unchanged and one of about 513,000
bytes was converted to JPEG. A side over 2,000 pixels was scaled down.

[`shouldQuery`](https://code.claude.com/docs/en/agent-sdk/typescript#sdkusermessage)
holds a message without a turn,
[`--replay-user-messages`](https://code.claude.com/docs/en/cli-reference)
returns the accepted messages and
[`DISABLE_COMPACT`](https://code.claude.com/docs/en/env-vars) turns
compaction off. The zero-turn result of a held message is observed behavior,
so the core checks it on every run.

### Codex images

These rows run with `gpt-6-luna` at low effort. Set
`AGENT_SUBPROCESS_LIVE_IMAGE_INPUT_CODEX` to the absolute path of a signed-in
Codex CLI and use the command above. The hook canary and the pins row change
`config.toml` and restore it. They run only with
`AGENT_SUBPROCESS_LIVE_CODEX_CONFIG=1`, on lab hosts. The managed hook row
needs `AGENT_SUBPROCESS_LIVE_MANAGED_HOOK`, the path of the file that the
hook writes.

| Row | What must happen | macOS | Linux | Windows |
| --- | --- | --- | --- | --- |
| Stills | One PNG, one JPEG, portrait, four with a repeated one, about 1.5 MiB of base64 and one over 2,048 pixels are answered in order. | Pass | Pass | Pass |
| Refusals | A broken still, a cancel during the hold and a withheld confirmation send no prompt. | Pass | Pass | Pass |
| Defaults | An omitted model and effort come from the catalog. | Pass | Pass | Pass |
| Long turn | A turn over 60 seconds after the release still succeeds. | Pass | Pass | Pass |
| Residue | No file under `CODEX_HOME` or the temporary folder holds the images, the prompt or the instructions, and `config.toml` is unchanged. | Pass | Pass | Pass |
| MCP and `notify` canary | Neither runs in an isolated thread, and both run in the control. | Pass | Pass | Pass |
| Hook canary | Trusted user hooks do not run in an isolated thread, and run in the control. | Not run | Pass | Pass |
| Pins through the product | A user configuration that inflates or compacts images has no effect. | Not run | Pass | Not run |
| Managed hook | It runs, and the image run is answered. | Not run | Pass | Not run |

On December 23, 2026 the rows ran on macOS (arm64), on a lab Linux host
(x86-64) and on a lab Windows 11 host (x64), with codex-cli 0.180.0 and
release builds of `e5d510fd`. Codex confirmed the images 0.87 to 2.73 seconds
after the launch and returned every still unchanged. The residue row searched
the files changed since the start of the run for plain and base64 pieces, so
it would not find a compressed copy. Both providers share the fixture, so
the Claude rows ran again on all three systems that day and passed. On Linux
the row with four stills needed a second try.

The JPEG row and the row with four stills failed on Linux and Windows until
the JPEG had 1024x512 pixels, as described below. The rows that had passed
before were not repeated after that change, so the tests come from different
commits:

| Tests | macOS | Linux | Windows |
| --- | --- | --- | --- |
| `e5d510fd` | None | All other rows | All other rows |
| Uncommitted, between `e5d510fd` and `1124e17a` | None | Hook canary, managed hook | None |
| `1124e17a` | All other rows | None | Hook canary |
| `00c2df83` | One JPEG, four stills, long turn | One JPEG, four stills, pins | One JPEG, four stills |

The uncommitted versions differ from `e5d510fd` in the picture margin and the
question. Both rows that used them send one PNG.

Models other than `gpt-6-luna` are not live-tested. The refusal for models
without image input is covered by fake App Server tests only.

#### Misread stills

Codex kept the stills unchanged and in order in every misread library run
below. The first tries failed because the model misread the pictures:

1. Dot matrix digits, as in the Claude rows: misread in 12 of 12 runs on
   macOS. The stills show four colored squares since then.
2. A JPEG of 512x128, then of 512x256 with a margin, with ordinary Huffman
   tables and with a clearer question: the JPEG row and the row with four
   stills failed all three tries, on Linux with both sizes and on Windows
   with 512x256.
3. The same picture at 1024x512, because the macOS runs in this table
   showed that the model misreads 512x256 as a PNG and through `codex exec` too.

| Squares | Route | macOS | Linux | Windows | Read right |
| --- | --- | --- | --- | --- | --- |
| JPEG 512x128 | Library | Not run | 1 of 6 | Not run | 1 of 6 |
| JPEG 512x256 | Library | Not run | 0 of 9 | 0 of 6 | 0 of 15 |
| JPEG 512x256 | Plain `codex exec --image` | 0 of 3 | Not run | Not run | 0 of 3 |
| PNG 512x256 | Library | 0 of 2 | Not run | Not run | 0 of 2 |
| PNG 512x256 | Plain `codex exec --image` | 0 of 1 | Not run | Not run | 0 of 1 |
| JPEG 1024x512 | Library | 4 of 5 | 3 of 3 | 2 of 2 | 9 of 10 |

The table counts the JPEG or the single PNG of a run, not the other stills
beside it. In the one miss at 1024x512, the answer left out the line for the
JPEG, and the second try passed. Both routes sent the image part in the same
form: the right media type, the unchanged file bytes and no `detail`. These
counts are small and do not show why the model misreads a still.

#### Hooks on macOS

There is no hook canary on macOS, because it would change the owner's Codex
configuration. The evidence there is indirect: a spike with codex-cli 0.180.0,
in which Codex reported no hook in the isolated thread and two runs of the
trusted user hooks in the control, and the Codex source, which limits
isolated threads to managed hooks.

#### Configuration overrides

On December 23, 2026 direct App Server runs on a lab Linux host with
codex-cli 0.180.0 checked the three configuration overrides against a user
configuration with the opposite values. Four stills with 112 KB of base64
came back as a record of 49.5 MB without the overrides and unchanged with
them. The user values compacted the thread before the prompt and after the
answer, and the overrides prevented both. Codex still reported the
compacted turns as completed, so the core stops on the compaction itself.

### Image rows with other features

Combining images with the usage guard stays closed. It needs proof that quota
expiry prevents delivery while the prompt write is blocked, and on Windows
that the deadline holds through completion of the overlapped pipe write.

The contained JPEG validator uses `zune-jpeg` 0.5.17 with strict mode and
platform SIMD disabled. It adds `zune-core` 0.5.5. The previous
`jpeg-decoder` 0.3.2 is in maintenance mode. The crate registry records
new stable zune JPEG and core releases in December 2026. RustSec showed
no applicable advisory for the selected versions.
[zune-jpeg registry](https://index.crates.io/zu/ne/zune-jpeg)
[zune-core registry](https://index.crates.io/zu/ne/zune-core)
[jpeg-decoder maintenance notice](https://github.com/image-rs/jpeg-decoder)
[RustSec](https://github.com/RustSec/advisory-db)
[Claude message contract](https://code.claude.com/docs/en/agent-sdk/typescript#sdkusermessage)

## Codex image generation

On December 25, 2026 one text prompt ran through the library on three systems.
The build was `5ba7bc7a` with codex-cli 0.180.0, the default model and the
route's effort. Each run returned one PNG of 1254x1254 pixels and left no copy
in the Codex home.

| System | Time | Configuration | Result |
| --- | --- | --- | --- |
| macOS 27.2 arm64 | 20 s | User configuration with 2 MCP servers and 13 plugins | Pass, configuration unchanged |
| Linux x86-64, lab host | 20 s | Added MCP server that leaves a marker when started | Pass, no marker |
| Windows 11 x64, lab host | 24 s | Added MCP server that leaves a marker when started | Pass, no marker |

Not tested live: the image limit, a content refusal, several images in one run,
and cancellation.

### Codex template images

On December 25, 2026 each system reused the PNG of its run above, unchanged,
with its `caBX` chunk. The build was `8a5583b3` with codex-cli 0.180.0 and the
default model. The prompt asked to recolour the blue cup red and to keep the
outline. Each run returned one PNG of 1254x1254 pixels.

| System | Time | Configuration | Result |
| --- | --- | --- | --- |
| macOS 27.2 arm64 | 24 s | User configuration with 2 MCP servers and 13 plugins | Pass, configuration unchanged |
| Linux x86-64, lab host | 22 s | Added MCP server that leaves a marker when started | Pass, no marker |
| Windows 11 x64, lab host | 22 s | Added MCP server that leaves a marker when started | Pass, no marker |

By eye, each result showed a red cup with the same outline. No run left a copy
in the Codex home. A matching picture does not prove that Codex used the
template. Several templates were not tested live.
