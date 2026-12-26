"""Compare release transport examples on one disposable SSH fixture."""

from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from statistics import median
import os
import subprocess
import sys


root, port, candidate, baseline, large, count, small = sys.argv[1:]
os.environ["IRIS_PERF_SFTP_BASELINE"] = baseline
mount = Path(root) / "stages"


def measure(*command):
    output = subprocess.check_output(command, text=True, timeout=120)
    print(output, end="", flush=True)
    return [dict(pair.split("=", 1) for pair in line.split())
            for line in output.splitlines() if line.startswith("kind=sftp ")]


def create(path, size):
    # A zero-filled sparse file cannot detect dropped or misordered blocks.
    with path.open("xb") as file:
        while size > 0:
            size -= file.write(os.urandom(min(size, 1024 * 1024)))
        file.flush()
        os.fsync(file.fileno())


def settle_copy(path):
    # Match the candidate's between-direction barrier. Only sync files
    # produced by this trial; never flush the runner's entire filesystem.
    for item in path.iterdir() if path.is_dir() else [path]:
        with item.open("rb") as file:
            os.fsync(file.fileno())


fixtures = Path(root) / "comparison"
fixtures.mkdir()
create(fixtures / "large.bin", int(large))
(fixtures / "small-files").mkdir()
for index in range(int(count)):
    create(fixtures / "small-files" / f"file-{index}.bin", int(small))

for workload in ("large.bin", "small-files"):
    source = fixtures / workload
    inputs = sorted(source.iterdir()) if source.is_dir() else [source]
    total = sum(path.stat().st_size for path in inputs)
    if not total:
        raise ValueError("comparison needs nonempty fixtures")
    ratios = {"Upload": [], "Download": []}
    moves = ["MoveUpload", "MoveDownload"]
    ratios.update({name: [] for name in moves})
    for trial in range(4):
        rates = {}
        for route in (("dev", "mapped") if trial % 2 == 0 else ("mapped", "dev")):
            print(f"fixture={workload} pair={trial} route={route}", flush=True)
            output = Path(root) / f"{route}-{trial}-{workload}"
            if route == "dev":
                args = [baseline, "--port", port, "--remote-path", f"/stages/{output.name}"]
                if source.is_dir():
                    args.append("--dir")
                rows = measure(*args, "--direction", "upload", "--local-path", source)
                settle_copy(mount / output.name)
                rows += measure(*args, "--direction", "download", "--local-path", output)
                settle_copy(output)
            else:
                rows = measure(candidate, port, source, mount, output)
                subprocess.run(["diff", "-r", source, output.with_suffix(".moved")], check=True)
            expected = list(ratios) if route == "mapped" else ["Upload", "Download"]
            if [row["direction"] for row in rows] != expected or any(
                int(row["bytes"]) != total for row in rows
            ):
                raise ValueError(f"incomplete transfer: {rows}")
            subprocess.run(["diff", "-r", source, output], check=True)
            rates[route] = {r["direction"]: float(r["throughput_mib_s"]) for r in rows}
        for direction, samples in ratios.items():
            samples.append(rates["mapped"][direction] / rates["dev"][direction.removeprefix("Move")])
    for direction, samples in ratios.items():
        print(f"fixture={workload} direction={direction} baseline={direction.removeprefix('Move')} mapped_over_dev={median(samples):.4f}")


# Separate capacity probe, not a parity result. Would two independent SSH
# connections even have enough aggregate bandwidth for a verified upload?
# Include login skew and the slower connection, not the sum of their rates.
def half_transfer(source, output):
    rows = measure(candidate, port, source, mount, output)
    subprocess.run(["diff", source, output.with_suffix(".moved")], check=True)
    return next(row for row in rows if row["direction"] == "MoveUpload")


if int(large) >= 2:
    halves = [fixtures / f"half-{i}" for i in range(2)]
    create(halves[0], int(large) // 2)
    create(halves[1], int(large) - int(large) // 2)
    with ThreadPoolExecutor(max_workers=2) as pool:
        for trial in range(2):
            outputs = [Path(root) / f"concurrent-{trial}-{i}" for i in range(2)]
            print(f"fixture=parallel pair={trial} route=mapped", flush=True)
            rows = list(pool.map(half_transfer, halves, outputs))
            start = min(int(r["end_ms"]) - int(r["elapsed_ms"]) for r in rows)
            span = max(int(r["end_ms"]) for r in rows) - start
            print(f"fixture=parallel direction=MoveUpload bytes={large} elapsed_ms={span}", flush=True)
