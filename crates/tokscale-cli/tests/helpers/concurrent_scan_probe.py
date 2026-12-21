"""Run overlapping offline reports over a shared, synthetic mixed-source cache.

This exercises process startup, parallel parsing and shared cache publication.
It is a regression probe, not a reproduction of the unsymbolicated #1671 crash.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
from pathlib import Path
import subprocess
import tempfile
from threading import Barrier

FILES_PER_CLIENT = 256
WORKERS = 4
ROUNDS = 3
STAMP = "2026-01-01T00:00:01Z"


def write_jsonl(path, records):
    path.write_text(
        "".join(json.dumps(record) + "\n" for record in records),
        encoding="utf-8",
    )


def create_corpus(home):
    codex = home / ".codex" / "sessions"
    claude = home / ".claude" / "projects" / "fixture"
    codex.mkdir(parents=True)
    claude.mkdir(parents=True)
    for i in range(FILES_PER_CLIENT):
        # Match a real Codex rollout: cumulative counts are scoped to
        # session_meta.id, while legacy last-only records are deduplicated
        # by timestamp and token buckets across files. Identical anonymous
        # records would represent copies rather than independent usage.
        thread_id = f"019b0000-0000-7000-8000-{i + 1:012x}"
        timestamp = f"2026-01-01T00:00:01.{i:03d}Z"
        usage = {
            "input_tokens": 100,
            "cached_input_tokens": 0,
            "output_tokens": 10,
            "total_tokens": 110,
        }
        write_jsonl(codex / f"rollout-2026-01-01T00-00-01-{thread_id}.jsonl", [
            {
                "timestamp": timestamp,
                "type": "session_meta",
                "payload": {
                    "id": thread_id,
                    "source": "cli",
                    "model_provider": "openai",
                },
            },
            {"type": "turn_context", "payload": {"model": "gpt-4o-mini"}},
            {
                "timestamp": timestamp,
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {
                        "total_token_usage": usage,
                        "last_token_usage": usage,
                    },
                },
            },
        ])
        write_jsonl(claude / f"session-{i}.jsonl", [
            {
                "type": "assistant",
                "timestamp": STAMP,
                "requestId": f"req-{i}",
                "message": {
                    "id": f"msg-{i}",
                    "model": "claude-sonnet-4-20250514",
                    "usage": {"input_tokens": 30, "output_tokens": 5},
                },
            },
        ])


def isolated_env(home):
    # No inherited profiles, overrides, credentials or third-party CLI tools.
    empty_path = home / "empty-path"
    empty_path.mkdir()
    dead_proxy = "http://127.0.0.1:9"
    env = {
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(home / ".config"),
        "XDG_DATA_HOME": str(home / ".local" / "share"),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "TOKSCALE_CONFIG_DIR": str(home / ".config" / "tokscale"),
        "TOKSCALE_API_URL": dead_proxy,
        "TOKSCALE_PRICING_CACHE_ONLY": "1",
        "PATH": str(empty_path),
        "RAYON_NUM_THREADS": "4",
        "TZ": "UTC",
    }
    for key in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"):
        env[key] = env[key.lower()] = dead_proxy
    return env


def scan(binary, home, env, barrier):
    barrier.wait(timeout=30)
    result = subprocess.run(
        [str(binary), "models", "--offline", "--json", "--no-spinner",
         "--client", "codex,claude", "--group-by", "client,model"],
        env=env, cwd=home, capture_output=True, text=True, timeout=180,
    )
    if result.returncode:
        raise RuntimeError(f"scan exit {result.returncode}: {result.stderr}")
    report = json.loads(result.stdout)
    rows = sorted((row["client"], row["input"], row["output"])
                  for row in report["entries"])
    expected = [
        ("claude", FILES_PER_CLIENT * 30, FILES_PER_CLIENT * 5),
        ("codex", FILES_PER_CLIENT * 100, FILES_PER_CLIENT * 10),
    ]
    if rows != expected:
        raise AssertionError(f"expected {expected}, got {rows}; {result.stderr}")
    return rows


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="tokscale-mixed-scan-") as root:
        home = Path(root)
        create_corpus(home)
        env = isolated_env(home)
        # Round zero starts with no source cache. All workers share that
        # directory; subsequent rounds exercise warm-cache reads.
        for round_no in range(ROUNDS):
            barrier = Barrier(WORKERS)
            with ThreadPoolExecutor(max_workers=WORKERS) as pool:
                futures = [pool.submit(scan, binary, home, env, barrier)
                           for _ in range(WORKERS)]
                for future in futures:
                    future.result()
            print(f"Round {round_no + 1}: {WORKERS} reports matched expected totals")


if __name__ == "__main__":
    main()
