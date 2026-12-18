# Small vision models for a desktop control loop

Measurements on **aspire** (AMD Ryzen 7 5825U, 8 physical cores, 30 GB RAM,
**CPU-only**, no GPU), Ubuntu 26.04, Ollama, via `/api/chat`.

Input image: a real frame captured from this project's own ScreenCast pipeline
(`/tmp/deskdive-linux-stream.png`, 1920x1080, ~54% non-black).

## Summary

| Model | Params | Vision | Thinking | Text-only | 512px frame | 768px frame |
| --- | --- | --- | --- | --- | --- | --- |
| `lfm3-vl:2b` | 1.7B (1.48 GB) | yes | yes | 286 ms | **3.6–4.7 s** | ~10 s |
| `lfm3-omni:2b` | 1.7B (2.05 GB) | yes | no | — | ~9.2 s | — |
| `qwen3:1.7b` | 1.7B | **no** | yes | — | n/a | n/a |
| `lfm3:1.7b` | 1.7B | **no** | yes | — | n/a | n/a |

`qwen3:1.7b` and `lfm3:1.7b` have `capabilities=['completion','tools','thinking']`
— **no `vision`**. They cannot see the screen at all, so they are only usable as
planners over text extracted elsewhere.

## The dominant cost is image tokens, not generation

A 1920x1080 frame is not one token. Measured token counts and times:

| Input | Prompt tokens | Prompt time | Total |
| --- | --- | --- | --- |
| text only (14 tok) | 14 | — | **286 ms** |
| 384px frame | 106 | 3.7 s | 4.3 s |
| 512px frame | 166 | 3.3–4.5 s | 3.6–4.7 s |
| 768px frame | 358 | 9.3 s | 10.2 s |

**Roughly 25–40 ms per image token on this CPU.** Frame size is the single
biggest lever: downscaling 1080p to ~512px wide cuts the bill by more than half,
and below ~384px the model starts losing the text it needs to read.

## Thinking tokens are pure waste for this task — and worse than waste

With `think=true`, `lfm3-vl:2b` generated 60 reasoning tokens to produce an
**empty** answer (it hit `num_predict` while still thinking):
`eval_tok=60, total=5.6 s, content=''`.

With `think=false`, the same question answered in 11 tokens.

Disabling thinking is mandatory here. Any integration must set `think: false`
and treat an empty `message.content` as a failure, not an answer.

## Reasoning quality is the real limit, not speed

At 512–768px the model is vague and often wrong:

| Question | Answer | Reality |
| --- | --- | --- |
| "What app is open?" | "A chat application with a dark theme" | an Ollama Agent window |
| "What app is open?" | "VS Code" | same window, different guess |
| "How many windows are visible?" | "2\nGUESS" | `xwininfo` reports 5 mapped windows |
| "Bounding box of the top-left window (normalized)" | `[0, 0, 1000, 1000]` | the entire screen — unusable |

The grounding answer is the decisive one: it returned **the whole frame** as the
box. A model that cannot localise a widget cannot drive a pointer, however fast
it is.

## What this means for the control loop

- **Frame capture is not the bottleneck.** The pipeline sustains ~9 fps
  (`watch --fps 10` → 8.97 fps measured). A 1.7B VLM on CPU is ~30x slower.
- **Do not put the VLM in the action loop.** At 4 s per decision, a click-then-
  look loop cannot converge on anything time-sensitive. Use it as an occasional
  describer ("what is on screen", "did that dialog appear"), not as the motor.
- **Grounding needs a dedicated model or OS state.** Precise clicking should use
  accessibility data (`xwininfo`, AT-SPI) or a purpose-built grounding model —
  upstream DeskDive uses `Qwen3.5-4B` via `engine/grounder` for exactly this and
  its own notes say it "missed all four dialog controls".
- **Budget real memory.** `lfm3-vl:2b` holds ~2.2 GB RSS while loaded and used
  ~480% CPU across 8 cores during a single inference. On a 30 GB box under
  load average 6.5, expect the slower end of every range above.

## Practical recommendation for aspire

1. Use **`lfm3-vl:2b` with `think: false`** and frames scaled to **512px** wide
   for description. Expect **~4 s**.
2. Never ask it for coordinates. Use `xwininfo`/AT-SPI for targets and let the
   model pick among *named* elements.
3. Keep the frame pipeline at 5–10 fps and **drop** frames: a 4 s consumer needs
   the latest frame, not a queue of stale ones (`FrameStream` already does this).
4. If real-time vision is needed, it belongs on **nzxt** (24 GB RTX 3090), not
   here — this is the same "no VRAM" wall as every other vision workload on
   aspire.

## Reproduce

```sh
# grab a real frame
deskdive-linux stream --restore-token "$TOKEN" --app-id ""

# ask a small model about it, thinking disabled
curl -s http://127.0.0.1:11434/api/chat -H 'Content-Type: application/json' -d '{
  "model": "lfm3-vl:2b",
  "messages": [{"role":"user","content":"What app is open? One sentence.",
                "images":["<base64 of 512px png>"]}],
  "stream": false, "think": false,
  "options": {"num_ctx": 16384, "num_predict": 30}
}'
```

Model capabilities are checkable without running anything:

```sh
curl -s http://127.0.0.1:11434/api/show -d '{"model":"lfm3-vl:2b"}' \
  | python3 -c "import json,sys; print(json.load(sys.stdin)['capabilities'])"
```
