"""End-to-end GPU loopback benchmark for Computer Mirror v2.0 (Native D3D11 + HW MFT + RS FEC)."""
import re
import subprocess
import sys
import time
from pathlib import Path


def main() -> None:
    if len(sys.argv) < 3:
        print("Usage: python bench/v2-benchmark.py <mirror-host.exe> <mirror-viewer.exe> [codec] [seconds]")
        sys.exit(2)

    host_exe = Path(sys.argv[1])
    viewer_exe = Path(sys.argv[2])
    codec = sys.argv[3] if len(sys.argv) > 3 else "auto"
    secs = sys.argv[4] if len(sys.argv) > 4 else "5"

    print(f"=== Hardware Probe ({host_exe.name}) ===")
    probe = subprocess.run([str(host_exe), "--probe-hw"], capture_output=True, text=True)
    print(probe.stdout.strip())
    if probe.stderr.strip():
        print(probe.stderr.strip())

    print(f"\n=== Running {secs}s Real GPU Loopback Benchmark (codec={codec}) ===")
    host = subprocess.Popen(
        [str(host_exe), "--loopback-test", "--codec", codec, "--fps", "60", "--bitrate", "20"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        time.sleep(0.5)
        viewer = subprocess.run(
            [
                str(viewer_exe),
                "--loopback-test",
                "--codec",
                codec,
                "--headless-bench",
                secs,
            ],
            capture_output=True,
            text=True,
            timeout=int(secs) + 15,
        )
        print(viewer.stdout.strip())
        if viewer.stderr.strip():
            print("[viewer stderr]", viewer.stderr.strip())
        if viewer.returncode != 0:
            raise RuntimeError(f"Viewer exited with code {viewer.returncode}")
        m = re.search(r"BENCH_SUMMARY\s+(.*)", viewer.stdout)
        if not m:
            raise RuntimeError("Missing BENCH_SUMMARY in viewer output")
        print("PASS:", m.group(1))
    finally:
        host.terminate()
        try:
            _, herr = host.communicate(timeout=3)
            if herr.strip():
                print("[host stderr]\n" + herr.strip())
        except subprocess.TimeoutExpired:
            host.kill()


if __name__ == "__main__":
    main()
