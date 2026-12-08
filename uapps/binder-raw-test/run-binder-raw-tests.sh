#!/bin/sh
# SPDX-License-Identifier: Apache-2.0
# Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
# See LICENSES for license details.
#
# Run all four Binder raw-protocol suites and sum their failure counts.
# Each suite is a freestanding arm64 binary that prints "ok"/"FAIL" lines and
# exits with its failure count. Manual invocation; no autostart.

total=0
for t in ${SUITES:-binder_basic binder_refs binder_nested binder_unwind}; do
    echo "=== ${t} ==="
    "/usr/local/bin/${t}"
    rc=$?
    echo "--- ${t} failures: ${rc}"
    total=$((total + rc))
done

echo "=== binder-raw-test total failures: ${total} ==="
if [ "${total}" -eq 0 ]; then
    echo "ALL BINDER RAW TESTS PASSED"
else
    echo "SOME BINDER RAW TESTS FAILED"
fi
exit "${total}"