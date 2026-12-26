# Usage evidence

| Date | OS | CLI version | Result |
| --- | --- | --- | --- |
| 2026-12-21 | macOS arm64, Linux x64, Windows x64 | Claude 2.1.353, Codex 0.179.0 (Windows 0.178.0) | Run usage: see OS-specific limitations below |
| 2026-12-21 | macOS arm64 | Claude 2.1.353 | Native turn limit qualified on macOS; Linux/Windows Claude and all Codex cutoff routes unqualified |
| 2026-12-22 | macOS arm64, Linux x64, Windows x64 | Claude 2.1.353 (macOS app 2.1.354), Codex 0.179.0 | Claude turn usage passed; Windows Codex open |
| 2026-12-23 | Linux, Windows | Codex 0.180.0 | Linux turn usage passed; Windows failed |
| 2026-12-23 | macOS arm64, Linux x64, Windows x64 | Claude 2.1.357, Codex 0.180.0 | Usage guard passed; missing window not observed for Claude on Linux and Windows; session window not reported by macOS Claude or Codex on any OS; account correlation and unmodified Claude store not proven |
| 2026-12-21 | macOS arm64 | Claude 2.1.353, Codex 0.179.0 | Claude tool counts unknown; Codex restricted launches blocked initially, fresh prompt retry passed, workspace read not repeated, resume follow-up unqualified; configured text/tool failed initially then passed pre-terminal usage. Direct App Server pre-completion only; late updates and reasoning inclusion unverified |
| 2026-12-21 | Linux x64 | Claude 2.1.353, Codex 0.179.0 | Codex resume attribution failed; configured terminal counts unknown; late updates and reasoning inclusion unverified; direct App Server pre-completion only. Claude web search text mismatched, tool totals unknown, workspace read ineligible, configured failure not run; first close diagnostic hung (wrapper), repeat passed |
| 2026-12-21 | Windows x64 | Claude 2.1.353, Codex 0.178.0 | Codex resume attribution failed; configured terminal counts unknown, tool turn passed from the desktop session and timed out over SSH, late updates unqualified, caller pre-completion delivery unproven; Claude tool totals unknown and failure partial; debug stack overflow later fixed; close diagnostic refused |
| 2026-12-21 | Windows x64 | Claude 2.1.353, Codex 0.178.0 | Installer unavailable; guard probes failed and preflight failed on successful read; image input refused. Later guard/image rows supersede these results |
| 2026-12-23 | macOS arm64, Linux x64, Windows x64 | Claude 2.1.357 | Configured failure with nonzero counts passed; max-budget cutoff in direct runs yielded zero counts and cannot qualify the row |
| 2026-12-23 | Windows x64 | Codex 0.180.0 | Turn usage failed on all three attempts; resume not reached. Ephemeral user_cli and other approval modes unrun on all platforms |

## Run usage qualification

Local help was checked with Codex CLI 0.179.0 and Claude Code 2.1.353.
These versions record the check only. Usage discovery stays unavailable
until the corresponding live row passes.

Repeat the following rows on Linux, macOS and Windows. Select Haiku
explicitly for every Claude row. Use synthetic inputs and record CLI
versions, field presence, known zeros, final totals and delivery order.

| Provider | Route and case | Expected witness |
| --- | --- | --- |
| Claude and Codex | Restricted `prompt_only`, fresh ephemeral and fresh persistent | Current invocation or turn totals with a terminal usage event and summary. |
| Claude and Codex | Restricted `prompt_only`, resume after nonzero prior usage | Counts describe the resumed invocation or exec turn. Prior usage is excluded. |
| Claude and Codex | Restricted tool turn where permitted, including `workspace_read` on macOS | Usage stays attributable with tools. Verify unique invocations if the native surface exposes complete coverage. |
| Claude | Configured ephemeral text and controlled tool turn | Attested prompt/result attribution, native turns and invocation counts. Check failure accounting with an attributable result. |
| Codex | Configured ephemeral text and controlled tool turn | Same-thread empty baseline, pre-terminal samples where delivered, final increment and close order. |
| Codex | Configured ephemeral turn with successive late usage updates (not yet run) | A later partial update clears omitted fields from usage events and the terminal summary. |
| Codex | Direct App Server fresh and resumed turns | Prove baseline and final totals separately for fresh and nonzero resumed threads. Any resume witness is provider-only. |

Compare Claude's cache reads and writes with regular input. For Codex,
verify which cached and reasoning counts are already included in the input
and output counts. Record the order of native completion, the last cumulative
update and the resume response. A pre-completion reading alone leaves final
token counts unknown. Mark fields or cells unqualified when attribution,
baseline or completion order cannot be proved. Record `live_usage` only
when a correlated native sample arrives before native completion. Add default
route receipts to `src/protocol/run-evidence.json` and regenerate the tables.

### macOS arm64, 2026-12-21

Claude Code 2.1.353 used `--model haiku` (reported model
`claude-haiku-5-5`). Codex CLI 0.179.0 used `gpt-6-luna` with low
effort. These versions identify the runs. All 13 harness launches left
the guarded settings unchanged. The harness archived one persistent
Codex thread and removed the scratch run.

Claude counts below list regular input, cache reads, cache writes and
output in that order. Each restricted run emitted one usage event before
`finished` with the same counts as its terminal summary. The cache
counters were separate from regular input.

| Route | Result | Witness |
| --- | --- | --- |
| Claude restricted ephemeral prompt | Pass | `2 / 649 / 2373 / 3`, one turn, zero tool calls. |
| Claude restricted persistent prompt | Pass | `2 / 3022 / 0 / 3`, one turn, zero tool calls. |
| Claude restricted resume | Pass | Same session, `2 / 3021 / 51 / 3`, one turn, zero tool calls. The prior invocation also used three output tokens and the resumed total was three. |
| Claude restricted ephemeral workspace read | Pass for token and turn accounting | Returned the synthetic file marker. `4 / 9036 / 2585 / 140`, two turns. Complete tool-instance coverage was unverified, so the public tool count stayed unknown. |
| Claude configured ephemeral text and tool | Pass for token and turn accounting, with the failure case in the follow-up below | Both succeeded with matching usage events and summaries. Text reported `2 / 13573 / 20641 / 3` and one turn. The tool case returned the fixture marker and reported `4 / 46892 / 19573 / 365` and two turns. Tool totals stayed unknown. |
| Codex restricted ephemeral, persistent and workspace read | Blocked before launch | The core returned `permission_denied`. The prescribed workspace had a project `.codex` marker on its ancestor chain, which the restricted workspace gate rejects. Resume was skipped because the persistent run produced no session. |
| Codex configured ephemeral text and tool | Fail | Both emitted correlated pre-completion samples, then a turn-only usage event at completion. The last live samples had input, cached input and output of `21919 / 11520 / 5` for text and `43924 / 33414 / 45` for the tool case. Cache writes and reasoning were zero. Both ended with `protocol_error` and retained the last live counts as partial usage. A text repeat confirmed the CLI missed the two-second exit and settlement budget. |
| Codex configured successive late updates | Unqualified | No successive late updates were observed. |
| Codex direct App Server fresh and resumed | Pre-completion evidence only | An empty fresh thread emitted cumulative input, cached input and output of `20182 / 11520 / 6` before completion. The resume response contained the prior completed turn. The prior usage sample replayed after that response and before the resumed turn started. The resumed sample had cumulative `41545 / 31666 / 12` and native last-turn counts of `21363 / 20146 / 6`, before completion. The cumulative difference matched the last-turn counts. `totalTokens` equaled input plus output with nonzero cached input, confirming cached input is included. Reasoning and cache writes were zero, leaving nonzero reasoning inclusion unverified. Neither turn delivered a distinct post-completion update during the observation window. |

### Codex follow-up on macOS arm64, 2026-12-21 (#274)

A lab macOS host (26.6.1) ran base revision `336d2c5` with local timing
probes in the debug core, Codex CLI 0.179.0 and `gpt-6-luna` at low effort.
The restricted workspace and its ancestors had no project `.codex` marker.
The harness reported no changes to guarded settings, archived both
persistent threads and removed the scratch runs.

Counts below are input, cached input and output. Every sample included
zero cache writes and zero reasoning tokens. Direct App Server
`totalTokens` equaled input plus output with nonzero cached input.
Nonzero reasoning inclusion remains unverified.

| Route | Result | Observed order and counts |
| --- | --- | --- |
| Restricted fresh ephemeral prompt | Pass for terminal usage | Native `turn.started`, then `turn.completed.usage` with `11261 / 6656 / 5`, then one SDK usage event, then `finished` with a matching summary. One turn, zero tool calls. No separate native usage update. |
| Restricted fresh persistent prompt | Pass for terminal usage | Same order and counts as fresh ephemeral. |
| Restricted resume | Unqualified | Same session and event order. Native completion and the SDK summary reported `22538 / 17914 / 10`, including cumulative output after a prior five-token turn. The SDK reported one turn and zero tool calls. |
| Configured ephemeral prompt | Pass for pre-terminal usage | The default launch refused with `workspace_untrusted` before inference. A retry used a process-local trust entry. Native usage `15770 / 9856 / 5` arrived at 2.400 s, native completion at 2.401 s and stdin close started at 2.402 s, all relative to row start. The SDK emitted a matching live reading, then a turn-only usage event. The CLI exited zero at 2.421 s and settlement completed at 2.422 s. No post-completion usage arrived. `finished` succeeded with one turn and unknown terminal token counts. |
| Direct App Server fresh | Pre-completion evidence only | An empty thread reply, then turn start, then a correlated update of `13616 / 8960 / 5`, then completion 9 ms later. No usage update during the two-second post-completion window. |
| Direct App Server cold resume | Pre-completion evidence only | Resume replied with the prior completed turn, then replayed the prior usage before turn start. The next update reported cumulative `32605 / 22573 / 10` and last-turn `18989 / 13613 / 5`. The cumulative difference matched the last-turn counters. Completion followed 3 ms later, with no usage update during the two-second post-completion window. |

The configured retry settled in about 20 ms, within the production close
budget. A separate configured tool turn and successive late updates were
outside this follow-up.

### Claude configured failure and Codex configured close on macOS arm64, 2026-12-21 (#291)

The core at `60c4e1a` ran with Claude Code 2.1.353 (`--model haiku`, reported
`claude-haiku-5-5`) and Codex CLI 0.179.0 (`gpt-6-luna`, low effort) in
synthetic workspaces. Claude ran inside the GUI session. Codex used a
process-local trust entry. No settings file changed.

| Route | Result | Witness |
| --- | --- | --- |
| Claude configured failure | Pass | A configured run with an unavailable Haiku model name produced one native assistant error result. The SDK emitted a usage event with zero counts and one turn before `finished`, and the run returned `provider_error`. |
| Codex configured text close | Pass | Production budget: success, native usage `16162 / 9856 / 5` before completion, then a turn-only usage event, then `finished`. |
| Codex configured tool turn | Pass | A shell read of the fixture file succeeded. Cumulative live samples `16178 / 9856 / 35`, then `32420 / 26031 / 51`, then a turn-only usage event. Terminal token counts stayed unknown. |
| Codex close diagnostic, text | Fast close | `close_started` and `stdin_eof` at 1927 ms, `stdout_eof` and `native_exit` (status 0) at 1946 ms, `tree_settled` 1946 ms, `tree_reaped` and `close_verdict` (status 0) at 1947 ms. |
| Codex close diagnostic, tool turn | Fast close | `close_started` and `stdin_eof` at 3587 ms, `stdout_eof`, `native_exit` and `tree_settled` at 3606 ms, `close_verdict` status 0 at 3607 ms. |

The diagnostic ran through a wrapper that started the debug core with
`--observe-codex-close=native` and kept only the core's stderr. Every stage
settled within about 20 ms of the close start, so the production budget
needs no change on this host. The launch used no `tests/live/live-run` launch
slot, so the harness settings guard was replaced by a digest comparison of
the CLI settings files before and after each run.

### Claude configured failure with nonzero counts, 2026-12-23 (#295)

Claude Code 2.1.357 ran with `--model haiku` (reported `claude-haiku-5-5`)
through the SDK. A pass-through launcher gave the CLI
`CLAUDE_CODE_MAX_OUTPUT_TOKENS=60` and noted the native result counts. The
core never sets that limit itself. After three continuations Claude ended the
turn with a `max_output_tokens` assistant error and one result with
`is_error: true` and four turns. The SDK returned `provider_error` and
emitted one usage event before `finished`, equal to the summary and to the
native counts. Counts are input, cache reads, cache writes and output.

| Route | Result | Witness |
| --- | --- | --- |
| macOS arm64, configured ephemeral failure | Pass | `8 / 87060 / 51400 / 240`, four turns. |
| Linux x64, configured ephemeral failure | Pass | `8 / 48949 / 58095 / 240`, four turns. |
| Windows x64, configured ephemeral failure | Pass | `8 / 58136 / 66136 / 240`, four turns. |

A native `--max-turns 1` cutoff in a macOS configured run also reported
nonzero counts (`2 / 15236 / 16682 / 77`, two turns). Direct runs stopped by
`--max-budget-usd` ended in `error_max_budget_usd` with zero counts after
real inference, so that lever cannot qualify the row.

Repeat with `python -m unittest tests.live.test_live_claude_failure_usage`. Its
docstring names the two variables it needs.

### Configured Codex close diagnostic

For the configured text and controlled tool cases, first measure close with
the current production budget. If the close times out, repeat in a guarded
scratch workspace with the debug core's `--observe-codex-close=native`
argument and the same configured run request. The guarded macOS
`tests/live/live-run` launcher accepts `codex_close_diagnostic="native"` for
this launch. On Linux, start the debug core directly. It requires kernel
child subreaping and readable child lists before accepting a request, and
reaps descendants that leave the provider group. The Windows core refuses
diagnostic arguments before starting any provider.
Use the core's stdio protocol and keep stdin open for cancellation until the
terminal result. Drain stderr and retain only `codex-close` timing records.
Use the `=wrapped` variant if the configured executable is a wrapper.
In a direct launch the wrapper stage is absent. In a wrapped launch
the core measures the wrapper and leaves native exit unobserved unless
the harness can witness it independently.

Retain timings and status for stdin EOF, validated stdout EOF, native exit,
wrapper exit and tree settlement. The `close_verdict` status is zero for a
validated clean close. `tree_reaped` also records cleanup after failures.
The diagnostic extends the observation window to at most 60 seconds after
the close starts, within the caller's deadline. The core retains process
containment and reaps on cancellation or expiry. The diagnostic returns
no successful run result.
Qualification requires a conclusive observation for the route. Raise the
production budget only for a stage that the timing identifies as slow.

On the lab Linux host (December 21, 2026, codex-cli 0.179.0), the debug core
ran directly with `--observe-codex-close=native` through the SDK and a
wrapper that kept only `codex-close` stderr records. Both configured cases
used a granted scratch workspace and a direct launch (`wrapped` false).
Times below are milliseconds after close started. Status zero came from
`native_exit` and `close_verdict`.

| Case | stdin EOF | stdout EOF | native exit (status) | tree settled | verdict |
| --- | --- | --- | --- | --- | --- |
| Text | 0 | 24 | 24 (0) | 39 | 0 |
| Controlled tool turn | 0 | 23 | 23 (0) | 38 | 0 |

Production-budget runs of the same requests closed without a timeout. A
first diagnostic attempt hung until the 60 second window because the
capture wrapper filtered stderr through a process substitution that held the
pipe open. That attempt measured the wrapper and is excluded. No stage was
slow, so the close budget needs no change.

### Lab Linux host x86-64, 2026-12-21

The Python SDK and debug core at `bbe14d9` used synthetic workspaces.
Claude Code 2.1.353 selected Haiku explicitly and reported
`claude-haiku-5-5`. Codex CLI 0.179.0 used `gpt-6-luna` with low effort.

Claude counts list regular input, cache reads, cache writes and output.
Codex counts list input, cached input, cache writes, output and reasoning.
Each successful restricted SDK run below emitted one usage event matching
its terminal summary. Claude usage came with the native result. Codex exec usage came
with `turn.completed`. In both cases the SDK usage event preceded
`finished`. The SDK received no additional usage events on these routes.

| Route | Result | Witness |
| --- | --- | --- |
| Claude restricted ephemeral prompt | Pass | `2 / 649 / 2206 / 4`, one turn, zero tool calls. |
| Claude restricted persistent prompt | Pass | `2 / 2855 / 0 / 4`, one turn, zero tool calls. |
| Claude restricted resume | Pass | Same session, `2 / 2854 / 41 / 4`, one turn, zero tool calls. The preceding invocation also reported four output tokens. |
| Codex restricted ephemeral prompt | Pass | `11202 / 6656 / 0 / 5 / 0`, one turn, zero tool calls. |
| Codex restricted persistent prompt | Pass | `11202 / 6656 / 0 / 5 / 0`, one turn, zero tool calls. |
| Codex restricted resume | Fail for usage attribution | Same thread, `22420 / 17855 / 0 / 10 / 0`. The output total included the previous turn's five tokens. Usage discovery stays unavailable for resume. |
| Claude restricted ephemeral with `web_search` | Usage observed | Init listed only `WebSearch`. The two-turn public-query run succeeded with `4 / 4803 / 3103 / 244`. The response did not match the exact requested text and the tool count stayed unknown. This supplies no native-tool receipt. |
| Restricted workspace tool turns | Ineligible | The `workspace_read` profile is unavailable on Linux. |
| Claude configured ephemeral text and tool | Incomplete | The text run reported `2 / 10990 / 14881 / 4` and one turn. Two tool runs reported `4 / 38836 / 16777 / 199` and `4 / 40641 / 16812 / 187`, each with two turns. The project fixture run returned the marker. Tool counts stayed unknown. An attributable native failure result was untested. |
| Codex configured ephemeral text and tool | Pass for pre-terminal usage | A scratch workspace under the temporary folder received a verified native trust grant through `grant_workspace_trust`, and the revoke restored the profile (same file hash before and after). Both runs succeeded with the production close budget. Each emitted correlated pre-completion samples before `finished`. The text run read input, cached input and output of `16161 / 9856 / 5`. The tool run (a shell `cat` under `auto_deny`) read `16174 / 9856 / 45` then `32417 / 26027 / 50`. Cache writes and reasoning were zero. A turn-only usage event followed at completion, so terminal token counts stay unknown. |
| Codex configured successive late updates | Unqualified | No successive late updates were observed in either run. |
| Claude configured failure accounting | Not run | No safe lever produced an attributable native failure result with counts. The core refuses project settings that cap output (`env.CLAUDE_CODE_MAX_OUTPUT_TOKENS`) with `unsupported_setting`. |
| Codex direct App Server fresh and resumed | Pre-completion evidence only | An empty fresh thread reported cumulative input, cached input and output of `14534 / 9856 / 5` before completion. A new process resumed the same thread, reported the prior completed turn in its reply, and replayed those counts before the next turn. The new cumulative sample `29090 / 24387 / 10` preceded completion and its increment matched native last-turn counts `14556 / 14531 / 5`. No post-completion update arrived in either two-second observation window. Both processes exited zero and the thread was archived. |

The tested Codex exec JSON mapper starts its baseline at zero and
accumulates increases in the native cumulative counters through completion.
The restricted resume run did not exclude the prior usage.
[Codex exec usage mapping](https://github.com/openai/codex/blob/rust-v0.179.0/codex-rs/exec/src/event_processor_with_jsonl_output.rs#L666-L724)

For Codex App Server, `totalTokens` equaled input plus output with
nonzero cached input, confirming cached input is included. Reasoning and
cache writes were zero in both direct turns. Nonzero reasoning inclusion
remains unverified.

### Lab Windows host x64, 2026-12-21

The Python SDK and a debug core at `60c4e1a` used synthetic workspaces on
Windows 11 x64. The `tests/live/live-run` harness needs POSIX locks, so a
scratch driver launched the SDK directly and compared the hashes of the
Claude and Codex configuration files before and after. They were unchanged.
Claude Code 2.1.353 selected Haiku explicitly and reported
`claude-haiku-5-5`. Codex CLI 0.178.0 used `gpt-6-luna` with low effort.
These versions identify the runs.

Claude counts list regular input, cache reads, cache writes and output.
Codex counts list input, cached input, cache writes, output and reasoning.

| Route | Result | Witness |
| --- | --- | --- |
| Claude restricted ephemeral prompt | Pass | `2 / 649 / 2305 / 4`, one turn, zero tool calls. One usage event preceded `finished` and matched the summary. |
| Claude restricted persistent prompt | Pass | `2 / 649 / 2204 / 4`, one turn, zero tool calls. Exactly one usage event preceded `finished`, equal to the summary in every field and to native `result.usage` and `num_turns`. |
| Claude restricted resume | Pass | Same session. A resumed `OK` reply reported `2 / 2953 / 43 / 4`, equal to the prior invocation's output of four. A resumed `AGAIN` reply reported seven output tokens, so the counts were per invocation. In a follow-up run, `2 / 2852 / 42 / 7` after a prior output of four came with exactly one usage event before `finished`, equal to the summary and to native `result.usage` and `num_turns`. |
| Codex restricted ephemeral and persistent prompt | Pass | `11578 / 6656 / 0 / 5 / 0`, one turn, zero tool calls. Exactly one usage event preceded `finished`, equal to the summary and to native `turn.completed.usage`. |
| Codex restricted resume | Fail for usage attribution | Same thread, `23182 / 18235 / 0 / 11 / 0`. The output total included the previous turn's five tokens. Usage discovery stays unavailable for resume. |
| Claude configured ephemeral text and file read | Incomplete | Both succeeded with matching usage events and summaries. The file read returned the fixture marker and reported `4 / 45506 / 16630 / 154` and two turns. Tool counts stayed unknown. |
| Claude configured failure | Partial | An unknown model produced an attributable native failure result with `provider_error`, zero token counts and one turn. A failure with nonzero counts was not obtained. |
| Codex configured ephemeral text | Pass for native pre-terminal usage | The default launch needed a native trust grant, applied and revoked through the SDK. Native `thread/tokenUsage/updated` with `16379 / 10112 / 0 / 5 / 0` preceded native `turn/completed` by 1.5 ms. The caller received the live event 0.5 ms after that completion was read, so delivery to the caller before completion is not shown. A turn-only usage event followed, and terminal token counts stayed unknown. |
| Codex configured tool turn | Pass for pre-terminal usage | At `60484c9`, from a signed-in desktop session under `auto_deny`, a shell read returned the synthetic file marker. Native samples `16423 / 10112 / 0 / 50 / 0` and `32929 / 26532 / 0 / 63 / 0` preceded native completion. The SDK emitted both, then a turn-only usage event, then `finished`. The second reading reached the caller 0.9 ms after native completion was read. One turn; terminal token and tool counts stayed unknown. Over SSH the command runner timed out, with `codex exec` and a direct App Server client as well. |
| Codex configured successive late updates | Unqualified | No successive late updates were observed. |

A follow-up run at `30a18a5` used pass-through `claude.exe` and `codex.exe`
wrappers first on `PATH` that timestamped native stdout on the same system
clock as the SDK driver. It recorded the Claude persistent and resume and the
Codex restricted counts in the table. In the configured Codex run, trust was
granted and revoked through the SDK. The native usage sample arrived before
native turn completion, but the SDK caller received the live event after it.
Configuration file hashes matched before and after.

The debug core overflowed its 1 MiB main thread stack on every configured
Claude run (`thread 'main' has overflowed its stack`), which the SDK
reported as `core_error`. A copy of the debug core with a 64 MiB stack
reserve in its PE header passed the same runs, and the release core with
the default stack passed a configured Claude text run. The restricted runs
and the configured Codex runs were unaffected. The overflow was fixed on
December 23, 2026.

Configured Codex close diagnostic: the Windows core refuses diagnostic
arguments, as the previous section states. Running it with
`--observe-codex-close=native` printed its refusal and exited with status 2.
The stdin, stdout, native exit and settlement timings were not recorded.

CLI installation: `install_cli()` returned `installer_unavailable` with
reason `unqualified_platform`, remedy `manual_install` and the setup URL,
and started no installer.

Usage guard: a settled quota-only read returned a weekly Codex window and no
session window, and no Claude windows. Every guarded Claude and Codex run
returned `usage_probe_failed` within one second, before inference, with
the route receipts enabled in a local build. The core also ends its
preflight in `auth_check_failed` after a successful read, so no allowed
run could pass on any system with that code. The later usage guard rows
replace this result.

Image input: with a local route receipt for Claude Haiku on Windows, the
core of that build still returned `unsupported_input` before launch,
because it had no native acceptance adapter. The
[later rows](tools-and-images.md#image-input-qualification) replace this result.

Native turn limit: skipped. `workspace_read` is refused on Windows, so the
route has no eligible restricted tool turn.

## Native turn limit qualification

Use the installed Claude Code with Haiku selected explicitly. Use a
synthetic file and a prompt that invokes an allowed read tool. Record the
CLI version, whether print help lists `--max-turns`, native result, exit
status, usage and process cleanup before adding a receipt to
`src/protocol/run-evidence.json`.
Record which cap values the CLI accepted and what each run did. The
library accepts positive signed 32-bit values. Claude Code 2.1.353 on
macOS arm64 accepted `--max-turns 0` and `--max-turns 2147483648` in
direct Haiku runs, each of which succeeded after one reported turn.
Fresh ephemeral Claude `workspace_read` runs on macOS passed on December 21,
2026 (table below). Every other route refuses the option.

Discovery and inventory require Claude Code 2.1.353 or later and validate
the other scoped options in help before inference. Verify that Claude honors
the cap even when help omits it. Check result attribution, complete output
drain and exit status. At cutoff, verify `is_error: true`, subtype
`error_max_turns` and a count equal to the cap. A count one above the cap
also qualifies when the terminal reason is `max_turns`. The core returns
`protocol_error` for larger counts, after the extra turns may already have
run.

| Provider and route | Case | Status |
| --- | --- | --- |
| Claude Haiku, macOS fresh ephemeral `workspace_read` | `max_turns=1` with an allowed tool call and answer text before cutoff. Verify `limit_turns` and the partial answer. | Passed December 21, 2026 (macOS arm64, Claude Code 2.1.353, SDK entry point through a pass-through recorder): native `error_max_turns`, `is_error: true`, terminal reason `max_turns`, `num_turns: 2`, exit status 1, stdout drained and no provider process left. The SDK returned `limit_turns` with the partial answer after one tool call, with one usage event before `finished`. |
| Claude Haiku, macOS fresh ephemeral `workspace_read` | `max_turns=1` with an allowed tool call and no answer text before cutoff. Verify `limit_turns` and empty partial text. | Passed in the same session: the same native cutoff record, `num_turns: 2`, exit status 1, stdout drained and no provider process left. The SDK returned `limit_turns` with empty partial text after one tool call. |
| Claude Haiku, macOS fresh ephemeral `workspace_read` | Verify `limit_turns` on controlled cutoff runs with caps of 2 and 3. Record the reported counts. As a control, a cap above the need must finish normally. | Passed in the same session: caps 2 and 3 returned native `error_max_turns`, `is_error: true`, terminal reason `max_turns`, `num_turns` 3 and 4 and exit status 1; the SDK returned `limit_turns` with empty partial text after two and three tool calls. A control with cap 6 ended with `success`, `is_error: false`, `num_turns: 2`, exit status 0 and the expected answer. Stdout drained and no provider process was left in each run. |
| Claude Haiku, Linux and Windows | Tool-using cutoff awaits an eligible restricted tool route. On the lab Linux host (December 21, 2026), a `max_turns=2` request on Claude and Codex `prompt_only` returned `limit_unsupported` before launch, so no cutoff row could run. | Unqualified |
| Codex, all platforms | Native enforcement awaits a verified control. | Unqualified |

## Interactive turn usage qualification

Opt-in checks in `tests/live/test_live_turn_usage.py` compare SDK summaries with
native counters. Set `AGENT_SUBPROCESS_LIVE_TURN_USAGE=1`, the absolute
`AGENT_SUBPROCESS_LIVE_SESSION_CLAUDE` and
`AGENT_SUBPROCESS_LIVE_SESSION_CODEX` paths, and
`AGENT_SUBPROCESS_LIVE_SESSION_WORKSPACE` to a pre-trusted scratch workspace
with a readable file. The app-only row needs an app-session qualification
build. Rows use Haiku or gpt-6-luna with low effort. The recorder saves numeric
observations, and the tests print counts, booleans and outcomes. Add a route
receipt after its row passes. Installed help was checked with Codex CLI
0.179.0 and Claude Code 2.1.353.

On December 22, 2026, every row compared five turns with the native
counters: two with a tool call, one interrupted at an approval, the next
one, and one after a cold resume. App-only rows compared two turns with one
app call each.

| Route | macOS arm64 | Linux x86-64 | Windows x64 |
| --- | --- | --- | --- |
| Claude, persistent `ask` | Passed | Passed | Passed |
| Claude app tool session | Passed | Passed | Passed |
| Codex, persistent `ask` | Passed | Passed | Open |

Claude Code was 2.1.353 (2.1.354 for the macOS app session) and Codex CLI
0.179.0. On December 23, the Codex row passed again on Linux with 0.180.0 and
failed three of three times in a Windows desktop session with the same version.
There Codex sends no usage sample for an interrupted turn. The next sample
includes the tokens of both turns, so the SDK reports both as unknown instead
of a wrong count. The Windows row stays open, and resume was not reached
there. Ephemeral `user_cli` sessions and other approval modes have not run.

[Codex App Server protocol](https://learn.chatgpt.com/docs/app-server)
[Claude Code stream JSON](https://code.claude.com/docs/en/headless#stream-responses)

## Subscription usage guard

`tests/live/test_live_usage_guard.py` runs the witnesses with explicit
`model="haiku"` on Claude and `gpt-6-luna` at low effort on Codex. A
pass-through launcher notes prompts and model output. Each platform and
provider needs these rows for every window it opens:

- allowed: the threshold is above the reading, and the run answers
- refused: the threshold is below the reading, under both policies. The
  launcher sees no prompt and no model output. An all-zero reading leaves
  this row open.
- missing window: `"refuse"` starts no inference, `"allow"` answers
- Claude only, old record: with the refresh blocked, a record older than
  90 seconds refuses. With the refresh, the same state gets a new reading.

| OS | Provider | Allowed | Refused | Missing window | Old record | Session | Weekly |
| --- | --- | --- | --- | --- | --- | --- | --- |
| macOS | Claude Haiku | Pass | Pass | Pass | Pass | Not reported | Pass |
| macOS | Codex | Pass | Pass | Pass | Not applicable | Not reported | Pass |
| Linux | Claude Haiku | Pass | Pass | Not observed | Pass | Pass | Pass |
| Linux | Codex | Pass | Pass | Pass | Not applicable | Not reported | Pass |
| Windows | Claude Haiku | Pass | Pass | Not observed | Pass | Pass | Pass |
| Windows | Codex | Pass | Pass | Pass | Not applicable | Not reported | Pass |

These rows passed on December 23, 2026 on macOS 27.2 (arm64), Linux
(x86-64) and Windows 11 (x64) with Claude Code 2.1.357 and codex-cli
0.180.0, each with a build of `067781c8`. The Claude account on Linux and
Windows reported both windows, so no missing window was observed there. An
old record refuses under both policies. In an earlier build, the first Claude
run on Linux and Windows started without a usage record and passed with a new
one. Refusals took about 2 to 3 seconds on Codex and 0.4 to 3 seconds on
Claude.

The Codex account check no longer uses an empty state directory. With one,
App Server indexed all saved sessions again before it answered: 8 to 10
seconds on a Mac with 661 sessions, 0.1 to 0.2 seconds with Codex's own.
On all three systems, four inventories with usage ran next to an active
`codex exec`. Each took 1.6 to 2.7 seconds, and the session finished
normally without a database or lock message.

Six guarded Claude runs over about 80 seconds passed on each system with
cached readings. On Linux, a stored profile time set back by three days made
Claude refresh its profile. The run that did so passed. Guarded runs in the
following 20 seconds returned `usage_unavailable`, because the cached reading
was older than the new profile time. Claude did not refresh a profile that
was 16 hours old.

Not proven: that `codex exec` uses the account that App Server reported,
that Claude's `.claude.json` is unmodified, and the windows marked as not
reported. The guard recognizes `workspaceRoutingReady`, the value in the tagged Serde
declaration and generated schema.
[Account routing](https://github.com/openai/codex/blob/rust-v0.179.0/codex-rs/app-server-protocol/src/protocol/v2/account.rs#L672)
[Quota response](https://github.com/openai/codex/blob/rust-v0.179.0/codex-rs/app-server-protocol/src/protocol/v2/account.rs#L392)
[Quota reader](https://github.com/openai/codex/blob/rust-v0.179.0/codex-rs/app-server/src/request_processors/account_processor.rs#L1215)
[Notification declaration](https://github.com/openai/codex/blob/rust-v0.179.0/codex-rs/app-server-protocol/src/protocol/v2/account.rs#L703)
[Generated notification schema](https://github.com/openai/codex/blob/rust-v0.179.0/codex-rs/app-server-protocol/schema/json/v2/AccountUpdatedNotification.json)
