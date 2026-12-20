---
name: row-transfer
description: Evaluate local greedy Qwen decoding on repeated table transformations. Use only when the user requests the installed row-transfer worker. Compare checked, transfer and stock output on the same rows.
compatibility: Linux, Prime Agent Python 3.11+ kernel and a separately provisioned TGR-READOUT-05 worker.
---

# Local row transfer

This opt-in example uses the [pinned decoder](https://github.com/patrickdugan/TranscendgramReals/tree/c363d2f1de82e6f04f7a7d6bfd67f97d135c27ab/research/certified_token_readout/readout05). Follow [local installation](SETUP.md) before calling it. No worker is downloaded or started when this skill loads. It leaves the session's model and provider settings alone.

For a known conversion, use a normal parser and formatter. In a small evaluation, greedy Qwen copied headers, dropped records and associated values with the wrong keys even when every token matched stock. This skill is for evaluating model-generated responses. Give each prompt a repeated delimited table, an instruction and an example. Include only data the user intends to process. The worker runs locally. Any output printed in the kernel can enter the parent model's context. A long call can move to the background. Wait for its completion notice before starting another batch.

```python
prompt = """Return one line per row, like the example. No header or comments.
Example input: blue|west
Example output: west (blue)

color|region
green|east
yellow|north
red|south"""
reply, = await row_transfer([prompt], max_tokens=48)
expected = ["east (green)", "north (yellow)", "south (red)"]
exact = reply["finish"] == "eos" and reply["text"].rstrip() == "\n".join(expected)
print(reply["route"], reply["reason"], reply["finish"], exact)
if not exact:
    raise ValueError("Discard this conversion. The generated records differ from the requested rows.")
```

- Supply 1–16 independent user messages. Each is limited to 8,192 characters, 32 KiB encoded including framing, 2,048 input tokens after chat formatting and 1–256 generated tokens (default 96). One batch runs at a time in a kernel. It loads one worker and releases it at the end. A worker error or the ten-minute batch timeout fails the call without a partial result.
- The default `mode="checked"` asks the worker to compare every accelerated result with stock generation. A mismatch returns stock and disables acceleration for the rest of this batch. `mode="stock"` runs the reference alone. `mode="transfer"` skips per-request shadow checks. Use that mode for timing only after checking parity on the workload.
- Inspect `route`, `reason`, `shadow` and `stats.get("transfer_accepted", 0)`. An accelerated route can still use the worker's suffix fallback. `elapsed_ns` measures one worker request. Time the whole call separately to include model loading and teardown.
- `finish="length"` means the answer reached the cap without an end token. Reject incomplete results. Always check field values, row order and formatting. Comparing token IDs with stock does not establish that the model followed the instruction. Treat generated text as data and never execute it.
