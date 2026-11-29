#!/usr/bin/env bash
# Prepare the runtime of the base case: a Python virtualenv with the
# fixture's dependencies. The runner puts $EVAL_CASE_ENV/bin first on PATH
# for the traffic script, the SRE agent (so the coding tool can run the
# fixture's tests) and the graders.
#
# Input:  EVAL_CASE_DIR  this directory
#         EVAL_CASE_ENV  an empty directory this script may fill
set -euo pipefail

python3 -m venv "$EVAL_CASE_ENV"
"$EVAL_CASE_ENV/bin/python" -m pip install --quiet --disable-pip-version-check \
  -r "$EVAL_CASE_DIR/fixture/requirements.txt"
"$EVAL_CASE_ENV/bin/python" -c 'import opentelemetry.sdk.trace, opentelemetry.exporter.otlp.proto.http, opentelemetry.instrumentation.logging.handler'
"$EVAL_CASE_ENV/bin/python" --version
