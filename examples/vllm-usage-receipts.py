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


def model_id(value):
    model = value.strip()
    has_drive = (
        len(model) >= 2 and model[0].isascii() and model[0].isalpha() and model[1] == ":"
    )
    if has_drive:
        model = model[2:]

    # Retain normal Hugging Face IDs without retaining filesystem prefixes.
    parts = model.split("/")
    if not has_drive and len(parts) == 2 and all(
        part and part[0].isascii() and part[0].isalnum()
        and all(c.isascii() and (c.isalnum() or c in "._-") for c in part)
        for part in parts
    ):
        return model
    name = model.replace("\\", "/").rstrip("/").rsplit("/", 1)[-1].strip()
    path_like = has_drive or "/" in model or "\\" in model
    if name in ("", ".", "..") or (path_like and len(name) < 2):
        raise ValueError("missing model name")
    return name


def usage_details(usage, field, keys, limit):
    details = usage.get(field)
    if details is None:
        return {}
    counts = {key: counter(details[key]) for key in keys if details.get(key) is not None}
    if sum(counts.values()) > limit:
        raise ValueError("invalid usage detail")
    # Like the Rust parser, treat omitted, null, and zero counts as equivalent.
    return {key: count for key, count in counts.items() if count != 0}


def receipt(response):
    # Whitelist metadata only. Never emit choices, text, headers, or paths.
    request_id, model, created = (response[k] for k in ("id", "model", "created"))
    if not isinstance(request_id, str) or not request_id.strip() or not isinstance(model, str):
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
    for field, keys, limit in (
        ("prompt_tokens_details", ("cached_tokens", "created_cache_tokens"), prompt),
        ("completion_tokens_details", ("reasoning_tokens",), output),
    ):
        details = usage_details(usage, field, keys, limit)
        if details:
            clean[field] = details
    return {"id": request_id.strip(), "model": model_id(model), "created": created, "usage": clean}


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
            response = json.loads(path.read_text(encoding="utf-8"))
            row = receipt(response)
        except (OSError, ValueError, TypeError, KeyError, AttributeError, RecursionError):
            skipped += 1
            continue
        if args.model is not None and response["model"].strip() != args.model:
            continue
        previous = records.setdefault(row["id"], row)
        if previous != row:
            parser.error("conflicting receipts for the same response ID; no JSONL written")
    if not records:
        parser.error("no valid matching receipts; no JSONL written")
    for row in records.values():
        print(json.dumps(row, separators=(",", ":")))
    print(f"{len(records)} unique receipts; {skipped} unreadable or invalid files", file=sys.stderr)


if __name__ == "__main__":
    main()
