<!--
 Licensed to the Apache Software Foundation (ASF) under one
 or more contributor license agreements.  See the NOTICE file
 distributed with this work for additional information
 regarding copyright ownership.  The ASF licenses this file
 to you under the Apache License, Version 2.0 (the
 "License"); you may not use this file except in compliance
 with the License.  You may obtain a copy of the License at

   http://www.apache.org/licenses/LICENSE-2.0

 Unless required by applicable law or agreed to in writing,
 software distributed under the License is distributed on an
 "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY
 KIND, either express or implied.  See the License for the
 specific language governing permissions and limitations
 under the License.
 -->
# LXC Orchestrator extension for Apache CloudStack

An **Orchestrator** (hypervisor) extension that lets CloudStack deploy and
manage system containers with [LXC](https://linuxcontainers.org/lxc/) — the
classic `lxc-*` tools, not LXD/Incus. It is written in Rust and ships as a
single, dependency-free binary.

## Contents

1. [Architecture](#architecture)
2. [Requirements](#requirements)
3. [Building](#building)
4. [Installation and setup](#installation-and-setup)
5. [Configuration reference](#configuration-reference)
6. [Networking](#networking)
7. [Actions](#actions)
8. [Custom actions](#custom-actions)
9. [Security notes](#security-notes)
10. [Limitations](#limitations)
11. [Development](#development)
12. [Testing](#testing)

## Architecture

```
┌──────────────────────────────────────────────────────────────┐
│ CloudStack Management Server                                 │
│                                                              │
│  ExternalPathPayloadProvisioner                              │
│     │  lxc-extension <action> <payload.json> <timeout>       │
│     ▼                                                        │
│  /usr/share/cloudstack-management/extensions/<ext>/          │
│      lxc-extension            (this binary)                  │
└──────────────┬───────────────────────────────────────────────┘
               │ ssh (system OpenSSH client)   or  transport=local
               ▼
┌──────────────────────────────────────────────────────────────┐
│ LXC host (one CloudStack "host" per machine)                 │
│                                                              │
│  lxc-create / lxc-copy / lxc-start / lxc-stop / lxc-destroy  │
│  lxc-info / lxc-ls / lxc-snapshot / lxc-freeze               │
│                                                              │
│  container  i-2-10-VM  ── veth ──► cloudbr0 (VLAN filtering) │
│                          or ──► breth1-<vlan> (per VLAN)     │
└──────────────────────────────────────────────────────────────┘
```

* The binary runs on the **management server**. Each call reads the payload
  that CloudStack writes, runs one or more shell scripts on the LXC host over
  SSH, and prints one JSON object on stdout.
* The container name is the CloudStack internal instance name
  (`i-<account>-<id>-VM`).
* CPU, memory and NIC settings are written to a marked block in the
  container config (`# BEGIN cloudstack-lxc` … `# END cloudstack-lxc`). The
  block is rewritten on every start, so offering changes and host reboots
  are picked up.
* Nothing is kept on the management server. Every call is idempotent where
  CloudStack expects it to be (`stop`/`delete` of a missing container
  succeeds, `start` of a running one succeeds).

## Requirements

**LXC host**

* LXC 4.0 or later (`lxc-utils`), cgroup v2 by default (`cgroup_version=1`
  for legacy hosts).
* `iproute2` (`ip`), POSIX `sh`, `sed`, `mktemp`.
* For the `download` template: outbound HTTPS to the image server.
* SSH access for the configured user. A non-root user needs passwordless
  `sudo` for the `lxc-*` tools, `ip` and `sh`.

**Management server**

* OpenSSH client (`ssh`). `sshpass` only if you use password authentication.

## Building

```bash
cd lxc
cargo test
cargo build --release
# Fully static binary that runs on any x86_64 Linux management server:
rustup target add x86_64-unknown-linux-musl
cargo build --release --target x86_64-unknown-linux-musl
```

The binary is at `target/<target>/release/lxc-extension`.

## Installation and setup

The examples show the API calls (CloudMonkey `cmk` syntax). The same steps
work in the UI. `test/e2e/cloudstack-e2e.sh` runs exactly this sequence
against a real management server.

### 1. Install the binary and create the extension

```bash
cmk create extension name=lxc type=Orchestrator path=lxc-extension state=Enabled \
    details[0].bridge=cloudbr0 details[0].vlan_mode=filter
```

CloudStack resolves the entry point to
`/usr/share/cloudstack-management/extensions/lxc/lxc-extension`. Copy the
binary there on **every** management server:

```bash
install -D -o cloud -g cloud -m 0755 lxc-extension \
    /usr/share/cloudstack-management/extensions/lxc/lxc-extension
```

`listExtensions` reports `pathready: true` once every management server has
the binary.

### 2. Create a cluster and register the extension

```bash
cmk add cluster zoneid=<zone> podid=<pod> clustername=lxc-cluster \
    clustertype=CloudManaged hypervisor=External
cmk register extension extensionid=<extension> resourcetype=Cluster resourceid=<cluster> \
    details[0].stop_timeout=30
```

Details given here apply to all hosts in the cluster (see
[Configuration reference](#configuration-reference)).

### 3. Add LXC hosts

Each LXC machine is one CloudStack host. The `url`, `username` and
`password` parameters are required by the API but not used. The connection
settings go in `externaldetails`:

```bash
cmk add host zoneid=<zone> podid=<pod> clusterid=<cluster> hypervisor=External \
    url=http://10.0.0.5 username=External password=External \
    externaldetails[0].host=10.0.0.5 \
    externaldetails[0].username=cloudstack \
    externaldetails[0].sshkey=/var/lib/cloudstack/management/.ssh/id_lxc
```

See [SSH credentials](#ssh-credentials) for where a key can be stored.

### 4. Create a template

```bash
cmk register template name=alpine-3.24 displaytext="Alpine 3.24 (LXC)" zoneid=<zone> \
    hypervisor=External format=External url=http://lxc.invalid/alpine-3.24 \
    extensionid=<extension> ostypeid=<"Other Linux (64-bit)"> \
    externaldetails[0].dist=alpine externaldetails[0].release=3.24 externaldetails[0].arch=amd64
```

| External detail | example | |
|-----------------|---------|--|
| `dist`    | `ubuntu`, `debian`, `alpine` | required for the `download` template |
| `release` | `noble`, `bookworm`, `3.24`  | required for the `download` template |
| `arch`    | `amd64` (default), `arm64`   | |
| `variant` | `cloud`                      | optional |

Each template maps to one image from the LXC `download` template
(`lxc-create -t download -n x -- --list` lists them). The URL is a
placeholder and is never downloaded. Instead of an image, you can set
`clone_from` on the host, cluster or extension to clone a golden container
with `lxc-copy`.

### 5. Deploy

Deploy an instance from the template on an L2, shared or isolated network.
CloudStack picks an LXC host in the cluster. The container is created,
configured, started, and reported as `Running`.

### SSH credentials

`sshkey` can be a **path** to a private key on the management server(s) or
the **PEM key itself**. A path works at every level and keeps the key out of
the database, so it is the recommended option. An inline key is written to a
0600 temporary file for the duration of each call. CloudStack (checked on
4.23) limits where an inline key can be stored:

| Where | Inline PEM key | Key path |
|-------|----------------|----------|
| extension details (`createExtension`/`updateExtension`) | works (values up to 4096 chars) | works |
| cluster details (`registerExtension`) | **does not reach the extension**: `sshkey` and `password` are stored as hidden details, and hidden details are left out of the payload | works (use another level for the key) |
| host details (`addHost externaldetails`) | **rejected**: values are limited to 255 characters | works |

`password` (with `sshpass` on the management server) works at extension and
host level only, for the same reason. Do **not** list `sshkey` or `password`
in the extension's `reservedresourcedetails`. Reserved names are stored as
hidden details and are therefore never sent to the extension either.

## Configuration reference

Details are looked up in this order, most specific first:

1. **VM**: template, service offering and instance `externaldetails`
   (only the keys marked "VM" below; see [Security notes](#security-notes))
2. **host**: `addHost`/`updateHost` `externaldetails`
3. **cluster**: `registerExtension` details
4. **extension**: `createExtension`/`updateExtension` details

"host/…" in the table means host, cluster or extension.

| Key | Scope | Default | Description |
|-----|-------|---------|-------------|
| `transport` | host/… | `ssh` | `ssh` or `local` (management server is the LXC host). |
| `host` | host/… | — | Address of the LXC host (`url` is also accepted). Required for `ssh`. |
| `port` | host/… | `22` | SSH port. |
| `username` | host/… | `root` | SSH user. |
| `sshkey` | host/… | — | Private key path or inline PEM (see [SSH credentials](#ssh-credentials)). |
| `password` | host/… | — | SSH password (needs `sshpass`). Used only if no `sshkey` is set. |
| `ssh_strict_host_key_checking` | host/… | `accept-new` | Passed to `ssh -o StrictHostKeyChecking=`. |
| `sudo` | host/… | `true` if user ≠ root | Wrap commands in `sudo -n`. |
| `lxc_path` | host/… | `lxc-config lxc.lxcpath` | Container directory (`-P`). |
| `template` | host/… | `download` | LXC template for `lxc-create -t`. |
| `dist`, `release` | VM/host/ext | — | Image for the `download` template. Required when `template=download`. |
| `arch` | VM/host/ext | `amd64` | Image architecture. |
| `variant` | VM/host/ext | — | Image variant (e.g. `cloud`). |
| `template_options` | host/… | — | Extra arguments passed to the template after `--`. |
| `clone_from` | host/… | — | Clone this container with `lxc-copy` instead of `lxc-create`. |
| `clone_snapshot` | host/… | `false` | `lxc-copy -s` (overlay/btrfs/zfs/lvm snapshot clone). |
| `backingstore` | host/… | LXC default | `-B` value: `dir`, `btrfs`, `zfs`, `lvm`, `overlay`, … |
| `fssize` | host/… | — | `--fssize` for block-based backing stores, e.g. `10G`. |
| `bridge` | host/… | `cloudbr0` | Bridge for untagged NICs, and for all NICs in `filter` mode. |
| `vlan_mode` | host/… | `filter` | `filter`, `bridge` or `none`. See [Networking](#networking). |
| `guest_network_device` | host/… | `eth1` | Parent NIC for VLAN sub-interfaces (`bridge` mode). |
| `bridge_name_template` | host/… | `br{device}-{vlan}` | Bridge name in `bridge` mode (max 15 chars). |
| `static_ip` | host/… | `false` | Have LXC set the CloudStack-assigned IPv4/IPv6 and gateway on the NIC. |
| `cgroup_version` | host/… | `2` | `1` or `2`. |
| `limit_cpu` | host/… | `true` | Limit CPU time to the offering's vCPU count (`cpu.max`). |
| `stop_timeout` | host/… | `60` | Seconds `lxc-stop` waits for a clean shutdown before killing. |
| `lxc_config` | host/… | — | Extra raw LXC config lines, separated by `;` or newlines. |

Resource mapping:

| CloudStack | LXC (cgroup v2) |
|------------|-----------------|
| offering memory (`maxRam`) | `lxc.cgroup2.memory.max` |
| guaranteed memory (`minRam`, when overprovisioned) | `lxc.cgroup2.memory.low` |
| vCPUs | `lxc.cgroup2.cpu.max = <n*100000> 100000` |
| NIC MAC / MTU | `lxc.net.N.hwaddr` / `lxc.net.N.mtu` |

## Networking

Each CloudStack NIC becomes a `veth` interface (`eth0`, `eth1`, … ordered by
device id) with the MAC address CloudStack assigned. CloudStack (the VR, or
e.g. the Network-Namespace extension) provides DHCP, DNS and routing as
usual. Images whose init brings up `eth0` with DHCP work without changes.

`vlan_mode` sets how VLAN-isolated networks (`vlan://<id>`) are attached:

* **`filter`** (default): every NIC goes onto one VLAN-aware bridge
  (`bridge`), and LXC tags the host-side veth with `lxc.net.N.veth.vlan.id`.
  Enable VLAN filtering on the bridge once:
  `ip link set cloudbr0 type bridge vlan_filtering 1` and allow the VLANs
  on the uplink port (`bridge vlan add dev eth1 vid 100-4094`).
* **`bridge`**: one Linux bridge per VLAN, created on demand on top of a
  VLAN sub-interface. This is the layout the
  [Network-Namespace](../Network-Namespace/README.md) extension uses
  (`eth1.<vlan>` → `breth1-<vlan>`), so the two extensions can share a host
  or a fabric.
* **`none`**: ignore VLAN tags and put everything on `bridge` (flat lab
  setups).

Untagged networks (`vlan://untagged` or no broadcast URI) always use
`bridge`. VXLAN and other broadcast domain types are rejected with a clear
error.

## Actions

| CloudStack action | LXC operation |
|-------------------|---------------|
| `prepare` | Validates that an image source is configured. Prints nothing. |
| `create` | `lxc-create` (or `lxc-copy`) → write config → `lxc-start -d` → `lxc-wait RUNNING`. Destroys the container on any failure. |
| `start` | Recreate VLAN bridges if needed, rewrite config, `lxc-start`. Unfreezes a frozen container. |
| `stop` | `lxc-stop -t <stop_timeout>` (clean shutdown, then kill). Succeeds if already stopped or missing. |
| `reboot` | `lxc-stop -r`. Starts the container if it was stopped. |
| `delete` | `lxc-destroy -f -s` (including snapshots). Succeeds if missing. |
| `status` | `lxc-info -s` → `poweron` / `poweroff` / `unknown`. A missing container reports `poweroff`. |
| `statuses` | `lxc-ls -f -F NAME,STATE` for the whole host (used by the power-state sync). |
| `getconsole` | Not supported. LXC has no VNC console. Returns an error. |

Responses follow the same format as the in-tree extensions:
`{"status":"success","message":"…"}`, or `{"status":"error","error":"…"}`
with exit code 1.

## Custom actions

The binary implements the actions below. Register the ones you want with
`addCustomAction` (names are case-insensitive):

| Name | Parameters | Operation |
|------|------------|-----------|
| `ListSnapshots` | — | `lxc-snapshot -L -C` |
| `CreateSnapshot` | `snap_comment` (optional) | `lxc-snapshot` (LXC names it `snapN`) |
| `RestoreSnapshot` | `snap_name` | Stop if running, `lxc-snapshot -r`, start again |
| `DeleteSnapshot` | `snap_name` | `lxc-snapshot -d` |
| `Freeze` | — | `lxc-freeze` |
| `Unfreeze` | — | `lxc-unfreeze` |

Example:

```bash
cmk add customaction extensionid=<id> name=RestoreSnapshot resourcetype=VirtualMachine \
    enabled=true timeout=300 \
    parameters[0].name=snap_name parameters[0].type=STRING parameters[0].required=true
```

Custom actions are disabled by default, and their default timeout is 5
seconds. Snapshot operations on `dir` backed containers copy the whole
rootfs, so set `timeout` to a realistic value.

## Security notes

* **Template and instance details are untrusted.** Anyone who can register
  a template can set its External Details, and `deployVirtualMachine`
  accepts `externaldetails` from end users. Only `dist`, `release`, `arch`
  and `variant` are read from that scope, and they must match
  `[A-Za-z0-9_.-]`. Connection settings, `clone_from`, `lxc_config` and so
  on are read only from host, cluster and extension details, which only
  admins set.
* Every value passed to the LXC host is shell-quoted. Values written into
  the container config are validated (MACs, IPs and netmasks are parsed, and
  line breaks are rejected).
* The SSH password is passed to `sshpass` through the environment, not on
  the command line. Inline keys are written with mode 0600 and removed after
  the call.
* `lxc_config` is passed through as-is. It can weaken isolation (for example
  privileged containers or bind mounts), so set it with care.
* By default `lxc-create` produces **privileged** containers when run as
  root. For untrusted tenants, use unprivileged containers: configure
  `lxc.idmap` in the host's `/etc/lxc/default.conf` (or through
  `lxc_config`) and make sure subuid/subgid ranges exist.

## Limitations

* No console (`getconsole`), no volume or disk management, no live
  migration, and no instance scaling while the container is running (new
  limits apply on the next start).
* User data / cloud-init is not injected. Use an image `variant=cloud`
  together with a config drive or metadata service if needed.
* `static_ip` relies on LXC configuring the interface before the container's
  init runs. A network manager inside the container may override it.
* The extension does not remove per-VLAN bridges when the last container
  using them is deleted (they may be shared with other workloads).

## Development

```bash
cargo test                  # unit + integration tests
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

Debug logs are written to `/var/log/cloudstack/extensions/lxc-extension.log`
on the management server. Override the path with `CLOUDSTACK_LXC_LOG=/path`,
or disable logging with `CLOUDSTACK_LXC_LOG=none`. Nothing is written to
stderr, because CloudStack merges it into the JSON response. To run the
binary by hand against a payload file: `lxc-extension status payload.json 60`.

## Testing

There are four layers. The first two need neither LXC nor root. The last two
use real LXC and a real CloudStack management server.

| Layer | Where | What it proves |
|-------|-------|----------------|
| Unit tests | `src/*.rs` | Payload parsing, settings precedence and validation, config rendering, output parsing, SSH/sudo command construction, and every action against a mock executor. |
| Integration tests | `tests/cli.rs` | The compiled binary, invoked as `<action> <payload> <timeout>`, against a stateful fake LXC host (`sh` stubs for `lxc-*`, `ip`, `ssh`, `sshpass`, `sudo`), including SSH quoting end to end. |
| Real LXC | `test/e2e/real-lxc.sh` | The binary against real LXC: cgroup v2 limits read back from the kernel, MAC address, VLAN tagging with real traffic, static IP, reboot, freeze, snapshot restore, the per-VLAN bridge mode, SSH to localhost, rollback. |
| CloudStack end to end | `test/e2e/cloudstack-e2e.sh` | A real management server (4.21+) runs the extension. Covers createExtension → cluster → host → template → deploy on a VLAN network, then verifies on the host: stop/start/reboot through the API, power-state sync after an out-of-band stop, all custom actions through `runCustomAction`, and expunge. |

CI runs the first two on every PR (`.github/workflows/lxc.yml`). It runs the
last two (`.github/workflows/lxc-e2e.yml`) on the runner VM, with the
`apache/cloudstack-simulator` image as the management server. That image is
the full management server; only the zone's own hosts are simulated, and the
LXC host is real.

To run the real layers locally on any machine with Docker (also on macOS,
where the LXC host runs in a privileged container):

```bash
test/e2e/local.sh --lxc-only   # real LXC only, ~3 minutes
test/e2e/local.sh              # both layers (the simulator boots slowly under amd64 emulation)
```

To run them against your own environment, prepare an Ubuntu/Debian machine
as the LXC host and point the scripts at it:

```bash
sudo test/e2e/setup-lxc-host.sh                     # LXC, test bridge csbr0 + VLAN 2210, ssh key
sudo test/e2e/real-lxc.sh target/release/lxc-extension
BIN=... CS_API=http://mgmt:8096/client/api CS_CONTAINER= CS_EXT_BASE=/usr/share/cloudstack-management/extensions \
LXC_HOST=<lxc host as seen from the management server> LXC_KEY=/tmp/lxc-e2e-key LXC_EXEC="ssh root@<lxc host>" \
    test/e2e/cloudstack-e2e.sh
```

`cloudstack-e2e.sh` needs the unauthenticated integration API
(`integration.api.port`) and an existing zone with a pod. It only creates
and removes resources named `lxc-e2e-*`, and removes leftovers from earlier
runs. The test VLAN (`E2E_VLAN`, default 2210) must be outside the zone's
dynamic VLAN range.
