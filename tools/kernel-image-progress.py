#!/usr/bin/env python3
import argparse
import os
import re
import sys
import time
from datetime import datetime, timedelta


PROGRESS_RE = re.compile(
    rb"\[kernel-image-plan\] (?P<current>\d+)/(?P<total>\d+) (?P<crate>\S+)"
)
PASS_RE = re.compile(rb"^KERNEL_IMAGE_BUILD_PASS$", re.MULTILINE)
FAIL_RE = re.compile(rb"^KERNEL_IMAGE_BUILD_FAIL$", re.MULTILINE)
OOM_RE = re.compile(rb"pool OOM")


def read_status(path):
    with open(path, "rb") as log_file:
        return log_file.read()


def file_start_time(path):
    try:
        return os.stat(path).st_ctime
    except OSError:
        return None


def latest_progress(data, total_override=None):
    matches = list(PROGRESS_RE.finditer(data))
    if not matches:
        return None
    match = matches[-1]
    current = int(match["current"])
    total = total_override or int(match["total"])
    return current, total, match["crate"].decode("utf-8", "replace")


def format_bar(current, total, width):
    filled = width * current // total
    return "[" + "=" * filled + " " * (width - filled) + "]"


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "log",
        nargs="?",
        default="out/kernel-image-build.log",
        help="build log to monitor",
    )
    parser.add_argument("--width", type=int, default=24)
    args = parser.parse_args()

    total_value = None
    log_start = file_start_time(args.log) or time.time()
    while True:
        data = read_status(args.log)
        progress = latest_progress(data, total_value)
        pass_match = PASS_RE.search(data)
        fail_match = FAIL_RE.search(data)
        oom_match = OOM_RE.search(data)

        timestamp = datetime.now().strftime("%H:%M:%S")
        if progress:
            current, log_total, crate = progress
            total_value = log_total
            percent = 100 * current / log_total
            elapsed = max(time.time() - log_start, 1)
            rate = current / elapsed
            eta = "--" if rate == 0 else str(int((log_total - current) / rate)) + "s"
            bar = format_bar(current, log_total, args.width)
            print(
                f"{timestamp} {bar} {current}/{log_total} {percent:.1f}% {crate} ETA {eta}",
                flush=True,
            )
        else:
            print(f"{timestamp} waiting for first crate", flush=True)

        if pass_match:
            print("KERNEL IMAGE BUILD: PASS", flush=True)
            return 0
        if fail_match or oom_match:
            print("KERNEL IMAGE BUILD: FAIL", flush=True)
            return 1
        time.sleep(10)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        sys.exit(130)
