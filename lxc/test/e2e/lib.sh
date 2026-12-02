#!/usr/bin/env bash
# Licensed to the Apache Software Foundation (ASF) under one
# or more contributor license agreements.  See the NOTICE file
# distributed with this work for additional information
# regarding copyright ownership.  The ASF licenses this file
# to you under the Apache License, Version 2.0 (the
# "License"); you may not use this file except in compliance
# with the License.  You may obtain a copy of the License at
#
#   http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing,
# software distributed under the License is distributed on an
# "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY
# KIND, either express or implied.  See the License for the
# specific language governing permissions and limitations
# under the License.

# Small assertion helpers shared by the end-to-end scripts (sourced).

if [ "${BASH_VERSINFO[0]:-0}" -lt 4 ]; then
    echo "bash >= 4 is required (on macOS: brew install bash)" >&2
    exit 2
fi

PASSED=0
FAILED=0
FAILURES=()

log()  { printf '\n\033[1m==> %s\033[0m\n' "$*"; }
info() { printf '    %s\n' "$*"; }

pass() {
    PASSED=$((PASSED + 1))
    printf '    \033[32mok\033[0m   %s\n' "$*"
}

fail() {
    FAILED=$((FAILED + 1))
    FAILURES+=("$*")
    printf '    \033[31mFAIL\033[0m %s\n' "$*"
}

# check "<description>" <command...>
check() {
    local desc=$1; shift
    if "$@" >/dev/null 2>&1; then pass "$desc"; else fail "$desc"; fi
}

# check_eq "<description>" <expected> <actual>
check_eq() {
    if [ "$2" = "$3" ]; then pass "$1"; else fail "$1 (expected '$2', got '$3')"; fi
}

# check_contains "<description>" <needle> <haystack>
check_contains() {
    case "$3" in
        *"$2"*) pass "$1" ;;
        *) fail "$1 ('$2' not found in: $(printf '%s' "$3" | head -c 400))" ;;
    esac
}

# wait_for <seconds> <command...>: retry until the command succeeds.
wait_for() {
    local deadline=$(( $(date +%s) + $1 )); shift
    until "$@" >/dev/null 2>&1; do
        [ "$(date +%s)" -ge "$deadline" ] && return 1
        sleep 2
    done
}

summary() {
    printf '\n\033[1m%d passed, %d failed\033[0m\n' "$PASSED" "$FAILED"
    if [ "$FAILED" -gt 0 ]; then
        printf '  - %s\n' "${FAILURES[@]}"
        return 1
    fi
}
