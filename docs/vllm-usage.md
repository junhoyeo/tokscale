# Self-hosted vLLM usage

Tokscale reads usage receipts from `~/.vllm/usage/**/*.jsonl`. Set
`VLLM_USAGE_HOME` to change the parent of the `usage` directory. It does not
connect to the server, scan arbitrary transcripts, or query Prometheus.

For each completed Chat Completions response, write one JSON object with its
original `id`, `model`, `created` (Unix seconds), and `usage`. For streamed
responses, request `stream_options.include_usage` and write the final usage
receipt only. Do not write prompts, completion text, headers, or credentials.

```jsonl
{"id":"chatcmpl-example","model":"local-model","created":1783591200,"usage":{"prompt_tokens":100,"completion_tokens":20,"total_tokens":120,"prompt_tokens_details":{"cached_tokens":30},"completion_tokens_details":{"reasoning_tokens":5}}}
```

Tokscale counts this as 70 uncached input, 30 cache-read, 15 final output,
and 5 reasoning tokens. Optional missing or null details are not separately
attributed. Copies with the same API response ID count once. Rows without
a valid ID, model, timestamp, or consistent usage are ignored. Self-hosted
inference has a $0 API charge; hardware, electricity, and hosting are not
included.

For a saved archive of complete JSON responses, the example script
`examples/vllm-usage-receipts.py` can write a usage-only snapshot. Call it only
on archives known to come from the self-hosted endpoint. Build the new file
outside the scan glob, then rename it after a successful export:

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
