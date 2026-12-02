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

##############################################################################
# Run both end-to-end layers on any machine with Docker (Linux or macOS):
#
#   lxc-host   privileged ubuntu:24.04 container running real LXC
#   cs-sim     apache/cloudstack-simulator management server (amd64)
#
# Usage: local.sh [--lxc-only] [--keep]
#   --lxc-only  only run layer 1 (no management server; ~3 minutes)
#   --keep      leave the containers running afterwards
# Environment: CS_IMAGE (apache/cloudstack-simulator:4.23.0.0), E2E_* as in
# the other scripts.
##############################################################################

set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
CS_IMAGE="${CS_IMAGE:-apache/cloudstack-simulator:4.23.0.0}"
NET=cs-e2e
LXC_ONLY=0
KEEP=0
for a in "$@"; do
    case "$a" in
        --lxc-only) LXC_ONLY=1 ;;
        --keep) KEEP=1 ;;
        *) echo "unknown option $a" >&2; exit 1 ;;
    esac
done

case "$(docker info --format '{{.Architecture}}')" in
    x86_64|amd64) HOST_ARCH=amd64 ;;
    aarch64|arm64) HOST_ARCH=arm64 ;;
    *) echo "unsupported docker architecture" >&2; exit 1 ;;
esac
export E2E_ARCH="${E2E_ARCH:-$HOST_ARCH}"
WORK="$(mktemp -d)"

cleanup() {
    if [ "$KEEP" = 0 ]; then
        docker rm -f lxc-host cs-sim >/dev/null 2>&1 || true
        docker network rm "$NET" >/dev/null 2>&1 || true
    else
        echo "containers lxc-host and cs-sim left running (--keep)"
    fi
    rm -rf "$WORK"
}
trap cleanup EXIT

# Every command in lxc-host must join /init.scope (see setup-lxc-host.sh).
in_lxc_host() {
    docker exec -e E2E_PRIVATE_CGROUPNS=1 -e E2E_ARCH -e E2E_DIST -e E2E_RELEASE -e E2E_VLAN -e E2E_SUBNET \
        lxc-host sh -c 'mkdir -p /sys/fs/cgroup/init.scope; echo $$ > /sys/fs/cgroup/init.scope/cgroup.procs; exec "$@"' sh "$@"
}

echo "==> building lxc-extension for linux/$HOST_ARCH"
HOST_BIN="$("$HERE/build-linux.sh" "$HOST_ARCH")"

docker network create "$NET" >/dev/null 2>&1 || true
docker rm -f lxc-host >/dev/null 2>&1 || true
echo "==> starting LXC host container"
docker run -d --name lxc-host --hostname lxc-host --network "$NET" \
    --privileged --cgroupns=private \
    -v "$HERE":/e2e:ro -v "$(dirname "$HOST_BIN")":/opt/lxc-ext:ro \
    ubuntu:24.04 sleep infinity >/dev/null
in_lxc_host /e2e/setup-lxc-host.sh

echo "==> layer 1: real LXC"
RC=0
in_lxc_host /e2e/real-lxc.sh /opt/lxc-ext/lxc-extension || RC=$?
[ "$LXC_ONLY" = 1 ] && exit "$RC"

echo "==> building lxc-extension for linux/amd64 (management server)"
CS_BIN="$("$HERE/build-linux.sh" amd64)"

if ! docker ps --format '{{.Names}}' | grep -qx cs-sim; then
    echo "==> starting $CS_IMAGE (first boot takes several minutes, longer under emulation)"
    docker rm -f cs-sim >/dev/null 2>&1 || true
    docker run -d --name cs-sim --platform linux/amd64 --network "$NET" -p 8096:8096 "$CS_IMAGE" >/dev/null
fi
API=http://localhost:8096/client/api
for _ in $(seq 1 180); do
    curl -sf -G "$API" --data-urlencode command=listCapabilities --data-urlencode response=json >/dev/null 2>&1 && break
    sleep 5
done
curl -sf -G "$API" --data-urlencode command=listCapabilities --data-urlencode response=json >/dev/null \
    || { echo "management server did not come up" >&2; exit 1; }
if [ "$(curl -s -G "$API" --data-urlencode command=listZones --data-urlencode response=json | jq '.listzonesresponse.count // 0')" = 0 ]; then
    echo "==> deploying simulator zone"
    docker exec cs-sim python3 /root/tools/marvin/marvin/deployDataCenter.py -i /root/setup/dev/advanced.cfg >/dev/null
fi

docker cp -q lxc-host:/tmp/lxc-e2e-key "$WORK/key"
chmod 600 "$WORK/key"

echo "==> layer 2: CloudStack end to end"
BIN="$CS_BIN" CS_API="$API" CS_CONTAINER=cs-sim LXC_HOST=lxc-host LXC_KEY="$WORK/key" \
    LXC_EXEC="docker exec lxc-host" E2E_PRIVATE_CGROUPNS=1 \
    "$HERE/cloudstack-e2e.sh" || RC=$?
exit "$RC"
