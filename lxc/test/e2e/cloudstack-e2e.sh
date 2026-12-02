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
# Layer 2: full flow through a real CloudStack management server.
#
#   management server ──runs──► lxc-extension ──ssh──► LXC host
#
# Sets up an Orchestrator extension, an External cluster and an LXC host,
# registers a template, deploys an instance on an L2 (VLAN) network, drives
# its lifecycle and custom actions through the CloudStack API, and verifies
# every step on the LXC host itself. Cleans up afterwards.
#
# Requirements: bash, curl, jq; a management server >= 4.21 with an
# unauthenticated integration API (integration.api.port, e.g. the
# apache/cloudstack-simulator image) and an existing zone + pod.
#
# Environment:
#   BIN            lxc-extension binary for the management server's architecture (required)
#   CS_API         integration API URL            (http://localhost:8096/client/api)
#   CS_CONTAINER   docker container of the management server, used to install
#                  the binary; empty = install with plain cp on this machine (cs-sim)
#   CS_EXT_BASE    extensions directory on the management server
#                  (/root/extensions for the simulator / developer mode,
#                   /usr/share/cloudstack-management/extensions for packages)
#   LXC_HOST       LXC host address as seen from the management server (required)
#   LXC_KEY        private key authorised for root on the LXC host  (required)
#   LXC_EXEC       command prefix to run verification commands on the LXC host,
#                  e.g. "sudo" (tests run on the LXC host) or "docker exec lxc-host"
#   E2E_DIST/E2E_RELEASE/E2E_ARCH   image (alpine/3.24/amd64)
#   E2E_VLAN       VLAN of the test network (2210; must match setup-lxc-host.sh and
#                  be outside the zone's dynamic VLAN range)
#   E2E_SUBNET     test subnet on that VLAN (10.99.0; must match setup-lxc-host.sh)
#   E2E_KEEP=1     keep everything for debugging
##############################################################################

set -uo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=lib.sh
. "$HERE/lib.sh"

BIN="${BIN:?set BIN to the lxc-extension binary}"
CS_API="${CS_API:-http://localhost:8096/client/api}"
CS_CONTAINER="${CS_CONTAINER-cs-sim}"
CS_EXT_BASE="${CS_EXT_BASE:-/root/extensions}"
LXC_HOST="${LXC_HOST:?set LXC_HOST}"
LXC_KEY="${LXC_KEY:?set LXC_KEY}"
LXC_EXEC="${LXC_EXEC:-sudo}"
DIST="${E2E_DIST:-alpine}"
RELEASE="${E2E_RELEASE:-3.24}"
ARCH="${E2E_ARCH:-amd64}"
VLAN="${E2E_VLAN:-2210}"
SUFFIX="$(date +%s | tail -c 6)"
EXT_NAME="lxc-e2e-$SUFFIX"
TEST_IP="${E2E_SUBNET:-10.99.0}.31"

declare -A ID   # created resources, for verification and cleanup

# --------------------------------------------------------------------------
# helpers
# --------------------------------------------------------------------------

# api <command> [key=value ...]  → JSON response (async jobs are awaited and
# their jobresult returned). Exit status 1 on API errors.
api() {
    local cmd=$1; shift
    local args=(--data-urlencode "command=$cmd" --data-urlencode "response=json")
    local kv
    for kv in "$@"; do args+=(--data-urlencode "$kv"); done
    local out
    out="$(curl -sS -m 120 -G "$CS_API" "${args[@]}")" || { echo "{\"curl\":\"failed\"}"; return 1; }
    if jq -e '.. | objects | select(has("errortext"))' >/dev/null 2>&1 <<<"$out"; then
        echo "$out"; return 1
    fi
    local job
    job="$(jq -r '.[] | .jobid? // empty' <<<"$out")"
    if [ -z "$job" ]; then echo "$out"; return 0; fi
    local deadline=$(( $(date +%s) + ${API_JOB_TIMEOUT:-900} )) res status
    while :; do
        res="$(curl -sS -m 60 -G "$CS_API" --data-urlencode command=queryAsyncJobResult \
               --data-urlencode "jobid=$job" --data-urlencode response=json)"
        status="$(jq -r '.queryasyncjobresultresponse.jobstatus' <<<"$res")"
        case "$status" in
            1) jq '.queryasyncjobresultresponse.jobresult' <<<"$res"; return 0 ;;
            2) jq '.queryasyncjobresultresponse.jobresult' <<<"$res"; return 1 ;;
        esac
        [ "$(date +%s)" -ge "$deadline" ] && { echo "{\"timeout\":\"job $job\"}"; return 1; }
        sleep 3
    done
}

# first "id" in a response, whatever the wrapper object is called
rid() { jq -r '[.. | objects | select(has("id")) | .id][0] // "null"' <<<"$R"; }
# first value of <field> in a response
rfield() { jq -r --arg f "$1" '[.. | objects | select(has($f)) | .[$f]][0] // "null"' <<<"$R"; }

# api_ok "<description>" <command> [args...] → stores response in $R
api_ok() {
    local desc=$1; shift
    if R="$(api "$@")"; then pass "$desc"; return 0; fi
    fail "$desc: $(jq -c . <<<"$R" 2>/dev/null | head -c 600)"
    return 1
}

# on_host "<shell script>" → run on the LXC host
on_host() {
    local pre=""
    # local.sh runs LXC inside a container with a private cgroup namespace
    [ "${E2E_PRIVATE_CGROUPNS:-0}" = 1 ] && pre='echo $$ > /sys/fs/cgroup/init.scope/cgroup.procs; '
    # shellcheck disable=SC2086
    $LXC_EXEC sh -c "$pre$1"
}

host_state() { on_host "lxc-info -n '$1' -s -H 2>/dev/null || echo MISSING"; }

vm_field() {
    api listVirtualMachines "id=${ID[vm]}" listall=true \
        | jq -r ".listvirtualmachinesresponse.virtualmachine[0].$1"
}

wait_vm_state() {   # <state> <seconds>
    wait_for "$2" sh -c "[ \"\$(curl -sS -G '$CS_API' --data-urlencode command=listVirtualMachines \
        --data-urlencode id=${ID[vm]} --data-urlencode listall=true --data-urlencode response=json \
        | jq -r '.listvirtualmachinesresponse.virtualmachine[0].state')\" = '$1' ]"
}

# run_action <name> [parameters[0].k=v ...] → extension stdout in $DETAILS
run_action() {
    local name=$1; shift
    DETAILS=""
    api_ok "runCustomAction $name" runCustomAction "customactionid=${ID[action_$name]}" \
        resourcetype=VirtualMachine "resourceid=${ID[vm]}" "$@" || return 1
    if [ "$(jq -r '.customactionresult.success' <<<"$R")" = true ]; then
        pass "$name reported success"
    else
        fail "$name: $(jq -c '.customactionresult.result' <<<"$R")"
    fi
    DETAILS="$(jq -r '.customactionresult.result.details // empty' <<<"$R")"
}

cleanup() {
    if [ "${E2E_KEEP:-0}" = 1 ]; then
        log "E2E_KEEP=1: leaving resources in place: $(declare -p ID)"
        return
    fi
    log "cleanup"
    [ -n "${ID[vm]:-}" ]       && api destroyVirtualMachine "id=${ID[vm]}" expunge=true >/dev/null
    [ -n "${ID[network]:-}" ]  && api deleteNetwork "id=${ID[network]}" forced=true >/dev/null
    if [ -n "${ID[netoff]:-}" ]; then
        api updateNetworkOffering "id=${ID[netoff]}" state=Disabled >/dev/null
        api deleteNetworkOffering "id=${ID[netoff]}" >/dev/null
    fi
    [ -n "${ID[offering]:-}" ] && api deleteServiceOffering "id=${ID[offering]}" >/dev/null
    [ -n "${ID[template]:-}" ] && api deleteTemplate "id=${ID[template]}" forced=true >/dev/null
    if [ -n "${ID[host]:-}" ]; then
        api prepareHostForMaintenance "id=${ID[host]}" >/dev/null
        api deleteHost "id=${ID[host]}" forced=true forcedestroylocalstorage=true >/dev/null
    fi
    for k in "${!ID[@]}"; do
        case "$k" in action_*) api deleteCustomAction "id=${ID[$k]}" >/dev/null ;; esac
    done
    if [ -n "${ID[cluster]:-}" ]; then
        [ -n "${ID[extension]:-}" ] && api unregisterExtension "id=${ID[extension]}" \
            "resourceid=${ID[cluster]}" resourcetype=Cluster >/dev/null
        api deleteCluster "id=${ID[cluster]}" >/dev/null
    fi
    [ -n "${ID[extension]:-}" ] && api deleteExtension "id=${ID[extension]}" cleanup=true >/dev/null
    if [ -n "${ID[instance]:-}" ]; then
        on_host "lxc-destroy -n '${ID[instance]}' -f -s" >/dev/null 2>&1
    fi
    info "done"
}

dump_logs() {
    [ "$FAILED" -gt 0 ] || return 0
    log "diagnostics"
    if [ -n "$CS_CONTAINER" ]; then
        info "extension log on the management server:"
        docker exec "$CS_CONTAINER" tail -n 60 /var/log/cloudstack/extensions/lxc-extension.log 2>/dev/null | sed 's/^/      /'
    fi
    info "containers on the LXC host:"
    on_host "lxc-ls -f" 2>/dev/null | sed 's/^/      /'
}
trap 'dump_logs; cleanup' EXIT

# Remove resources left behind by earlier (aborted or E2E_KEEP) runs; they
# would block the test VLAN and the host URL.
prune_leftovers() {
    local q id
    q() { api "$@" listall=true 2>/dev/null; }
    for id in $(q listVirtualMachines | jq -r '.. | objects | select(.name? // "" | startswith("lxc-e2e-")) | .id? // empty'); do
        api destroyVirtualMachine "id=$id" expunge=true >/dev/null
    done
    for id in $(q listNetworks | jq -r '.listnetworksresponse.network[]? | select(.name | startswith("lxc-e2e-")) | .id'); do
        api deleteNetwork "id=$id" forced=true >/dev/null
    done
    for id in $(q listClusters | jq -r '.listclustersresponse.cluster[]? | select(.name | startswith("lxc-e2e-")) | .id'); do
        local h
        for h in $(api listHosts "clusterid=$id" | jq -r '.listhostsresponse.host[]?.id'); do
            api prepareHostForMaintenance "id=$h" >/dev/null
            api deleteHost "id=$h" forced=true >/dev/null
        done
        local e
        for e in $(api listExtensions | jq -r '.listextensionsresponse.extension[]? | select(.name | startswith("lxc-e2e-")) | .id'); do
            api unregisterExtension "id=$e" "resourceid=$id" resourcetype=Cluster >/dev/null
        done
        api deleteCluster "id=$id" >/dev/null
    done
    for id in $(api listTemplates templatefilter=all | jq -r '.listtemplatesresponse.template[]? | select(.name | startswith("lxc-")) | select(.hypervisor == "External") | .id'); do
        api deleteTemplate "id=$id" forced=true >/dev/null
    done
    for id in $(api listExtensions | jq -r '.listextensionsresponse.extension[]? | select(.name | startswith("lxc-e2e-")) | .id'); do
        for a in $(api listCustomActions "extensionid=$id" | jq -r '.. | objects | select(has("extensionid")) | .id'); do
            api deleteCustomAction "id=$a" >/dev/null
        done
        api deleteExtension "id=$id" cleanup=true >/dev/null
    done
    for id in $(q listServiceOfferings | jq -r '.listserviceofferingsresponse.serviceoffering[]? | select(.name | startswith("lxc-e2e-")) | .id'); do
        api deleteServiceOffering "id=$id" >/dev/null
    done
    for id in $(api listNetworkOfferings | jq -r '.listnetworkofferingsresponse.networkoffering[]? | select(.name | startswith("lxc-e2e-")) | .id'); do
        api updateNetworkOffering "id=$id" state=Disabled >/dev/null
        api deleteNetworkOffering "id=$id" >/dev/null
    done
}

# --------------------------------------------------------------------------
log "management server"
api_ok "API reachable" listCapabilities || { summary; exit 1; }
info "CloudStack $(jq -r '.listcapabilitiesresponse.capability.cloudstackversion' <<<"$R")"
ID[zone]="$(api listZones | jq -r '.listzonesresponse.zone[0].id')"
ID[pod]="$(api listPods "zoneid=${ID[zone]}" | jq -r '.listpodsresponse.pod[0].id')"
[ "${ID[zone]}" != null ] && [ "${ID[pod]}" != null ] || { fail "no zone/pod found"; summary; exit 1; }
info "zone ${ID[zone]}, pod ${ID[pod]}"
prune_leftovers
info "leftovers from earlier runs removed"

# --------------------------------------------------------------------------
log "install the extension"
DEST="$CS_EXT_BASE/$EXT_NAME/lxc-extension"
if [ -n "$CS_CONTAINER" ]; then
    docker exec "$CS_CONTAINER" mkdir -p "$CS_EXT_BASE/$EXT_NAME" \
        && docker cp -q "$BIN" "$CS_CONTAINER:$DEST" \
        && docker exec "$CS_CONTAINER" chmod 0755 "$DEST"
else
    mkdir -p "$CS_EXT_BASE/$EXT_NAME" && install -m 0755 "$BIN" "$DEST"
fi
check "binary installed at $DEST" test $? -eq 0

api_ok "createExtension $EXT_NAME" createExtension "name=$EXT_NAME" type=Orchestrator \
    path=lxc-extension state=Enabled \
    "details[0].bridge=csbr0" "details[0].vlan_mode=filter" \
    "details[0].sshkey=$(cat "$LXC_KEY")" || { summary; exit 1; }
# Where an inline private key can live (CloudStack 4.23):
#  - extension details: yes (varchar 4096, passed to the extension)
#  - cluster registration details: no, "sshkey"/"password" are stored hidden
#    and hidden details are left out of the payload
#  - host details: no, values are limited to 255 characters
# A key *path* on the management server works at every level. Likewise, do
# not list credentials in reservedresourcedetails: reserved names are stored
# hidden and therefore never reach the extension.
ID[extension]="$(rid)"
check_eq "extension enabled" Enabled "$(rfield state)"
if wait_for 120 sh -c "curl -sS -G '$CS_API' --data-urlencode command=listExtensions \
        --data-urlencode id=${ID[extension]} --data-urlencode response=json \
        | jq -e '.listextensionsresponse.extension[0].pathready == true'"; then
    pass "management server sees the entry point (pathready)"
else
    fail "extension path not ready: $(api listExtensions "id=${ID[extension]}" | jq -c '.listextensionsresponse.extension[0] | {path, pathready}')"
fi

# --------------------------------------------------------------------------
log "cluster and LXC host"
api_ok "addCluster (External)" addCluster "zoneid=${ID[zone]}" "podid=${ID[pod]}" \
    "clustername=lxc-e2e-$SUFFIX" hypervisor=External clustertype=CloudManaged || { summary; exit 1; }
ID[cluster]="$(rid)"

# cluster-level details arrive as externaldetails.resourcemap
api_ok "registerExtension with cluster (stop_timeout=30)" registerExtension \
    "extensionid=${ID[extension]}" "resourceid=${ID[cluster]}" resourcetype=Cluster \
    "details[0].stop_timeout=30"

api_ok "addHost $LXC_HOST" addHost "zoneid=${ID[zone]}" "podid=${ID[pod]}" "clusterid=${ID[cluster]}" \
    hypervisor=External "url=http://$LXC_HOST" username=External password=External \
    "externaldetails[0].host=$LXC_HOST" "externaldetails[0].username=root" \
    "externaldetails[0].ssh_strict_host_key_checking=no" || { summary; exit 1; }
ID[host]="$(rid)"
if wait_for 180 sh -c "curl -sS -G '$CS_API' --data-urlencode command=listHosts --data-urlencode id=${ID[host]} \
        --data-urlencode response=json | jq -e '.listhostsresponse.host[0].state == \"Up\"'"; then
    pass "host is Up"
else
    fail "host not Up: $(api listHosts "id=${ID[host]}" | jq -c '.listhostsresponse.host[0] | {state, resourcestate}')"
fi

# --------------------------------------------------------------------------
log "template, offerings, network"
OSTYPE="$(api listOsTypes "description=Other Linux (64-bit)" | jq -r '.listostypesresponse.ostype[0].id')"
api_ok "registerTemplate $DIST/$RELEASE/$ARCH" registerTemplate "name=lxc-$DIST-$RELEASE-$SUFFIX" \
    "displaytext=LXC $DIST $RELEASE" "zoneid=${ID[zone]}" hypervisor=External format=External \
    "url=http://lxc.invalid/$DIST-$RELEASE" "ostypeid=$OSTYPE" "extensionid=${ID[extension]}" \
    ispublic=true requireshvm=false \
    "externaldetails[0].dist=$DIST" "externaldetails[0].release=$RELEASE" "externaldetails[0].arch=$ARCH" \
    || { summary; exit 1; }
ID[template]="$(rid)"
if wait_for 120 sh -c "curl -sS -G '$CS_API' --data-urlencode command=listTemplates --data-urlencode templatefilter=all \
        --data-urlencode id=${ID[template]} --data-urlencode response=json \
        | jq -e '.listtemplatesresponse.template[0].isready == true'"; then
    pass "template ready"
else
    fail "template not ready"
fi

api_ok "createServiceOffering (1 vCPU, 256 MiB)" createServiceOffering "name=lxc-e2e-$SUFFIX" \
    displaytext=lxc-e2e cpunumber=1 cpuspeed=500 memory=256
ID[offering]="$(rid)"

api_ok "createNetworkOffering (L2, specify VLAN)" createNetworkOffering "name=lxc-e2e-l2-$SUFFIX" \
    displaytext=lxc-e2e-l2 guestiptype=L2 traffictype=GUEST specifyvlan=true
ID[netoff]="$(rid)"
api_ok "enable network offering" updateNetworkOffering "id=${ID[netoff]}" state=Enabled
api_ok "createNetwork (VLAN $VLAN)" createNetwork "zoneid=${ID[zone]}" "name=lxc-e2e-$SUFFIX" \
    displaytext=lxc-e2e "networkofferingid=${ID[netoff]}" "vlan=$VLAN"
ID[network]="$(rid)"

# --------------------------------------------------------------------------
log "deploy"
api_ok "deployVirtualMachine" deployVirtualMachine "zoneid=${ID[zone]}" "templateid=${ID[template]}" \
    "serviceofferingid=${ID[offering]}" "networkids=${ID[network]}" "name=lxc-e2e-$SUFFIX" \
    || { summary; exit 1; }
ID[vm]="$(jq -r '.virtualmachine.id' <<<"$R")"
ID[instance]="$(jq -r '.virtualmachine.instancename' <<<"$R")"
MAC="$(jq -r '.virtualmachine.nic[0].macaddress' <<<"$R")"
check_eq "instance Running in CloudStack" Running "$(jq -r '.virtualmachine.state' <<<"$R")"
check_eq "placed on the LXC host" "${ID[host]}" "$(jq -r '.virtualmachine.hostid' <<<"$R")"
info "instance ${ID[instance]}, MAC $MAC"

INST="${ID[instance]}"
check_eq "container RUNNING on the LXC host" RUNNING "$(host_state "$INST")"
check_eq "container MAC = CloudStack NIC MAC" "$MAC" \
    "$(on_host "lxc-attach -n '$INST' -- cat /sys/class/net/eth0/address" 2>/dev/null)"
check_eq "memory.max = offering (256 MiB)" 268435456 "$(on_host "lxc-cgroup -n '$INST' memory.max")"
check_eq "cpu.max = 1 vCPU" "100000 100000" "$(on_host "lxc-cgroup -n '$INST' cpu.max")"
VETH="$(on_host "lxc-info -n '$INST' -H" | awk '/^Link:/ {print $2}' | head -1)"
check "host veth in VLAN $VLAN on csbr0" on_host "bridge vlan show dev '$VETH' | grep -Eq '$VLAN.*PVID'"
check "traffic over VLAN $VLAN reaches the container" on_host \
    "lxc-attach -n '$INST' -- ip addr add $TEST_IP/24 dev eth0; ping -c2 -W2 $TEST_IP"

# --------------------------------------------------------------------------
log "lifecycle through the API"
api_ok "stopVirtualMachine" stopVirtualMachine "id=${ID[vm]}"
check_eq "CloudStack state Stopped" Stopped "$(vm_field state)"
check_eq "container STOPPED" STOPPED "$(host_state "$INST")"
if [ -n "$CS_CONTAINER" ]; then
    check "cluster detail stop_timeout=30 used by lxc-stop" docker exec "$CS_CONTAINER" \
        grep -q "lxc-stop -n $INST -t 30" /var/log/cloudstack/extensions/lxc-extension.log
fi

api_ok "startVirtualMachine" startVirtualMachine "id=${ID[vm]}"
check_eq "CloudStack state Running" Running "$(vm_field state)"
check_eq "container RUNNING" RUNNING "$(host_state "$INST")"

PID1="$(on_host "lxc-info -n '$INST' -p -H")"
api_ok "rebootVirtualMachine" rebootVirtualMachine "id=${ID[vm]}"
if wait_for 60 sh -c "[ \"\$($LXC_EXEC lxc-info -n '$INST' -p -H 2>/dev/null)\" != '$PID1' ]"; then
    pass "container init restarted"
else
    fail "container not rebooted (init pid still $PID1)"
fi

# --------------------------------------------------------------------------
log "power state sync (out-of-band stop on the host)"
on_host "lxc-stop -n '$INST' -k" >/dev/null 2>&1
if wait_vm_state Stopped "${E2E_SYNC_TIMEOUT:-420}"; then
    pass "CloudStack noticed the container stopped (statuses/status)"
else
    fail "CloudStack still reports $(vm_field state) after out-of-band stop"
fi
api_ok "start again" startVirtualMachine "id=${ID[vm]}"
check_eq "container RUNNING" RUNNING "$(host_state "$INST")"

# --------------------------------------------------------------------------
log "custom actions"
for a in ListSnapshots CreateSnapshot RestoreSnapshot DeleteSnapshot Freeze Unfreeze; do
    params=()
    case "$a" in
        CreateSnapshot) params=("parameters[0].name=snap_comment" "parameters[0].type=STRING" "parameters[0].required=false") ;;
        RestoreSnapshot|DeleteSnapshot) params=("parameters[0].name=snap_name" "parameters[0].type=STRING" "parameters[0].required=true") ;;
    esac
    if api_ok "addCustomAction $a" addCustomAction "extensionid=${ID[extension]}" "name=$a" \
            resourcetype=VirtualMachine enabled=true timeout=300 "${params[@]}"; then
        ID[action_$a]="$(rid)"
    fi
done

run_action Freeze
check_eq "container FROZEN" FROZEN "$(host_state "$INST")"
run_action Unfreeze
check_eq "container RUNNING" RUNNING "$(host_state "$INST")"

api_ok "stop for snapshot" stopVirtualMachine "id=${ID[vm]}"
run_action CreateSnapshot "parameters[0].snap_comment=taken via CloudStack"
run_action ListSnapshots
check_eq "snapshot listed through CloudStack" snap0 "$(jq -r '.message[0].name' <<<"$DETAILS" 2>/dev/null)"
check_eq "snapshot comment through CloudStack" "taken via CloudStack" "$(jq -r '.message[0].description' <<<"$DETAILS" 2>/dev/null)"
api_ok "start" startVirtualMachine "id=${ID[vm]}"
on_host "lxc-attach -n '$INST' -- touch /root/after-snapshot" >/dev/null 2>&1
run_action RestoreSnapshot "parameters[0].snap_name=snap0"
check_eq "container RUNNING after restore" RUNNING "$(host_state "$INST")"
check "file created after the snapshot is gone" on_host "! lxc-attach -n '$INST' -- test -e /root/after-snapshot"
run_action DeleteSnapshot "parameters[0].snap_name=snap0"
run_action ListSnapshots
check_eq "no snapshots left" 0 "$(jq '.message | length' <<<"$DETAILS" 2>/dev/null)"

# --------------------------------------------------------------------------
log "destroy"
api_ok "destroyVirtualMachine (expunge)" destroyVirtualMachine "id=${ID[vm]}" expunge=true
if wait_for 120 sh -c "[ \"\$($LXC_EXEC lxc-info -n '$INST' -s -H 2>/dev/null || echo MISSING)\" = MISSING ]"; then
    pass "container destroyed on the LXC host"
    unset 'ID[vm]'
else
    fail "container still exists: $(host_state "$INST")"
fi

summary
