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

# Build a static Linux binary of lxc-extension in a rust container
# (for running the e2e tests from macOS or other non-Linux machines).
# Usage: build-linux.sh <amd64|arm64>   → prints the path of the binary
set -euo pipefail
ARCH="${1:?usage: $0 <amd64|arm64>}"
case "$ARCH" in
    amd64) TARGET=x86_64-unknown-linux-musl ;;
    arm64) TARGET=aarch64-unknown-linux-musl ;;
    *) echo "unsupported arch $ARCH" >&2; exit 1 ;;
esac
SRC="$(cd "$(dirname "$0")/../.." && pwd)"
docker run --rm --platform "linux/$ARCH" -v "$SRC":/src -w /src \
    -e CARGO_TARGET_DIR="/src/target/linux-$ARCH" rust:1-bookworm \
    sh -c "rustup target add $TARGET >/dev/null 2>&1; cargo build -q --release --locked --target $TARGET" >&2
echo "$SRC/target/linux-$ARCH/$TARGET/release/lxc-extension"
