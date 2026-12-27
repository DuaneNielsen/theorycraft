#!/bin/sh
# Starts one run of an arm on the lab's runner and writes the results. See README.md.
exec node "$(dirname "$0")/runner/run.mjs" "$@"
