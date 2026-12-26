"""Compare release transport examples on one disposable SSH fixture."""

from pathlib import Path
from statistics import median
import os
import subprocess
import sys


root, port, candidate, baseline, large, count, small = sys.argv[1:]
mount = Path(root) / "stages"


def measure(*command):
    output = subprocess.check_output(command, text=True, timeout=120)
    print(output, end="", flush=True)
    rows = [dict(pair.split("=", 1) for pair in line.split())
            for line in output.splitlines() if line.startswith("kind=sftp ")]
    moves = [dict(pair.split("=", 1) for pair in line.split())
             for line in output.splitlines() if line.startswith("kind=sftp-move ")]
    return rows, moves


def create(path, size):
    # A zero-filled sparse file cannot detect dropped or misordered blocks.
    with path.open("xb") as file:
        while size > 0:
            size -= file.write(os.urandom(min(size, 1024 * 1024)))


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
    move_ratios = {"MoveUpload": [], "MoveDownload": []}
    for trial in range(4):
        rates = {}
        move_rates = {}
        for route in (("dev", "mapped") if trial % 2 == 0 else ("mapped", "dev")):
            print(f"fixture={workload} pair={trial} route={route}", flush=True)
            output = Path(root) / f"{route}-{trial}-{workload}"
            if route == "dev":
                args = [baseline, "--port", port, "--remote-path", f"/stages/{output.name}"]
                if source.is_dir():
                    args.append("--dir")
                rows, _ = measure(*args, "--direction", "upload", "--local-path", source)
                downloaded, _ = measure(*args, "--direction", "download", "--local-path", output)
                rows += downloaded
            else:
                rows, moves = measure(candidate, port, source, mount, output)
                if [row["direction"] for row in moves] != list(move_ratios) or any(
                    int(row["bytes"]) != total for row in moves
                ):
                    raise ValueError(f"incomplete move transfer: {moves}")
                move_rates = {r["direction"]: float(r["throughput_mib_s"]) for r in moves}
            if [row["direction"] for row in rows] != list(ratios) or any(
                int(row["bytes"]) != total for row in rows
            ):
                raise ValueError(f"incomplete transfer: {rows}")
            subprocess.run(["diff", "-r", source, output], check=True)
            rates[route] = {r["direction"]: float(r["throughput_mib_s"]) for r in rows}
        for direction, samples in ratios.items():
            samples.append(rates["mapped"][direction] / rates["dev"][direction])
        move_ratios["MoveUpload"].append(move_rates["MoveUpload"] / rates["dev"]["Upload"])
        move_ratios["MoveDownload"].append(move_rates["MoveDownload"] / rates["dev"]["Download"])
    for direction, samples in ratios.items():
        print(f"fixture={workload} direction={direction} mapped_over_dev={median(samples):.4f}")
    for direction, samples in move_ratios.items():
        baseline_direction = "Upload" if direction == "MoveUpload" else "Download"
        print(f"fixture={workload} direction={direction} mapped_over_dev_{baseline_direction.lower()}={median(samples):.4f}")
