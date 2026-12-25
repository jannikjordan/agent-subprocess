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

## Check support first

Image input works on the hosts listed under
[provider status](../reference/images.md#provider-image-support). Elsewhere the run returns
`unsupported_input`.

1. Call `list_providers(operation="run")`.
2. Read the `image_input` entry of
   `ProviderInfo.feature_status(operation="run")`.
3. Offer images only if it is available.

## Provider differences

| Requirement | Claude | Codex |
| --- | --- | --- |
| CLI version | See [provider status](../reference/images.md#provider-image-support) | 0.180.0 or newer |
| Model | Any model accepted by Claude Code | Any model its catalog lists with image input |
| No model given | Claude Code default | The catalog's default |
| Size per image | Up to 2,000 pixels per side and 500 KiB | Codex scales large images itself |

All current Claude models are live-tested on macOS, only Haiku on Linux and Windows ([evidence](../evidence/tools-and-images.md#image-input-qualification)).

⚠️ Claude converts larger images. The core then refuses the run before inference.

## What you can combine

Use a fresh, ephemeral, restricted `prompt_only` request. Images do not work
together with:

- ❌ schemas, reports or answer deltas
- ❌ native tools
- ❌ turn limits
- ❌ the subscription usage guard

## Where the image goes

- The validated PNG or JPEG bytes go to the selected CLI.
- ⚠️ The CLI may forward metadata inside the image.
- ⚠️ Claude Code could keep its own copy. The
  [live tests](../evidence/tools-and-images.md#image-input-qualification) check only for
  files named after the session.

More: [Image input contract](../reference/images.md#image-input)
