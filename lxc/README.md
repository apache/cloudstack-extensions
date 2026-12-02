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

The examples use CloudMonkey (`cmk`). The same steps work in the UI.

### 1. Create the extension

```bash
cmk create extension name=lxc type=Orchestrator path=lxc-extension \
    details[0].key=bridge details[0].value=cloudbr0
```

CloudStack resolves the entry point to
`/usr/share/cloudstack-management/extensions/lxc/lxc-extension`. Copy the
binary there on **every** management server:

```bash
install -o cloud -g cloud -m 0755 lxc-extension \
    /usr/share/cloudstack-management/extensions/lxc/lxc-extension
```

### 2. Create a cluster and register the extension

Create a cluster with hypervisor `External` and extension `lxc`, or
register the extension on an existing External cluster:

```bash
cmk add cluster zoneid=<zone> podid=<pod> clustername=lxc-cluster \
    clustertype=CloudManaged hypervisor=External extensionid=<extension-id>
```

### 3. Add LXC hosts

Each LXC machine is one CloudStack host. Put the connection details on the
host:

```bash
cmk add host zoneid=<zone> podid=<pod> clusterid=<cluster> hypervisor=External \
    url=http://10.0.0.5 username=root password=unused \
    details[0].key=host     details[0].value=10.0.0.5 \
    details[1].key=username details[1].value=cloudstack \
    details[2].key=sshkey   details[2].value=/var/lib/cloudstack/management/.ssh/id_lxc
```

`sshkey` can be a path on the management server or the PEM key itself. An
inline key is written to a 0600 temporary file for the duration of the call.

### 4. Create a template

Register a template with hypervisor `External`, extension `lxc`, a dummy
URL, and these **External Details**:

| key       | example    |
|-----------|------------|
| `dist`    | `ubuntu`   |
| `release` | `noble`    |
| `arch`    | `amd64`    |
| `variant` | `cloud` (optional) |

Each template maps to one image from the LXC `download` template
(`lxc-create -t download -- --list` lists the available images).
Alternatively, set `clone_from` on the host or extension to clone a golden
container with `lxc-copy`.

### 5. Deploy

Deploy an instance from the template. CloudStack picks an LXC host in the
cluster. The container is created, configured, started, and reported as
`Running`.

## Configuration reference

Details are looked up in this order: **template/instance** →
**host** → **extension**. Template/instance details can only set the keys
marked "VM" below (see [Security notes](#security-notes)).

| Key | Scope | Default | Description |
|-----|-------|---------|-------------|
| `transport` | host/ext | `ssh` | `ssh` or `local` (management server is the LXC host). |
| `host` | host/ext | — | Address of the LXC host (`url` is also accepted). Required for `ssh`. |
| `port` | host/ext | `22` | SSH port. |
| `username` | host/ext | `root` | SSH user. |
| `sshkey` | host/ext | — | Private key path or inline PEM. |
| `password` | host/ext | — | SSH password (needs `sshpass`). Used only if no `sshkey` is set. |
| `ssh_strict_host_key_checking` | host/ext | `accept-new` | Passed to `ssh -o StrictHostKeyChecking=`. |
| `sudo` | host/ext | `true` if user ≠ root | Wrap commands in `sudo -n`. |
| `lxc_path` | host/ext | `lxc-config lxc.lxcpath` | Container directory (`-P`). |
| `template` | host/ext | `download` | LXC template for `lxc-create -t`. |
| `dist`, `release` | VM/host/ext | — | Image for the `download` template. Required when `template=download`. |
| `arch` | VM/host/ext | `amd64` | Image architecture. |
| `variant` | VM/host/ext | — | Image variant (e.g. `cloud`). |
| `template_options` | host/ext | — | Extra arguments passed to the template after `--`. |
| `clone_from` | host/ext | — | Clone this container with `lxc-copy` instead of `lxc-create`. |
| `clone_snapshot` | host/ext | `false` | `lxc-copy -s` (overlay/btrfs/zfs/lvm snapshot clone). |
| `backingstore` | host/ext | LXC default | `-B` value: `dir`, `btrfs`, `zfs`, `lvm`, `overlay`, … |
| `fssize` | host/ext | — | `--fssize` for block-based backing stores, e.g. `10G`. |
| `bridge` | host/ext | `cloudbr0` | Bridge for untagged NICs, and for all NICs in `filter` mode. |
| `vlan_mode` | host/ext | `filter` | `filter`, `bridge` or `none`. See [Networking](#networking). |
| `guest_network_device` | host/ext | `eth1` | Parent NIC for VLAN sub-interfaces (`bridge` mode). |
| `bridge_name_template` | host/ext | `br{device}-{vlan}` | Bridge name in `bridge` mode (max 15 chars). |
| `static_ip` | host/ext | `false` | Have LXC set the CloudStack-assigned IPv4/IPv6 and gateway on the NIC. |
| `cgroup_version` | host/ext | `2` | `1` or `2`. |
| `limit_cpu` | host/ext | `true` | Limit CPU time to the offering's vCPU count (`cpu.max`). |
| `stop_timeout` | host/ext | `60` | Seconds `lxc-stop` waits for a clean shutdown before killing. |
| `lxc_config` | host/ext | — | Extra raw LXC config lines, separated by `;` or newlines. |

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
  a template can set its External Details. Only `dist`, `release`, `arch`
  and `variant` are read from that scope, and they must match
  `[A-Za-z0-9_.-]`. Connection settings, `clone_from`, `lxc_config` and so
  on are read only from host and extension details, which only admins set.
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

Tests come in two layers:

* **Unit tests** (`src/*.rs`) cover payload parsing, settings precedence
  and validation, config rendering, output parsing, and SSH/sudo command
  construction. They also test every action against a mock executor that
  records the scripts it would run.
* **Integration tests** (`tests/cli.rs`) run the compiled binary exactly as
  the management server does (`<action> <payload> <timeout>`) against a fake
  LXC host. The fake host is a set of `sh` stubs for `lxc-*`, `ip`, `ssh`,
  `sshpass` and `sudo` placed first on `PATH`, and it keeps container state
  on disk. They cover the full lifecycle, rollback, idempotency, VLAN modes,
  snapshots, freeze, the timeout deadline, malicious input, and the SSH
  transport. The fake `ssh` runs the remote command locally, so the quoting
  is tested end to end.

Neither layer needs LXC or root. CI (`.github/workflows/lxc.yml`) runs
fmt, clippy, the tests and a release build on every PR that touches `lxc/`.

Debug logs are written to `/var/log/cloudstack/extensions/lxc-extension.log`.
Override the path with `CLOUDSTACK_LXC_LOG=/path`, or disable logging with
`CLOUDSTACK_LXC_LOG=none`. Nothing is written to stderr, because CloudStack
merges it into the JSON response.

You can run the binary by hand against a payload file:

```bash
lxc-extension status payload.json 60
```

To try it without a remote host, put `{"externaldetails": {"extension":
{"transport": "local"}}}` in the payload and run it on an LXC machine.
