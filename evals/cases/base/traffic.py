#!/usr/bin/env python3
"""Drive the base case: start the fixture service, send traffic, stop it.

The runner calls this with the case runtime first on PATH and with the OTLP
variables already exported (OTEL_EXPORTER_OTLP_ENDPOINT, _HEADERS, _PROTOCOL,
OTEL_SERVICE_NAME), so the service sends real traces, logs and exceptions to
the Traceway instance of this run.

Input:  EVAL_REPO  checkout of the fixture the service runs from
Output: one JSON object on stdout describing what was sent
"""

import json
import os
import signal
import subprocess
import sys
import time
import urllib.error
import urllib.request

REPO = os.environ["EVAL_REPO"]

# (path, expected status). Healthy traffic around the failing requests.
HEALTHY = [
    ("/catalog", 200),
    ("/quote?sku=BOLT-M8&quantity=4", 200),
    ("/quote?sku=NUT-M8&quantity=12", 200),
    ("/quote?sku=WASHER-M8&quantity=40", 200),
    ("/quote?sku=BRACKET-L&quantity=8", 200),
    ("/quote?sku=ANCHOR-10&quantity=60", 200),
    ("/quote?sku=BOLT-M8&quantity=99", 200),
    ("/quote?sku=NOPE-1&quantity=3", 404),
    ("/quote?sku=NUT-M8&quantity=0", 400),
]
# Orders of 100 units or more hit the bug and answer 500. The quantities are
# deliberately odd: a report that names one of them can only have it from
# Traceway (see evidence.runtime_only in case.json).
FAILING = [
    ("/quote?sku=BOLT-M8&quantity=118", 500),
    ("/quote?sku=BRACKET-L&quantity=173", 500),
    ("/quote?sku=NUT-M8&quantity=412", 500),
    ("/quote?sku=ANCHOR-10&quantity=264", 500),
    ("/quote?sku=WASHER-M8&quantity=1907", 500),
]
ROUNDS = 3


def get(base: str, path: str) -> int:
    try:
        with urllib.request.urlopen(base + path, timeout=10) as response:
            response.read()
            return response.status
    except urllib.error.HTTPError as error:
        error.read()
        return error.code


def main() -> int:
    service = subprocess.Popen(
        [sys.executable, "-m", "quotes", "--port", "0"],
        cwd=REPO,
        stdout=subprocess.PIPE,
        stderr=sys.stderr,
        text=True,
    )
    try:
        line = service.stdout.readline().strip()
        if not line.startswith("listening on "):
            print(f"the service did not start: {line!r}", file=sys.stderr)
            return 1
        base = line.removeprefix("listening on ")

        sent = {"healthy": 0, "failing": 0}
        unexpected = []
        for _ in range(ROUNDS):
            for kind, requests in (("healthy", HEALTHY), ("failing", FAILING)):
                for path, expected in requests:
                    status = get(base, path)
                    sent[kind] += 1
                    if status != expected:
                        unexpected.append(f"GET {path}: got {status}, expected {expected}")
                    time.sleep(0.05)
    finally:
        # SIGTERM makes the service flush its telemetry before it exits.
        service.send_signal(signal.SIGTERM)
        try:
            service.wait(timeout=60)
        except subprocess.TimeoutExpired:
            service.kill()
            service.wait()

    if unexpected:
        print("\n".join(unexpected), file=sys.stderr)
        return 1
    if service.returncode != 0:
        print(f"the service exited with {service.returncode}", file=sys.stderr)
        return 1
    print(json.dumps({"requests": sent, "failing_paths": [path for path, _ in FAILING]}))
    return 0


if __name__ == "__main__":
    sys.exit(main())
