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
# Prepare an Ubuntu/Debian machine as an LXC host for the end-to-end tests.
# Must run as root. Works on a VM (e.g. a GitHub Actions runner) and inside
# a privileged container (local runs, see local.sh, which sets
# E2E_PRIVATE_CGROUPNS=1).
#
# Creates:
#   csbr0              VLAN-filtering bridge        (vlan_mode=filter)
#   csbr0.<vlan>       host leg on the test VLAN with <subnet>.1/24, so
#                      containers can be pinged
#   csdummy0           dummy parent NIC              (vlan_mode=bridge)
#   /root/.ssh         key pair authorised for root  (ssh transport tests)
#
# Environment:
#   E2E_VLAN      test VLAN id (default 2210, outside the simulator's 100-200)
#   E2E_SUBNET    first three octets of the test subnet (default 10.99.0)
#   E2E_KEY_OUT   where to copy the private key (default /tmp/lxc-e2e-key)
##############################################################################

set -euo pipefail

E2E_VLAN="${E2E_VLAN:-2210}"
E2E_SUBNET="${E2E_SUBNET:-10.99.0}"
E2E_KEY_OUT="${E2E_KEY_OUT:-/tmp/lxc-e2e-key}"

log() { printf '[setup] %s\n' "$*"; }

in_container() { [ -f /.dockerenv ] || grep -qa container= /proc/1/environ 2>/dev/null; }

export DEBIAN_FRONTEND=noninteractive
if ! command -v lxc-create >/dev/null || ! command -v sshd >/dev/null; then
    log "installing packages"
    apt-get update -qq
    apt-get install -y -qq --no-install-recommends \
        lxc lxc-templates uidmap apparmor openssh-server openssh-client iproute2 iputils-ping \
        bridge-utils gnupg wget ca-certificates xz-utils rsync jq sed procps >/dev/null
fi
log "$(lxc-start --version 2>/dev/null | sed 's/^/LXC /')"

# --- cgroup v2 -------------------------------------------------------------
if [ "$(stat -fc %T /sys/fs/cgroup)" != "cgroup2fs" ]; then
    echo "cgroup v2 is required for the tests" >&2
    exit 1
fi
if [ "${E2E_PRIVATE_CGROUPNS:-0}" = 1 ]; then
    # Inside a container with a private cgroup namespace (local.sh): LXC puts
    # containers under PID 1's cgroup minus a trailing "/init.scope", like on
    # a systemd host. Move every process into /init.scope so the namespace
    # root has no processes and controllers can be delegated. Processes
    # started later with "docker exec" must join /init.scope as well.
    mkdir -p /sys/fs/cgroup/init.scope
    for p in $(cat /sys/fs/cgroup/cgroup.procs); do echo "$p" > /sys/fs/cgroup/init.scope/cgroup.procs 2>/dev/null || true; done
    for c in $(cat /sys/fs/cgroup/cgroup.controllers); do
        echo "+$c" > /sys/fs/cgroup/cgroup.subtree_control 2>/dev/null || true
    done
fi
if in_container; then
    # Nested AppArmor is not available inside Docker.
    grep -q '^lxc.apparmor.profile' /etc/lxc/default.conf 2>/dev/null \
        || echo 'lxc.apparmor.profile = unconfined' >> /etc/lxc/default.conf
fi
log "cgroup controllers: $(cat /sys/fs/cgroup/cgroup.subtree_control)"

# --- networking --------------------------------------------------------------
if ! ip link show csbr0 >/dev/null 2>&1; then
    log "creating VLAN-filtering bridge csbr0"
    ip link add csbr0 type bridge vlan_filtering 1
fi
# A port-less bridge can end up with an all-zero MAC, which VLAN interfaces
# on top of it inherit and then refuse to come up. Pin locally administered MACs.
ip link set csbr0 address 02:c5:00:00:00:01
ip link set csbr0 up
bridge vlan add dev csbr0 vid "$E2E_VLAN" self 2>/dev/null || true
if ! ip link show "csbr0.$E2E_VLAN" >/dev/null 2>&1; then
    ip link add link csbr0 name "csbr0.$E2E_VLAN" type vlan id "$E2E_VLAN"
fi
ip link set "csbr0.$E2E_VLAN" address 02:c5:00:00:00:02
ip link set "csbr0.$E2E_VLAN" up
ip addr replace "$E2E_SUBNET.1/24" dev "csbr0.$E2E_VLAN"
if ! ip link show csdummy0 >/dev/null 2>&1; then
    log "creating dummy uplink csdummy0"
    ip link add csdummy0 type dummy
    ip link set csdummy0 up
fi

# --- ssh ---------------------------------------------------------------------
mkdir -p /root/.ssh /run/sshd
chmod 700 /root/.ssh
[ -f /root/.ssh/lxc_e2e ] || ssh-keygen -q -t ed25519 -N '' -C lxc-e2e -f /root/.ssh/lxc_e2e
grep -qf /root/.ssh/lxc_e2e.pub /root/.ssh/authorized_keys 2>/dev/null \
    || cat /root/.ssh/lxc_e2e.pub >> /root/.ssh/authorized_keys
chmod 600 /root/.ssh/authorized_keys
if ! grep -q '^PermitRootLogin prohibit-password' /etc/ssh/sshd_config; then
    echo 'PermitRootLogin prohibit-password' >> /etc/ssh/sshd_config
fi
if in_container || ! command -v systemctl >/dev/null; then
    pgrep -x sshd >/dev/null || /usr/sbin/sshd
else
    systemctl restart ssh || systemctl restart sshd
fi
install -m 0600 /root/.ssh/lxc_e2e "$E2E_KEY_OUT"
ssh -i /root/.ssh/lxc_e2e -o BatchMode=yes -o StrictHostKeyChecking=accept-new root@127.0.0.1 true
log "ssh to root@127.0.0.1 works; private key at $E2E_KEY_OUT"

# --- image cache warm-up -------------------------------------------------------
if [ -n "${E2E_DIST:-}" ] && [ -n "${E2E_RELEASE:-}" ]; then
    log "warming image cache for $E2E_DIST/$E2E_RELEASE/${E2E_ARCH:-amd64}"
    lxc-create -n lxc-e2e-warmup -t download -- -d "$E2E_DIST" -r "$E2E_RELEASE" -a "${E2E_ARCH:-amd64}" >/dev/null
    lxc-destroy -n lxc-e2e-warmup >/dev/null
fi
log "LXC host ready"
