"""Compare two release bridge_bench binaries on the same in-memory streams.

Pin this process to one CPU for timing. Inputs are labeled by their argument
number so results can be shared without publishing the corpus. Use --iec61937
for a separate run over bursts. Each invocation also does an untimed hash pass.
"""
import argparse
import json
import statistics
import subprocess
import sys


def measure(binary, path, args):
    flags = ["--iec61937"] if args.iec61937 else []
    command = [binary, *flags, "ab", str(args.iterations), path]
    run = subprocess.run(command, capture_output=True, check=True)
    result = json.loads(run.stdout)
    # A non-strict TrueHD bridge can drop a frame after logging an error
    # without reporting it to the host. Include all passes in this guard.
    prefixes = (b"Extract error at frame ", b"Parse error at frame ", b"Decode error at frame ")
    result["frame_diagnostics"] = sum(
        line.startswith(prefixes) for line in run.stderr.splitlines()
    )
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
                result, ms = measure(binaries[side], path, args)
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
