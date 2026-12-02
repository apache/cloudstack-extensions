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
# Layer 1: the lxc-extension binary against real LXC, no management server.
#
# Runs ON the LXC host (prepared by setup-lxc-host.sh) as root and invokes
# the binary exactly like CloudStack does:  <bin> <action> <payload> <timeout>
# Results are verified with LXC's own tools, the cgroup filesystem and real
# traffic over the test VLAN.
#
# Usage: real-lxc.sh /path/to/lxc-extension
# Environment: E2E_DIST/E2E_RELEASE/E2E_ARCH (alpine/3.24/amd64), E2E_VLAN (2210),
#              E2E_SUBNET (10.99.0),
#              E2E_KEY (/root/.ssh/lxc_e2e)
##############################################################################

set -uo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=lib.sh
. "$HERE/lib.sh"

BIN="${1:?usage: $0 /path/to/lxc-extension}"
DIST="${E2E_DIST:-alpine}"
RELEASE="${E2E_RELEASE:-3.24}"
ARCH="${E2E_ARCH:-amd64}"
VLAN="${E2E_VLAN:-2210}"
SUBNET="${E2E_SUBNET:-10.99.0}"
KEY="${E2E_KEY:-/root/.ssh/lxc_e2e}"
if ! jq -e '.status == "error"' >/dev/null 2>&1 <<<"$("$BIN" 2>/dev/null)"; then
    echo "$BIN does not run (missing, not executable or wrong architecture)" >&2
    exit 2
fi
WORK="$(mktemp -d)"
export CLOUDSTACK_LXC_LOG="$WORK/extension.log"

C1="i-2-901-VM"   # local transport, vlan_mode=filter, static IP
C2="i-2-902-VM"   # ssh transport (inline key), vlan_mode=bridge
C3="i-2-903-VM"   # rollback test
MAC1="02:00:5e:10:09:01"
MAC2="02:00:5e:10:09:02"
IP1="$SUBNET.21"

cleanup() {
    for c in "$C1" "$C2" "$C3"; do lxc-destroy -n "$c" -f -s >/dev/null 2>&1 || true; done
    if [ "$FAILED" -gt 0 ]; then
        log "extension log"
        tail -n 80 "$CLOUDSTACK_LXC_LOG" 2>/dev/null
    fi
    rm -rf "$WORK"
}
trap cleanup EXIT

# payload <name> <mac> <extension-details-json> [parameters-json]
payload() {
    jq -n --arg name "$1" --arg mac "$2" --argjson ext "$3" --argjson params "${4:-null}" \
          --arg dist "$DIST" --arg rel "$RELEASE" --arg arch "$ARCH" \
          --arg vlan "vlan://$VLAN" --arg ip "$IP1" --arg gw "$SUBNET.1" '{
        externaldetails: {
            extension: $ext,
            host: {},
            virtualmachine: {dist: $dist, release: $rel, arch: $arch}
        },
        virtualmachinename: $name,
        "cloudstack.vm.details": {
            name: $name, cpus: 1, minRam: 268435456, maxRam: 268435456,
            nics: [{deviceId: 0, mac: $mac, ip: $ip, netmask: "255.255.255.0", gateway: $gw,
                    broadcastUri: $vlan, defaultNic: true, type: "Guest"}]
        },
        parameters: $params
    }' > "$WORK/$1.json"
    echo "$WORK/$1.json"
}

# ext <action> <payload-file>: run the binary, print its stdout, return its rc
ext() {
    "$BIN" "$1" "$2" 600
}

ext_ok() {
    local out rc
    out="$(ext "$1" "$2")"; rc=$?
    if [ $rc -eq 0 ] && { [ -z "$out" ] || [ "$(jq -r .status <<<"$out")" = success ]; }; then
        pass "$1 succeeds${3:+ ($3)}"
    else
        fail "$1${3:+ ($3)}: rc=$rc $out"
    fi
    printf '%s' "$out" > "$WORK/last.json"
}

state() { lxc-info -n "$1" -s -H 2>/dev/null || echo MISSING; }
power() { ext status "$1" | jq -r .power_state; }
in_ct() { lxc-attach -n "$1" -- "${@:2}"; }

##############################################################################
log "environment"
info "binary:  $("$BIN" 2>/dev/null | head -c 200)"
info "LXC:     $(lxc-start --version)"
info "kernel:  $(uname -r)"
info "image:   $DIST/$RELEASE/$ARCH, VLAN $VLAN"

##############################################################################
log "local transport, vlan_mode=filter, static_ip=true"
P1="$(payload "$C1" "$MAC1" '{"transport":"local","bridge":"csbr0","vlan_mode":"filter","static_ip":"true"}')"

ext_ok prepare "$P1"
check_eq "status of missing container is poweroff" poweroff "$(power "$P1")"
ext_ok create "$P1"
check_eq "container is RUNNING after create" RUNNING "$(state "$C1")"
check_eq "status reports poweron" poweron "$(power "$P1")"
check_eq "statuses lists the container" poweron "$(ext statuses "$P1" | jq -r --arg n "$C1" '.power_state[$n]')"

CG="$(lxc-cgroup -n "$C1" memory.max 2>/dev/null)"
check_eq "cgroup memory.max = offering memory" 268435456 "$CG"
check_eq "cgroup cpu.max = 1 vCPU" "100000 100000" "$(lxc-cgroup -n "$C1" cpu.max 2>/dev/null)"
check_eq "eth0 has the CloudStack MAC" "$MAC1" "$(in_ct "$C1" cat /sys/class/net/eth0/address 2>/dev/null)"

VETH="$(lxc-info -n "$C1" -H 2>/dev/null | awk '/^Link:/ {print $2}' | head -1)"
check "host veth $VETH is on csbr0" sh -c "bridge link show dev '$VETH' | grep -q 'master csbr0'"
check "host veth carries VLAN $VLAN untagged (PVID)" sh -c "bridge vlan show dev '$VETH' | grep -Eq '$VLAN.*PVID.*(Egress Untagged|untagged)'"

if wait_for 30 sh -c "lxc-attach -n '$C1' -- ip -4 addr show eth0 | grep -q '$IP1/'"; then
    pass "static IP $IP1 configured inside the container"
else
    fail "static IP $IP1 not present inside the container: $(in_ct "$C1" ip -4 addr show eth0 2>&1 | tr '\n' ' ')"
    in_ct "$C1" ip addr add "$IP1/24" dev eth0 >/dev/null 2>&1 || true   # keep testing the VLAN path
fi
check "host reaches the container over VLAN $VLAN" wait_for 20 ping -c1 -W1 "$IP1"

ext_ok stop "$P1"
check_eq "container STOPPED" STOPPED "$(state "$C1")"
check_eq "status reports poweroff" poweroff "$(power "$P1")"
ext_ok stop "$P1" "idempotent"

# offering change while stopped is applied on start
jq '."cloudstack.vm.details".cpus = 2 | ."cloudstack.vm.details".maxRam = 402653184' "$P1" > "$WORK/p1b.json"
ext_ok start "$WORK/p1b.json"
check_eq "container RUNNING after start" RUNNING "$(state "$C1")"
check_eq "new memory limit applied on start" 402653184 "$(lxc-cgroup -n "$C1" memory.max 2>/dev/null)"
check_eq "new CPU limit applied on start" "200000 100000" "$(lxc-cgroup -n "$C1" cpu.max 2>/dev/null)"
check_eq "managed config block present exactly once" 1 "$(grep -c '^# BEGIN cloudstack-lxc' "$(lxc-config lxc.lxcpath)/$C1/config")"
ext_ok start "$P1" "idempotent"

PID_BEFORE="$(lxc-info -n "$C1" -p -H)"
ext_ok reboot "$P1"
if wait_for 60 sh -c "[ \"\$(lxc-info -n '$C1' -p -H)\" != '$PID_BEFORE' ] && [ \"\$(lxc-info -n '$C1' -s -H)\" = RUNNING ]"; then
    pass "reboot restarted init (pid $PID_BEFORE -> $(lxc-info -n "$C1" -p -H))"
else
    fail "reboot did not restart the container (pid still $(lxc-info -n "$C1" -p -H), state $(state "$C1"))"
fi

##############################################################################
log "custom actions: freeze / snapshots"
ext_ok Freeze "$P1"
check_eq "container FROZEN" FROZEN "$(state "$C1")"
check_eq "frozen container reports poweron" poweron "$(power "$P1")"
ext_ok Unfreeze "$P1"
check_eq "container RUNNING after unfreeze" RUNNING "$(state "$C1")"

ext_ok stop "$P1"
ext_ok CreateSnapshot "$(payload "$C1" "$MAC1" '{"transport":"local","bridge":"csbr0","static_ip":"true"}' '{"snap_comment":"clean state; it'"'"'s fine"}')" "with comment"
ext_ok ListSnapshots "$P1"
check_eq "snapshot snap0 listed" snap0 "$(jq -r '.message[0].name' "$WORK/last.json")"
check_eq "snapshot comment round-trips" "clean state; it's fine" "$(jq -r '.message[0].description' "$WORK/last.json")"
ext_ok start "$P1"
in_ct "$C1" sh -c 'echo dirty > /root/marker' >/dev/null 2>&1
check "marker file written" in_ct "$C1" test -f /root/marker
P1R="$(payload "$C1" "$MAC1" '{"transport":"local","bridge":"csbr0","static_ip":"true"}' '{"snap_name":"snap0"}')"
ext_ok RestoreSnapshot "$P1R" "while running"
check_eq "container RUNNING again after restore" RUNNING "$(state "$C1")"
check "marker file gone after restore" sh -c "! lxc-attach -n '$C1' -- test -f /root/marker"
ext_ok DeleteSnapshot "$P1R"
check_eq "no snapshots left" 0 "$(ext ListSnapshots "$P1" | jq '.message | length')"

##############################################################################
log "ssh transport (inline key) to 127.0.0.1, vlan_mode=bridge"
EXT2="$(jq -n --rawfile key "$KEY" '{host:"127.0.0.1", username:"root", sshkey:$key,
        vlan_mode:"bridge", guest_network_device:"csdummy0", bridge:"csbr0"}')"
P2="$(payload "$C2" "$MAC2" "$EXT2")"
ext_ok create "$P2"
check_eq "container RUNNING (via ssh)" RUNNING "$(state "$C2")"
BR="brcsdummy0-$VLAN"
check "VLAN sub-interface csdummy0.$VLAN created" ip link show "csdummy0.$VLAN"
check "bridge $BR created" ip link show "$BR"
check "csdummy0.$VLAN enslaved to $BR" sh -c "ip -o link show csdummy0.$VLAN | grep -q 'master $BR'"
VETH2="$(lxc-info -n "$C2" -H | awk '/^Link:/ {print $2}' | head -1)"
check "container veth on $BR" sh -c "ip -o link show '$VETH2' | grep -q 'master $BR'"
check_eq "eth0 has the CloudStack MAC" "$MAC2" "$(in_ct "$C2" cat /sys/class/net/eth0/address 2>/dev/null)"
check_eq "statuses over ssh" poweron "$(ext statuses "$P2" | jq -r --arg n "$C2" '.power_state[$n]')"
check "no temporary key files left behind" sh -c "! ls /tmp/cs-lxc-key-* >/dev/null 2>&1"
ext_ok delete "$P2"
check_eq "container destroyed (via ssh)" MISSING "$(state "$C2")"
check "bridge kept after delete (may be shared)" ip link show "$BR"

##############################################################################
log "failure handling"
P3="$(payload "$C3" "$MAC1" '{"transport":"local","bridge":"csbr0","release":"does-not-exist"}')"
jq '.externaldetails.virtualmachine.release = "does-not-exist"' "$P3" > "$WORK/p3.json"
OUT="$(ext create "$WORK/p3.json")"; RC=$?
check_eq "create with unknown image fails" 1 "$RC"
check_eq "error reported as JSON" error "$(jq -r .status <<<"$OUT")"
check_eq "nothing left behind after failed create" MISSING "$(state "$C3")"
OUT="$(ext getconsole "$P1")"
check_contains "getconsole reports unsupported" "not supported" "$OUT"

##############################################################################
log "delete"
ext_ok delete "$P1"
check_eq "container destroyed" MISSING "$(state "$C1")"
ext_ok delete "$P1" "idempotent"
check_eq "status after delete is poweroff" poweroff "$(power "$P1")"

summary
