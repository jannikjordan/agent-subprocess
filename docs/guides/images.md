# Attach images

Send a PNG or JPEG with a prompt.

## Attach an image

```python
from agent_subprocess import Client, ImageInput, Prompt, RunRequest

prompt = Prompt.text(
    "Describe the large shape near the top.",
    images=(ImageInput.from_bytes(upload_bytes),),
)
result = await Client().run(RunRequest(
    "claude", workspace, prompt, model="haiku",
))
```

Image input works on the hosts listed under
[provider status](../providers.md#image-input). Elsewhere the example returns
`unsupported_input`. Call `list_providers(operation="run")` and check the
`image_input` entry of `ProviderInfo.feature_status(operation="run")` before
offering it.
Claude needs `model="haiku"`. For Codex, 0.180.0 or newer, pass `"codex"`
and any model that its catalog lists with image input, or omit the model to
use the catalog's default. For Claude, keep each image within 2,000 pixels per side and
500 KiB. Claude converts larger ones, and the core then refuses the run
before inference. Codex scales large images itself. The validated PNG or JPEG bytes go to the selected CLI,
which may forward image metadata along with the image. Claude Code could
keep a copy of its own: the [live rows](../verification.md#image-input-qualification)
check only for files named after the session. Use a fresh, ephemeral
restricted `prompt_only` request. Image combinations with schema, reports,
deltas, native tools, turn limits and the subscription usage guard are
excluded.
[Image input contract](../session-contract.md#image-input)
