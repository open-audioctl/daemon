#!/usr/bin/env python3
"""Measure parallel read stability, 1-warmup + 100-read GetOverview latency, and driver process count."""

import concurrent.futures
import statistics
import subprocess
import sys
import time


def driver_pids(daemon_pid: str) -> list[str]:
    out = subprocess.check_output(
        ["pgrep", "-P", daemon_pid, "-f", "open-audioctl-driver-sony"],
        text=True,
    ).strip()
    return out.splitlines() if out else []


def main() -> int:
    if len(sys.argv) != 3:
        raise SystemExit("Usage: latency.py <device_path> <daemon_pid>")

    path, daemon_pid = sys.argv[1], sys.argv[2]
    cmd = [
        "busctl",
        "--user",
        "call",
        "io.github.open_audioctl.Daemon",
        path,
        "io.github.open_audioctl.Device1",
        "GetOverview",
        "s",
        "en",
    ]

    # 8 parallel reads of one device must keep strictly one driver child process.
    with concurrent.futures.ThreadPoolExecutor(max_workers=8) as ex:
        futures = [ex.submit(subprocess.check_call, cmd, stdout=subprocess.DEVNULL) for _ in range(8)]
        for fut in futures:
            fut.result()
    children_parallel = driver_pids(daemon_pid)
    assert len(children_parallel) == 1, (
        f"expected 1 sony child process across parallel reads, got {children_parallel}"
    )

    # 1 warmup read + 100 timed reads
    subprocess.check_call(cmd, stdout=subprocess.DEVNULL)
    samples: list[float] = []
    for _ in range(100):
        t0 = time.perf_counter()
        subprocess.check_call(cmd, stdout=subprocess.DEVNULL)
        samples.append((time.perf_counter() - t0) * 1000.0)
    samples.sort()
    p50 = statistics.median(samples)
    p95 = samples[94]

    # Close session and verify process count remains stable afterwards.
    subprocess.check_call(
        [
            "busctl",
            "--user",
            "call",
            "io.github.open_audioctl.Daemon",
            path,
            "io.github.open_audioctl.Device1",
            "CloseSession",
        ]
    )
    time.sleep(0.5)
    children_after = driver_pids(daemon_pid)
    assert len(children_after) == 1, (
        f"unexpected sony child process count after CloseSession: {children_after}"
    )

    print(
        f"    GetOverview latency (1 warmup + 100 reads): "
        f"p50={p50:.2f}ms p95={p95:.2f}ms max={samples[-1]:.2f}ms"
    )
    print(
        f"    Sony driver process count: parallel={len(children_parallel)} "
        f"after_close={len(children_after)} same_pid={children_parallel == children_after}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
