"""Compare two release bridge_bench binaries on the same in-memory streams.

A bridge_bench binary times one plugin: `bridge_bench_dolby`,
`bridge_bench_dts` or `bridge_bench_iamf`, each its plugin crate's example
(`cargo build --release -p harletty-dts-bridge --example bridge_bench_dts`).
Give both sides the same family's, and streams of that family. Against a
combined-bridge `bridge_bench` (before the plugins had their own), `pcm_hash`
still matches but `host_hash` may not: the combined router reported the
Dolby family until a stream was identified, a family plugin its own family.
Timings then also drop the router's dispatch.

Pin this process to one CPU for timing. Inputs are labeled by their argument
number so results can be shared without publishing the corpus. Use --iec61937
for a separate run over bursts. Each invocation also does an untimed hash pass.
Only clean runs qualify. Any warning or error on stderr fails the comparison,
including fallback warnings. Diagnostic lines can span several passes.
"""
import argparse
import json
import os
import statistics
import subprocess
import sys


def measure(binary, path, args):
    flags = ["--iec61937"] if args.iec61937 else []
    command = [binary, *flags, "ab", str(args.iterations), path]
    # The bench sink writes warnings and errors to stderr. A non-strict
    # decoder may drop a frame or fall back without raising a host error.
    run = subprocess.run(
        command, capture_output=True, check=True,
        env=dict(os.environ, HARLETTY_LOG="warn"),
    )
    result = json.loads(run.stdout)
    result["frame_diagnostics"] = len(run.stderr.splitlines())
    ms = result.pop("median_ms")
    result.pop("min_ms")
    result.pop("input")
    return result, ms


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rounds", type=int, default=6)
    parser.add_argument("--iterations", type=int, default=5)
    parser.add_argument("--iec61937", action="store_true")
    parser.add_argument("baseline")
    parser.add_argument("candidate")
    parser.add_argument("streams", nargs="+")
    args = parser.parse_args()
    if min(args.rounds, args.iterations) < 1:
        parser.error("rounds and iterations must be positive")
    binaries = [args.baseline, args.candidate]
    failed = False
    for index, path in enumerate(args.streams, 1):
        times = [[], []]
        reference = None
        differences = set()
        for r in range(args.rounds):
            for side in (r % 2, 1 - r % 2):
                try:
                    result, ms = measure(binaries[side], path, args)
                except (subprocess.CalledProcessError, OSError, ValueError, KeyError, TypeError) as exc:
                    # The exception, command and stderr may all identify the input.
                    print(json.dumps(dict(
                        index=index, ok=False, side=("baseline", "candidate")[side],
                        exit_status=getattr(exc, "returncode", None),
                        failure=type(exc).__name__,
                    )), flush=True)
                    return 1
                if reference is None:
                    reference = result
                differences.update(k for k in reference if result.get(k) != reference[k])
                times[side].append(ms)
        ok = (
            not differences and reference["frames"] > 0
            and not reference["errors"] and not reference["frame_diagnostics"]
        )
        failed |= not ok
        savings = [100 * (1 - b / a) for a, b in zip(*times)]
        print(json.dumps(dict(
            index=index, ok=ok, differences=sorted(differences),
            frames=reference["frames"], channels=reference["channels"],
            objects=reference["object_frames"], errors=reference["errors"],
            frame_diagnostics=reference["frame_diagnostics"],
            seconds=reference["audio_seconds"], baseline_ms=times[0],
            candidate_ms=times[1], saved_pct=statistics.median(savings),
        )), flush=True)
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
