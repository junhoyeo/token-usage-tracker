# Self-hosted vLLM usage

Tokscale reads user-created usage receipts from `~/.vllm/usage/**/*.jsonl`. Set
`VLLM_USAGE_HOME` to change the parent of the `usage` directory. Tokscale does
not connect to vLLM or query Prometheus. vLLM's `usage_stats.json` is deployment
telemetry, not a source of Chat Completions receipts.

Use this ledger for requests not already recorded by another client you track.
For example, OpenCode can log calls to vLLM in its own session data. If you put
those calls in the receipt ledger too, unfiltered local reports can count them
twice. Default `submit` and `autosubmit` exclude vLLM. To submit receipts, select
`--client vllm` and include only requests not covered by another submitted client.
Selecting vLLM explicitly does not undo a previous submission of the same usage.

## Receipt format

For each completed Chat Completions response, write one JSON object with its
`id`, `model`, `created` (Unix seconds), and `usage`. For streamed responses,
request `stream_options.include_usage` and write only the final usage receipt.
Use unique response IDs across the ledger. In particular, do not reuse a
caller-supplied `request_id` for different requests. Equal copies of a response
count once. If receipts for an ID disagree on the model, timestamp, or token
counts, Tokscale skips that ID and still counts other valid IDs. The converter
fails without writing JSONL when its selected receipts conflict.

Do not write prompts, completion text, headers, or credentials. If vLLM was
started with a local `--model` path, prefer `--served-model-name` to give it a
public model alias. Otherwise the converter and parser keep only the final
component of path-like model names, and skip paths with no usable final name
or with a one-character final name. Standard `org/model` identifiers and
standalone aliases are kept.

```jsonl
{"id":"chatcmpl-example","model":"local-model","created":1783591200,"usage":{"prompt_tokens":100,"completion_tokens":20,"total_tokens":120,"prompt_tokens_details":{"cached_tokens":30,"created_cache_tokens":45},"completion_tokens_details":{"reasoning_tokens":5}}}
```

Tokscale counts this as 25 uncached input, 30 cache-read, 45 cache-write, 15 final
output, and 5 reasoning tokens. The cache counts must fit within the prompt
count, and reasoning must fit within the completion count. Missing or null
usage details are not separately attributed. Rows without a valid ID, model,
timestamp, or consistent usage are ignored. Self-hosted inference has a $0 API
charge; hardware, electricity, and hosting are not included.

## Convert saved responses

The example script `examples/vllm-usage-receipts.py` searches recursively for
`*.response.json` by default. Pass `--glob '*.json'` to use a different filename
pattern. Pass `--model` to filter by the exact model ID in the saved response.
Use it only on archives from your self-hosted endpoint. To keep Tokscale
from reading a partial export, write the snapshot outside the scan glob, then
rename it after the script succeeds:

```sh
mkdir -p "$HOME/.vllm/usage"
python3 examples/vllm-usage-receipts.py /path/to/local/responses \
  > "$HOME/.vllm/usage/archive.tmp" &&
  mv "$HOME/.vllm/usage/archive.tmp" "$HOME/.vllm/usage/archive.jsonl"
tokscale models --client vllm --offline --no-spinner
tokscale --no-spinner submit --client vllm --dry-run
```

The public server must support the `vllm` client to accept its submissions.
A local report or dry run does not upload anything or establish that the
public server has deployed support.
