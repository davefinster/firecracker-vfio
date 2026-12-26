#!/bin/bash

# Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
# SPDX-License-Identifier: Apache-2.0

# The lines of the logs that say how a run went. Takes log files; default /tmp/*.log.

for f in "${@:-/tmp/*.log}"; do for l in $f; do
    echo "######## $(basename "$l" .log)"
    tr -d '\r' <"$l" | grep -E '^=== host|exit [0-9]|^traffic|TIMEOUT|UNPLUGGED|rng .* read|double fault|Kernel panic|BUG:' | cut -c1-170
done; done
