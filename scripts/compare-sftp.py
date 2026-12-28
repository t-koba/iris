"""Compare release transport examples on one disposable SSH fixture."""

from pathlib import Path
from statistics import median
from time import monotonic_ns
import os
import shutil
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


def timed_ms(action):
    start = monotonic_ns()
    action()
    return (monotonic_ns() - start) / 1_000_000


def settle_copy(path):
    # Only sync files produced by this trial; never flush the runner's filesystem.
    def sync():
        for item in path.iterdir() if path.is_dir() else [path]:
            with item.open("rb") as file:
                os.fsync(file.fileno())

    return timed_ms(sync)


def disposable_copy(source, target):
    if source.is_dir():
        shutil.copytree(source, target)
    else:
        shutil.copy2(source, target)


def remove_files(path):
    # The small-files workload moves its files, not the fixture directory.
    if path.is_dir():
        for item in path.iterdir():
            remove_files(item)
    else:
        path.unlink()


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
                # Use a disposable source so equal-work moves can remove it without
                # consuming the immutable fixture used by the mapped route.
                args = [baseline, "--port", port, "--remote-path", f"/stages/{output.name}"]
                if source.is_dir():
                    args.append("--dir")
                move_source = Path(root) / f"move-source-{trial}-{workload}"
                disposable_copy(source, move_source)
                settle_copy(move_source)
                upload_rows = measure(*args, "--direction", "upload", "--local-path", move_source)
                upload_ms = float(upload_rows[0]["elapsed_ms"])
                upload_sync_ms = settle_copy(mount / output.name)
                # This full download is MoveUpload's readback and MoveDownload's
                # transfer. Verify both before deleting either operation's source.
                download_rows = measure(*args, "--direction", "download", "--local-path", output)
                download_ms = float(download_rows[0]["elapsed_ms"])
                verify_ms = timed_ms(lambda: subprocess.run(["diff", "-r", source, output], check=True))
                source_remove_ms = timed_ms(lambda: remove_files(move_source))
                download_sync_ms = settle_copy(output)
                remote_remove_ms = timed_ms(lambda: remove_files(mount / output.name))
                dev_move_upload_ms = upload_ms + upload_sync_ms + download_ms + verify_ms + source_remove_ms
                dev_move_download_ms = download_ms + download_sync_ms + verify_ms + remote_remove_ms
                rows = upload_rows + download_rows
                print(
                    f"fixture={workload} pair={trial} route=dev_equal_work direction=MoveUpload "
                    f"upload_ms={upload_ms:.3f} durability_ms={upload_sync_ms:.3f} "
                    f"readback_ms={download_ms:.3f} verify_ms={verify_ms:.3f} "
                    f"source_remove_ms={source_remove_ms:.3f} total_ms={dev_move_upload_ms:.3f}",
                    flush=True,
                )
                print(
                    f"fixture={workload} pair={trial} route=dev_equal_work direction=MoveDownload "
                    f"download_ms={download_ms:.3f} durability_ms={download_sync_ms:.3f} "
                    f"readback_verify_ms={verify_ms:.3f} source_remove_ms={remote_remove_ms:.3f} "
                    f"total_ms={dev_move_download_ms:.3f}",
                    flush=True,
                )
            else:
                rows = measure(candidate, port, source, mount, output)
                subprocess.run(["diff", "-r", source, output.with_suffix(".moved")], check=True)
            expected = list(ratios) if route == "mapped" else ["Upload", "Download"]
            if [row["direction"] for row in rows] != expected or any(
                int(row["bytes"]) != total for row in rows
            ):
                raise ValueError(f"incomplete transfer: {rows}")
            if route == "mapped":
                subprocess.run(["diff", "-r", source, output], check=True)
            rates[route] = {r["direction"]: float(r["throughput_mib_s"]) for r in rows}
            if route == "dev":
                rates[route]["MoveUpload"] = total / (dev_move_upload_ms / 1000) / 1048576
                rates[route]["MoveDownload"] = total / (dev_move_download_ms / 1000) / 1048576
        for direction, samples in ratios.items():
            samples.append(rates["mapped"][direction] / rates["dev"][direction])
    for direction, samples in ratios.items():
        baseline_name = "dev_equal_work" if direction.startswith("Move") else direction
        print(f"fixture={workload} direction={direction} baseline={baseline_name} mapped_over_dev={median(samples):.4f}")
