// Licensed to the Apache Software Foundation (ASF) under one
// or more contributor license agreements.  See the NOTICE file
// distributed with this work for additional information
// regarding copyright ownership.  The ASF licenses this file
// to you under the Apache License, Version 2.0 (the
// "License"); you may not use this file except in compliance
// with the License.  You may obtain a copy of the License at
//
//   http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing,
// software distributed under the License is distributed on an
// "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY
// KIND, either express or implied.  See the License for the
// specific language governing permissions and limitations
// under the License.

//! Integration tests: run the real `lxc-extension` binary exactly as the
//! management server does (`<action> <payload-file> <timeout>`), against a
//! fake LXC host made of small `sh` stubs placed first on `PATH`.
//!
//! The stubs keep per-container state on disk (`<root>/lxc/<name>/state`,
//! `config`, `snaps/`), so sequences of actions behave like a real host.
//! Fake `ssh`, `sshpass` and `sudo` execute the "remote" command locally,
//! which exercises the full quoting path of the SSH transport.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_lxc-extension");
const NAME: &str = "i-2-10-VM";

/// The fake LXC host. `__ROOT__` is replaced with the test directory.
const STUB: &str = r#"#!/bin/sh
R='__ROOT__'
tool=$(basename "$0")
echo "$tool $*" >> "$R/calls.log"
if [ -f "$R/fail.$tool" ]; then cat "$R/fail.$tool" >&2; exit 1; fi
if [ -f "$R/slow.$tool" ]; then sleep 30; fi
n=""; N=""; snap_r=""; snap_d=""; comment=""; nm=""; prev=""
for a in "$@"; do
  case "$prev" in
    -n) n=$a ;; -N) N=$a ;; -r) snap_r=$a ;; -d) snap_d=$a ;; -c) comment=$a ;; name|dev) nm=$a ;;
  esac
  prev=$a
done
D="$R/lxc/$n"
missing() { echo "$n doesn't exist" >&2; exit 1; }
case "$tool" in
  lxc-config) echo "$R/lxc" ;;
  lxc-info) [ -f "$D/state" ] || missing; echo "State:          $(cat "$D/state")" | sed 's/^State: *//' ;;
  lxc-create)
    mkdir -p "$D"; echo STOPPED > "$D/state"
    printf 'lxc.include = /usr/share/lxc/config/common.conf\nlxc.net.0.type = veth\nlxc.net.0.link = lxcbr0\nlxc.net.0.flags = up\nlxc.uts.name = %s\n' "$n" > "$D/config" ;;
  lxc-copy)
    [ -f "$D/state" ] || missing
    mkdir -p "$R/lxc/$N"; echo STOPPED > "$R/lxc/$N/state"
    sed "s/^lxc.uts.name = .*/lxc.uts.name = $N/" "$D/config" > "$R/lxc/$N/config" ;;
  lxc-start) [ -f "$D/state" ] || missing; echo RUNNING > "$D/state" ;;
  lxc-wait) [ "$(cat "$D/state")" = RUNNING ] ;;
  lxc-stop)
    [ "$(cat "$D/state" 2>/dev/null)" = RUNNING ] || { echo "$n is not running" >&2; exit 2; }
    case " $* " in *" -r "*) echo reboot >> "$D/reboots" ;; *) echo STOPPED > "$D/state" ;; esac ;;
  lxc-freeze) echo FROZEN > "$D/state" ;;
  lxc-unfreeze) echo RUNNING > "$D/state" ;;
  lxc-destroy) [ -d "$D" ] || missing; rm -rf "$D" ;;
  lxc-ls)
    echo "NAME       STATE"
    for d in "$R"/lxc/*/; do [ -f "$d/state" ] && echo "$(basename "$d")  $(cat "$d/state")"; done; true ;;
  lxc-snapshot)
    mkdir -p "$D/snaps"
    case " $* " in
      *" -L "*)
        found=0
        for f in "$D"/snaps/*; do
          [ -f "$f" ] || continue; found=1
          echo "$(basename "$f") ($D/snaps) 2026:01:02 03:04:05"
          [ -s "$f" ] && sed 's/^/    /' "$f"
        done
        [ $found = 1 ] || echo "No snapshots" ;;
      *)
        if [ -n "$snap_r" ]; then
          [ -f "$D/snaps/$snap_r" ] || { echo "snapshot $snap_r not found" >&2; exit 1; }
          [ "$(cat "$D/state")" = STOPPED ] || { echo "container must be stopped" >&2; exit 1; }
          echo "$snap_r" > "$D/restored"
        elif [ -n "$snap_d" ]; then
          [ -f "$D/snaps/$snap_d" ] || { echo "snapshot $snap_d not found" >&2; exit 1; }
          rm "$D/snaps/$snap_d"
        else
          i=0; while [ -f "$D/snaps/snap$i" ]; do i=$((i+1)); done
          if [ -n "$comment" ]; then cp "$comment" "$D/snaps/snap$i"; else : > "$D/snaps/snap$i"; fi
        fi ;;
    esac ;;
  ip)
    mkdir -p "$R/links"
    case "$1 $2" in
      "link show") [ -f "$R/links/$nm" ] ;;
      "link add") touch "$R/links/$nm" ;;
      "link set") : ;;
    esac ;;
  ssh)
    for a in "$@"; do last=$a; done
    exec sh -c "$last" ;;
  sshpass)
    echo "SSHPASS=$SSHPASS" >> "$R/sshpass.env"
    shift; exec "$@" ;;
  sudo)
    shift; exec "$@" ;;
esac
"#;

const TOOLS: &[&str] = &[
    "lxc-config",
    "lxc-info",
    "lxc-create",
    "lxc-copy",
    "lxc-start",
    "lxc-wait",
    "lxc-stop",
    "lxc-freeze",
    "lxc-unfreeze",
    "lxc-destroy",
    "lxc-ls",
    "lxc-snapshot",
    "ip",
    "ssh",
    "sshpass",
    "sudo",
];

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct Host {
    root: PathBuf,
}

struct Run {
    code: i32,
    stdout: String,
    json: Value,
}

impl Host {
    fn new() -> Host {
        let root = std::env::temp_dir().join(format!(
            "cs-lxc-it-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::create_dir_all(root.join("lxc")).unwrap();
        let stub = root.join("bin/stub");
        fs::write(&stub, STUB.replace("__ROOT__", root.to_str().unwrap())).unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        for t in TOOLS {
            std::os::unix::fs::symlink(&stub, root.join("bin").join(t)).unwrap();
        }
        Host { root }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    fn container(&self, name: &str) -> PathBuf {
        self.root.join("lxc").join(name)
    }

    fn state(&self, name: &str) -> Option<String> {
        fs::read_to_string(self.container(name).join("state"))
            .ok()
            .map(|s| s.trim().to_string())
    }

    fn config(&self, name: &str) -> String {
        fs::read_to_string(self.container(name).join("config")).unwrap()
    }

    fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.path("calls.log"))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }

    fn clear_calls(&self) {
        let _ = fs::remove_file(self.path("calls.log"));
    }

    fn fail(&self, tool: &str, msg: &str) {
        fs::write(self.path(&format!("fail.{tool}")), msg).unwrap();
    }

    fn unfail(&self, tool: &str) {
        let _ = fs::remove_file(self.path(&format!("fail.{tool}")));
    }

    /// Pre-create a container as if `lxc-create` had run earlier.
    fn seed(&self, name: &str, state: &str) {
        let d = self.container(name);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("state"), state).unwrap();
        fs::write(d.join("config"), format!("lxc.uts.name = {name}\n")).unwrap();
    }

    fn run_raw(&self, args: &[&str]) -> Run {
        let path = format!(
            "{}:{}",
            self.root.join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let out = Command::new(BIN)
            .args(args)
            .env("PATH", path)
            .env("CLOUDSTACK_LXC_LOG", "none")
            .output()
            .unwrap();
        assert!(
            out.stderr.is_empty(),
            "nothing may be written to stderr: {:?}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let json = if stdout.trim().is_empty() {
            Value::Null
        } else {
            serde_json::from_str(stdout.trim())
                .unwrap_or_else(|e| panic!("stdout is not JSON ({e}): {stdout:?}"))
        };
        Run {
            code: out.status.code().unwrap_or(-1),
            stdout,
            json,
        }
    }

    fn run_with_timeout(&self, action: &str, payload: &Value, timeout: &str) -> Run {
        let file = self.path(&format!(
            "payload-{}.json",
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        fs::write(&file, payload.to_string()).unwrap();
        self.run_raw(&[action, file.to_str().unwrap(), timeout])
    }

    fn run(&self, action: &str, payload: &Value) -> Run {
        self.run_with_timeout(action, payload, "60")
    }

    fn ok(&self, action: &str, payload: &Value) -> Value {
        let r = self.run(action, payload);
        assert_eq!(r.code, 0, "{action} failed: {}", r.stdout);
        assert!(
            r.json.is_null() || r.json["status"] == "success",
            "{action}: {}",
            r.stdout
        );
        r.json
    }

    fn err(&self, action: &str, payload: &Value) -> String {
        let r = self.run(action, payload);
        assert_eq!(r.code, 1, "{action} unexpectedly succeeded: {}", r.stdout);
        assert_eq!(r.json["status"], "error");
        r.json["error"].as_str().unwrap().to_string()
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// A payload shaped like the one `ExternalPathPayloadProvisioner` writes.
fn payload(extension: Value, host: Value, vm_details: Value) -> Value {
    json!({
        "externaldetails": {"extension": extension, "host": host, "virtualmachine": vm_details},
        "virtualmachineid": "6b8b1a6a-0000-4000-8000-000000000000",
        "virtualmachinename": NAME,
        "cloudstack.vm.details": {
            "id": 10, "name": NAME, "uuid": "6b8b1a6a-0000-4000-8000-000000000000",
            "type": "User", "cpus": 2, "speed": 1000,
            "minRam": 536870912u64, "maxRam": 1073741824u64,
            "arch": "x86_64", "enableHA": false, "limitCpuUse": false,
            "details": {"External:dist": "ubuntu", "deployvm": "true"},
            "nics": [
                {"deviceId": 0, "mac": "02:00:4c:5e:00:01", "ip": "10.1.1.10", "netmask": "255.255.255.0",
                 "gateway": "10.1.1.1", "broadcastType": "Vlan", "broadcastUri": "vlan://1910",
                 "isolationUri": "vlan://1910", "type": "Guest", "defaultNic": true, "mtu": 1500,
                 "dns1": "10.1.1.1", "networkId": 209, "uuid": "0b5d0b1c-0000-4000-8000-000000000000"},
                {"deviceId": 1, "mac": "02:00:4c:5e:00:02", "broadcastUri": "vlan://untagged",
                 "type": "Guest", "defaultNic": false}
            ]
        }
    })
}

fn local(extra: Value) -> Value {
    let mut ext = json!({"transport": "local"});
    ext.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    payload(
        ext,
        json!({}),
        json!({"dist": "ubuntu", "release": "noble"}),
    )
}

fn count(haystack: &str, needle: &str) -> usize {
    haystack.matches(needle).count()
}

// ---------------------------------------------------------------------------
// lifecycle
// ---------------------------------------------------------------------------

#[test]
fn full_lifecycle() {
    let h = Host::new();
    let p = local(json!({}));

    // prepare prints nothing (the output is merged into the VirtualMachineTO)
    let r = h.run("prepare", &p);
    assert_eq!(r.code, 0);
    assert!(r.stdout.is_empty());

    assert_eq!(h.ok("status", &p)["power_state"], "poweroff");

    assert_eq!(h.ok("create", &p)["message"], "Instance created");
    assert_eq!(h.state(NAME).as_deref(), Some("RUNNING"));
    assert!(h.calls().contains(&format!(
        "lxc-create -n {NAME} -t download -- -d ubuntu -r noble -a amd64"
    )));

    let cfg = h.config(NAME);
    assert_eq!(count(&cfg, "# BEGIN cloudstack-lxc"), 1);
    assert!(
        !cfg.contains("lxcbr0"),
        "template network config removed:\n{cfg}"
    );
    assert!(
        cfg.contains("lxc.include = /usr/share/lxc/config/common.conf"),
        "other config kept"
    );
    assert!(cfg.contains(&format!("lxc.uts.name = {NAME}")));
    assert!(cfg.contains("lxc.cgroup2.memory.max = 1073741824"));
    assert!(cfg.contains("lxc.cgroup2.memory.low = 536870912"));
    assert!(cfg.contains("lxc.cgroup2.cpu.max = 200000 100000"));
    assert!(cfg.contains("lxc.net.0.hwaddr = 02:00:4c:5e:00:01"));
    assert!(cfg.contains("lxc.net.0.veth.vlan.id = 1910"));
    assert!(cfg.contains("lxc.net.0.mtu = 1500"));
    assert!(cfg.contains("lxc.net.1.hwaddr = 02:00:4c:5e:00:02"));
    assert!(cfg.contains("lxc.net.1.link = cloudbr0"));
    assert!(!cfg.contains("ipv4.address"));

    assert_eq!(h.ok("status", &p)["power_state"], "poweron");
    assert_eq!(h.ok("statuses", &p)["power_state"][NAME], "poweron");

    h.ok("stop", &p);
    assert_eq!(h.state(NAME).as_deref(), Some("STOPPED"));
    assert_eq!(h.ok("status", &p)["power_state"], "poweroff");
    h.ok("stop", &p); // idempotent

    h.ok("start", &p);
    assert_eq!(h.state(NAME).as_deref(), Some("RUNNING"));
    assert_eq!(
        count(&h.config(NAME), "# BEGIN cloudstack-lxc"),
        1,
        "block replaced, not appended"
    );
    h.ok("start", &p); // idempotent

    h.ok("reboot", &p);
    assert!(h.container(NAME).join("reboots").exists());

    h.ok("delete", &p);
    assert!(!h.container(NAME).exists());
    h.ok("delete", &p); // idempotent
    assert_eq!(h.ok("status", &p)["power_state"], "poweroff");
}

#[test]
fn config_changes_are_applied_on_next_start() {
    let h = Host::new();
    let mut p = local(json!({}));
    h.ok("create", &p);
    h.ok("stop", &p);
    p["cloudstack.vm.details"]["cpus"] = json!(4);
    p["cloudstack.vm.details"]["maxRam"] = json!(2147483648u64);
    h.ok("start", &p);
    let cfg = h.config(NAME);
    assert!(cfg.contains("lxc.cgroup2.cpu.max = 400000 100000"));
    assert!(cfg.contains("lxc.cgroup2.memory.max = 2147483648"));
    assert!(!cfg.contains("200000 100000"));
}

#[test]
fn statuses_reports_every_container() {
    let h = Host::new();
    h.seed("i-2-10-VM", "RUNNING");
    h.seed("i-2-11-VM", "STOPPED");
    h.seed("i-3-12-VM", "FROZEN");
    let v = h.ok("statuses", &local(json!({})));
    assert_eq!(
        v["power_state"],
        json!({"i-2-10-VM": "poweron", "i-2-11-VM": "poweroff", "i-3-12-VM": "poweron"})
    );
}

#[test]
fn statuses_on_empty_host() {
    let h = Host::new();
    assert_eq!(
        h.ok("statuses", &local(json!({})))["power_state"],
        json!({})
    );
}

#[test]
fn custom_lxc_path_is_used_everywhere() {
    let h = Host::new();
    let lxc_path = h.path("lxc");
    let p = local(json!({"lxc_path": lxc_path.to_str().unwrap()}));
    h.ok("create", &p);
    let calls = h.calls();
    assert!(
        calls
            .iter()
            .filter(|c| c.starts_with("lxc-"))
            .all(|c| c.contains(" -P ")),
        "{calls:?}"
    );
    assert!(!calls.iter().any(|c| c.starts_with("lxc-config")));
}

// ---------------------------------------------------------------------------
// failures and rollback
// ---------------------------------------------------------------------------

#[test]
fn create_rolls_back_when_start_fails() {
    let h = Host::new();
    h.fail("lxc-start", "cgroup setup failed");
    let e = h.err("create", &local(json!({})));
    assert!(e.contains("cgroup setup failed"), "{e}");
    assert!(
        !h.container(NAME).exists(),
        "partially created container destroyed"
    );
}

#[test]
fn create_reports_template_failure() {
    let h = Host::new();
    h.fail("lxc-create", "ERROR: Couldn't find a matching image");
    let e = h.err("create", &local(json!({})));
    assert!(e.contains("Couldn't find a matching image"), "{e}");
}

#[test]
fn create_refuses_existing_container() {
    let h = Host::new();
    h.seed(NAME, "RUNNING");
    let e = h.err("create", &local(json!({})));
    assert!(e.contains("already exists"));
    assert_eq!(
        h.state(NAME).as_deref(),
        Some("RUNNING"),
        "existing container untouched"
    );
}

#[test]
fn unsupported_network_rolls_back() {
    let h = Host::new();
    let mut p = local(json!({}));
    p["cloudstack.vm.details"]["nics"][0]["broadcastUri"] = json!("vxlan://5000");
    let e = h.err("create", &p);
    assert!(e.contains("vxlan"));
    assert!(!h.container(NAME).exists());
}

#[test]
fn prepare_requires_an_image() {
    let h = Host::new();
    let p = payload(json!({"transport": "local"}), json!({}), json!({}));
    let e = h.err("prepare", &p);
    assert!(e.contains("dist"));
    assert!(h.calls().is_empty(), "fails before touching the host");
    assert!(h.err("create", &p).contains("dist"));
}

#[test]
fn start_and_reboot_of_missing_container_fail() {
    let h = Host::new();
    let p = local(json!({}));
    assert!(h.err("start", &p).contains("does not exist"));
    assert!(h.err("reboot", &p).contains("does not exist"));
}

#[test]
fn host_errors_are_reported() {
    let h = Host::new();
    h.fail("lxc-info", "Failed to load config: Permission denied");
    let e = h.err("status", &local(json!({})));
    assert!(e.contains("Permission denied"));
    h.unfail("lxc-info");
    h.fail("lxc-ls", "boom");
    assert!(h.err("statuses", &local(json!({}))).contains("boom"));
}

#[test]
fn timeout_is_reported_before_cloudstack_kills_us() {
    let h = Host::new();
    fs::write(h.path("slow.lxc-info"), "").unwrap();
    let start = Instant::now();
    // timeout 6s → deadline 3s, floored at 5s
    let r = h.run_with_timeout("status", &local(json!({})), "6");
    assert_eq!(r.code, 1);
    assert!(
        r.json["error"].as_str().unwrap().contains("timed out"),
        "{}",
        r.stdout
    );
    let took = start.elapsed();
    assert!(
        took >= Duration::from_secs(4) && took < Duration::from_secs(8),
        "{took:?}"
    );
}

// ---------------------------------------------------------------------------
// CLI contract
// ---------------------------------------------------------------------------

#[test]
fn usage_and_input_errors_are_json() {
    let h = Host::new();
    for args in [vec![], vec!["status"]] {
        let r = h.run_raw(&args);
        assert_eq!(r.code, 1);
        assert!(r.json["error"].as_str().unwrap().contains("usage"));
    }
    let r = h.run_raw(&["status", "/nonexistent/payload.json", "60"]);
    assert_eq!(r.code, 1);
    assert!(r.json["error"]
        .as_str()
        .unwrap()
        .contains("cannot read payload"));

    let bad = h.path("bad.json");
    fs::write(&bad, "{not json").unwrap();
    let r = h.run_raw(&["status", bad.to_str().unwrap(), "60"]);
    assert_eq!(r.code, 1);
    assert!(r.json["error"].as_str().unwrap().contains("invalid JSON"));
}

#[test]
fn timeout_argument_is_optional() {
    let h = Host::new();
    let file = h.path("p.json");
    fs::write(&file, local(json!({})).to_string()).unwrap();
    assert_eq!(h.run_raw(&["status", file.to_str().unwrap()]).code, 0);
    assert_eq!(
        h.run_raw(&["status", file.to_str().unwrap(), "garbage"])
            .code,
        0
    );
}

#[test]
fn unsupported_actions() {
    let h = Host::new();
    let p = local(json!({}));
    assert!(h.err("getconsole", &p).contains("not supported"));
    assert!(h.err("migrate", &p).contains("unsupported action"));
}

#[test]
fn ignores_unknown_payload_fields() {
    let h = Host::new();
    let mut p = local(json!({}));
    p["caller"] = json!({"roletype": "Admin"});
    p["externaldetails"]["action"] = json!({"foo": "bar"});
    p["cloudstack.vm.details"]["somethingNew"] = json!({"nested": [1, 2, 3]});
    h.ok("status", &p);
}

// ---------------------------------------------------------------------------
// security
// ---------------------------------------------------------------------------

#[test]
fn hostile_instance_name_is_rejected_before_any_command() {
    let h = Host::new();
    let mut p = local(json!({}));
    p["cloudstack.vm.details"]["name"] = json!("x; touch /tmp/pwned");
    assert!(h.err("status", &p).contains("invalid instance name"));
    assert!(h.calls().is_empty());
}

#[test]
fn hostile_template_details_are_rejected_or_ignored() {
    let h = Host::new();
    // shell metacharacters in an allowed key → rejected
    let p = payload(
        json!({"transport": "local"}),
        json!({}),
        json!({"dist": "ubuntu$(id)", "release": "noble"}),
    );
    assert!(h.err("create", &p).contains("invalid dist"));
    assert!(h.calls().is_empty());

    // keys that are not allowed at VM scope → ignored
    let p = payload(
        json!({"transport": "local"}),
        json!({}),
        json!({
            "dist": "ubuntu", "release": "noble",
            "transport": "ssh", "host": "attacker.example",
            "lxc_config": "lxc.mount.entry = / host none bind,create=dir 0 0",
            "clone_from": "other-tenant-vm"
        }),
    );
    h.ok("create", &p);
    let cfg = h.config(NAME);
    assert!(!cfg.contains("lxc.mount.entry"));
    assert!(!h.calls().iter().any(|c| c.starts_with("lxc-copy")));
}

#[test]
fn hostile_mac_is_rejected() {
    let h = Host::new();
    let mut p = local(json!({}));
    p["cloudstack.vm.details"]["nics"][0]["mac"] =
        json!("02:00:00:00:00:01\nlxc.mount.entry = / x");
    assert!(h.err("create", &p).contains("invalid MAC"));
    assert!(!h.container(NAME).exists());
}

// ---------------------------------------------------------------------------
// options
// ---------------------------------------------------------------------------

#[test]
fn clone_from_golden_container() {
    let h = Host::new();
    h.seed("golden", "STOPPED");
    h.ok("create", &local(json!({"clone_from": "golden"})));
    assert!(h.calls().contains(&format!("lxc-copy -n golden -N {NAME}")));
    assert_eq!(h.state(NAME).as_deref(), Some("RUNNING"));
    assert_eq!(h.state("golden").as_deref(), Some("STOPPED"));
    assert!(h.config(NAME).contains(&format!("lxc.uts.name = {NAME}")));
}

#[test]
fn clone_from_missing_source_fails() {
    let h = Host::new();
    let e = h.err("create", &local(json!({"clone_from": "nope"})));
    assert!(e.contains("doesn't exist"), "{e}");
}

#[test]
fn bridge_vlan_mode_creates_bridges_once() {
    let h = Host::new();
    let p = local(json!({"vlan_mode": "bridge", "guest_network_device": "bond0"}));
    h.ok("create", &p);
    assert!(h.path("links/bond0.1910").exists());
    assert!(h.path("links/brbond0-1910").exists());
    let cfg = h.config(NAME);
    assert!(cfg.contains("lxc.net.0.link = brbond0-1910"));
    assert!(
        cfg.contains("lxc.net.1.link = cloudbr0"),
        "untagged NIC on default bridge"
    );
    assert!(!cfg.contains("veth.vlan.id"));
    let adds = |h: &Host| {
        h.calls()
            .iter()
            .filter(|c| c.starts_with("ip link add"))
            .count()
    };
    assert_eq!(adds(&h), 2);

    h.ok("stop", &p);
    h.clear_calls();
    h.ok("start", &p);
    assert_eq!(adds(&h), 0, "existing bridges are reused");
    assert!(h
        .calls()
        .iter()
        .any(|c| c.starts_with("ip link set dev bond0.1910 master brbond0-1910")));
}

#[test]
fn none_vlan_mode_ignores_tags() {
    let h = Host::new();
    h.ok(
        "create",
        &local(json!({"vlan_mode": "none", "bridge": "br-lab"})),
    );
    let cfg = h.config(NAME);
    assert!(cfg.contains("lxc.net.0.link = br-lab"));
    assert!(!cfg.contains("vlan"));
}

#[test]
fn static_ip_and_cgroup_v1() {
    let h = Host::new();
    h.ok(
        "create",
        &local(json!({"static_ip": "true", "cgroup_version": "1", "limit_cpu": "false"})),
    );
    let cfg = h.config(NAME);
    assert!(cfg.contains("lxc.net.0.ipv4.address = 10.1.1.10/24"));
    assert!(cfg.contains("lxc.net.0.ipv4.gateway = 10.1.1.1"));
    assert!(!cfg.contains("lxc.net.1.ipv4"));
    assert!(cfg.contains("lxc.cgroup.memory.limit_in_bytes = 1073741824"));
    assert!(cfg.contains("lxc.cgroup.memory.soft_limit_in_bytes = 536870912"));
    assert!(!cfg.contains("cgroup2"));
    assert!(!cfg.contains("cfs_quota_us"));
}

#[test]
fn extra_lxc_config_from_extension() {
    let h = Host::new();
    h.ok(
        "create",
        &local(json!({"lxc_config": "lxc.start.auto = 1; lxc.apparmor.profile = generated"})),
    );
    let cfg = h.config(NAME);
    assert!(
        cfg.contains("lxc.start.auto = 1\nlxc.apparmor.profile = generated\n# END cloudstack-lxc")
    );
}

#[test]
fn host_details_override_extension_details() {
    let h = Host::new();
    let p = payload(
        json!({"transport": "local", "bridge": "from-extension", "release": "jammy"}),
        json!({"bridge": "from-host"}),
        json!({"dist": "ubuntu", "release": "noble"}),
    );
    h.ok("create", &p);
    assert!(h.config(NAME).contains("lxc.net.1.link = from-host"));
    assert!(
        h.calls().iter().any(|c| c.contains("-r noble")),
        "template detail wins for the image"
    );
}

// ---------------------------------------------------------------------------
// custom actions
// ---------------------------------------------------------------------------

#[test]
fn snapshot_lifecycle() {
    let h = Host::new();
    let p = local(json!({}));
    h.ok("create", &p);

    assert_eq!(h.ok("ListSnapshots", &p)["message"], json!([]));

    h.ok("CreateSnapshot", &p);
    let mut with_comment = p.clone();
    with_comment["parameters"] = json!({"snap_comment": "before upgrade; it's $(fine)"});
    h.ok("CreateSnapshot", &with_comment);

    let list = h.ok("ListSnapshots", &p);
    assert_eq!(list["printmessage"], "true");
    let snaps = list["message"].as_array().unwrap();
    assert_eq!(snaps.len(), 2);
    assert_eq!(snaps[0]["name"], "snap0");
    assert_eq!(snaps[1]["name"], "snap1");
    assert_eq!(snaps[1]["description"], "before upgrade; it's $(fine)");
    assert_eq!(snaps[1]["snaptime"], "2026:01:02 03:04:05");

    // restore while running: stop, restore, start again
    let mut restore = p.clone();
    restore["parameters"] = json!({"snap_name": "snap1"});
    h.ok("RestoreSnapshot", &restore);
    assert_eq!(
        fs::read_to_string(h.container(NAME).join("restored"))
            .unwrap()
            .trim(),
        "snap1"
    );
    assert_eq!(h.state(NAME).as_deref(), Some("RUNNING"));

    // restore while stopped stays stopped
    h.ok("stop", &p);
    h.ok("RestoreSnapshot", &restore);
    assert_eq!(h.state(NAME).as_deref(), Some("STOPPED"));

    let mut del = p.clone();
    del["parameters"] = json!({"snap_name": "snap0"});
    h.ok("DeleteSnapshot", &del);
    assert_eq!(
        h.ok("ListSnapshots", &p)["message"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(h.err("DeleteSnapshot", &del).contains("not found"));
}

#[test]
fn snapshot_parameter_validation() {
    let h = Host::new();
    let mut p = local(json!({}));
    h.ok("create", &p);
    assert!(h.err("RestoreSnapshot", &p).contains("snap_name"));
    p["parameters"] = json!({"snap_name": "../../etc"});
    assert!(h
        .err("DeleteSnapshot", &p)
        .contains("invalid snapshot name"));
    p["parameters"] = json!({"snap_name": ""});
    assert!(h.err("DeleteSnapshot", &p).contains("snap_name"));
}

#[test]
fn freeze_and_unfreeze() {
    let h = Host::new();
    let p = local(json!({}));
    h.ok("create", &p);
    h.ok("Freeze", &p);
    assert_eq!(h.state(NAME).as_deref(), Some("FROZEN"));
    assert_eq!(h.ok("status", &p)["power_state"], "poweron");
    h.ok("start", &p); // start of a frozen container unfreezes it
    assert_eq!(h.state(NAME).as_deref(), Some("RUNNING"));
    h.ok("freeze", &p);
    h.ok("stop", &p); // stop of a frozen container unfreezes first
    assert_eq!(h.state(NAME).as_deref(), Some("STOPPED"));
    h.ok("start", &p);
    h.ok("Freeze", &p);
    h.ok("Unfreeze", &p);
    assert_eq!(h.state(NAME).as_deref(), Some("RUNNING"));
}

// ---------------------------------------------------------------------------
// transports
// ---------------------------------------------------------------------------

#[test]
fn ssh_transport_round_trips_quoting() {
    let h = Host::new();
    let p = payload(
        json!({}),
        json!({"host": "lxc1.example", "port": "2222", "username": "root", "sshkey": "/etc/cloudstack/lxc_key"}),
        json!({"dist": "ubuntu", "release": "noble"}),
    );
    h.ok("create", &p);
    let calls = h.calls();
    let ssh: Vec<_> = calls.iter().filter(|c| c.starts_with("ssh ")).collect();
    assert!(!ssh.is_empty());
    for c in &ssh {
        assert!(c.contains("-o BatchMode=yes"));
        assert!(c.contains("-p 2222 -l root"));
        assert!(c.contains("-i /etc/cloudstack/lxc_key"));
        assert!(c.contains(" lxc1.example sh -c "));
    }
    assert!(
        !calls.iter().any(|c| c.starts_with("sudo")),
        "root needs no sudo"
    );
    // the remote side saw exactly the commands the local transport would run
    assert!(calls.contains(&format!(
        "lxc-create -n {NAME} -t download -- -d ubuntu -r noble -a amd64"
    )));
    assert_eq!(h.state(NAME).as_deref(), Some("RUNNING"));
    assert_eq!(count(&h.config(NAME), "# BEGIN cloudstack-lxc"), 1);

    // snapshot comment with quotes survives the double shell parsing
    let mut snap = p.clone();
    snap["parameters"] = json!({"snap_comment": r#"a 'quoted' "comment" $(x) `y`"#});
    h.ok("CreateSnapshot", &snap);
    let list = h.ok("ListSnapshots", &p);
    assert_eq!(
        list["message"][0]["description"],
        r#"a 'quoted' "comment" $(x) `y`"#
    );
}

#[test]
fn ssh_with_non_root_user_uses_sudo() {
    let h = Host::new();
    let p = payload(
        json!({}),
        json!({"host": "lxc1.example", "username": "cloud"}),
        json!({"dist": "ubuntu", "release": "noble"}),
    );
    h.ok("create", &p);
    let calls = h.calls();
    assert!(calls.iter().any(|c| c.starts_with("sudo -n sh -c")));
    assert!(calls
        .iter()
        .any(|c| c.starts_with("ssh ") && c.contains("-l cloud")));
}

#[test]
fn ssh_password_is_not_on_the_command_line() {
    let h = Host::new();
    let p = payload(
        json!({}),
        json!({"host": "lxc1.example", "password": "hunter2"}),
        json!({"dist": "ubuntu", "release": "noble"}),
    );
    h.ok("status", &p);
    let calls = h.calls();
    assert!(calls.iter().any(|c| c.starts_with("sshpass -e ssh")));
    assert!(!calls.iter().any(|c| c.contains("hunter2")), "{calls:?}");
    assert!(!calls.iter().any(|c| c.contains("BatchMode")));
    assert_eq!(
        fs::read_to_string(h.path("sshpass.env")).unwrap().trim(),
        "SSHPASS=hunter2"
    );
}

#[test]
fn ssh_inline_key_is_cleaned_up() {
    let h = Host::new();
    let p = payload(
        json!({}),
        json!({"host": "lxc1.example",
               "sshkey": "-----BEGIN OPENSSH PRIVATE KEY-----\nAAAA\n-----END OPENSSH PRIVATE KEY-----"}),
        json!({"dist": "ubuntu", "release": "noble"}),
    );
    h.ok("status", &p);
    let ssh = h
        .calls()
        .into_iter()
        .find(|c| c.starts_with("ssh "))
        .unwrap();
    let key = ssh
        .split(" -i ")
        .nth(1)
        .unwrap()
        .split(' ')
        .next()
        .unwrap()
        .to_string();
    assert!(key.contains("cs-lxc-key-"), "{ssh}");
    assert!(
        !Path::new(&key).exists(),
        "temporary key removed after the call"
    );
}

#[test]
fn ssh_connection_failure() {
    let h = Host::new();
    // make the fake ssh behave like a refused connection (exit 255)
    let ssh = h.path("bin/ssh");
    fs::remove_file(&ssh).unwrap();
    fs::write(
        &ssh,
        "#!/bin/sh\necho 'ssh: connect to host x port 22: Connection refused' >&2\nexit 255\n",
    )
    .unwrap();
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();
    let p = payload(json!({}), json!({"host": "x"}), json!({}));
    let e = h.err("status", &p);
    assert!(e.contains("SSH connection to the LXC host failed"), "{e}");
    assert!(e.contains("Connection refused"));
}

#[test]
fn ssh_requires_host() {
    let h = Host::new();
    let e = h.err("status", &payload(json!({}), json!({}), json!({})));
    assert!(e.contains("'host'"));
}
