#!/usr/bin/env python3
"""Convert saved self-hosted vLLM Chat Completions responses to usage-only JSONL."""

import argparse
import json
import sys
from pathlib import Path


def counter(value):
    if type(value) is not int or not 0 <= value <= 2**63 - 1:
        raise ValueError("invalid token count")
    return value


def receipt(response):
    # Whitelist metadata only. Never emit choices, text, headers, or paths.
    request_id, model, created = (response[k] for k in ("id", "model", "created"))
    if not all(isinstance(v, str) and v.strip() for v in (request_id, model)):
        raise ValueError("missing response identity")
    if type(created) is not int or not 0 < created <= 253402300799:
        raise ValueError("invalid creation timestamp")
    usage = response["usage"]
    if not isinstance(usage, dict):
        raise ValueError("missing usage")
    prompt = counter(usage["prompt_tokens"])
    output = counter(usage["completion_tokens"])
    total = counter(usage["total_tokens"])
    if total == 0 or prompt + output != total:
        raise ValueError("inconsistent usage")
    clean = {"prompt_tokens": prompt, "completion_tokens": output, "total_tokens": total}
    for field, key, limit in (
        ("prompt_tokens_details", "cached_tokens", prompt),
        ("completion_tokens_details", "reasoning_tokens", output),
    ):
        details = usage.get(field)
        if details is not None:
            value = details.get(key)
            if value is not None:
                n = counter(value)
                if n > limit:
                    raise ValueError("invalid usage detail")
                clean[field] = {key: n}
    return {"id": request_id.strip(), "model": model.strip(), "created": created, "usage": clean}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--glob", default="*.response.json", help="recursive filename pattern")
    parser.add_argument("--model", help="only include responses with this exact model ID")
    args = parser.parse_args()
    if not args.directory.is_dir():
        parser.error("not a directory")

    records = {}
    skipped = 0
    for path in sorted(args.directory.rglob(args.glob)):
        if not path.is_file():
            continue
        try:
            row = receipt(json.loads(path.read_text(encoding="utf-8")))
        except (OSError, ValueError, TypeError, KeyError, AttributeError):
            skipped += 1
            continue
        if args.model and row["model"] != args.model:
            continue
        previous = records.setdefault(row["id"], row)
        if previous != row:
            parser.error("conflicting receipts for the same response ID; no JSONL written")
    if not records:
        parser.error("no valid matching receipts; no JSONL written")
    for row in records.values():
        print(json.dumps(row, ensure_ascii=False, separators=(",", ":")))
    print(f"{len(records)} unique receipts; {skipped} unreadable or invalid files", file=sys.stderr)


if __name__ == "__main__":
    main()
