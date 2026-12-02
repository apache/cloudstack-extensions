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

//! Mapping of CloudStack extension actions onto the classic LXC tools
//! (`lxc-create`, `lxc-start`, `lxc-stop`, `lxc-destroy`, `lxc-info`,
//! `lxc-ls`, `lxc-snapshot`, ...).

use std::collections::BTreeSet;
use std::net::{Ipv4Addr, Ipv6Addr};

use serde_json::{json, Value};

use crate::bail;
use crate::config::{CgroupVersion, Settings, VlanMode};
use crate::error::{Error, Result};
use crate::exec::Executor;
use crate::payload::{Nic, Payload, Segment, VirtualMachine};
use crate::shell::{join, quote, validate_config_value, validate_ident};

const BEGIN_MARK: &str = "# BEGIN cloudstack-lxc";
const END_MARK: &str = "# END cloudstack-lxc";
const IFNAMSIZ: usize = 15;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Running,
    Stopped,
    Frozen,
    Other(String),
}

impl State {
    fn parse(s: &str) -> State {
        let s = s.trim();
        let s = s.strip_prefix("State:").unwrap_or(s).trim();
        match s.to_ascii_uppercase().as_str() {
            "RUNNING" => State::Running,
            "STOPPED" => State::Stopped,
            "FROZEN" => State::Frozen,
            other => State::Other(other.to_string()),
        }
    }

    /// CloudStack power state string (`poweron` / `poweroff` / `unknown`).
    pub fn power_state(&self) -> &'static str {
        match self {
            State::Running | State::Frozen => "poweron",
            State::Stopped => "poweroff",
            State::Other(_) => "unknown",
        }
    }
}

fn success(message: &str) -> Value {
    json!({"status": "success", "message": message})
}

pub struct Lxc<'a> {
    s: &'a Settings,
    x: &'a dyn Executor,
}

impl<'a> Lxc<'a> {
    pub fn new(s: &'a Settings, x: &'a dyn Executor) -> Self {
        Lxc { s, x }
    }

    /// Run an action. `Ok(None)` means: print nothing.
    pub fn dispatch(&self, action: &str, p: &Payload) -> Result<Option<Value>> {
        match action.to_ascii_lowercase().as_str() {
            "prepare" => self.prepare().map(|_| None),
            "create" => self.create(p).map(Some),
            "start" => self.start(p).map(Some),
            "stop" => self.stop(p).map(Some),
            "reboot" => self.reboot(p).map(Some),
            "delete" => self.delete(p).map(Some),
            "status" => self.status(p).map(Some),
            "statuses" => self.statuses().map(Some),
            "getconsole" => bail!("console access is not supported for LXC containers"),
            "listsnapshots" => self.list_snapshots(p).map(Some),
            "createsnapshot" => self.create_snapshot(p).map(Some),
            "restoresnapshot" => self.restore_snapshot(p).map(Some),
            "deletesnapshot" => self.delete_snapshot(p).map(Some),
            "freeze" => self.freeze(p, true).map(Some),
            "unfreeze" => self.freeze(p, false).map(Some),
            _ => bail!("unsupported action '{action}'"),
        }
    }

    // ------------------------------------------------------------------
    // helpers
    // ------------------------------------------------------------------

    /// `<tool> [-P lxcpath] args...`, shell quoted.
    fn tool(&self, tool: &str, args: &[&str]) -> String {
        let mut w: Vec<&str> = vec![tool];
        if let Some(p) = &self.s.lxc_path {
            w.extend(["-P", p.as_str()]);
        }
        w.extend_from_slice(args);
        join(&w)
    }

    fn checked(&self, script: &str, what: &str) -> Result<String> {
        let o = self.x.run(script)?;
        if !o.success() {
            let msg = o.message();
            if msg.is_empty() {
                bail!(
                    "{what} failed with exit code {} and no output",
                    o.code.map_or("?".into(), |c| c.to_string())
                );
            }
            bail!("{what} failed: {msg}");
        }
        Ok(o.stdout)
    }

    fn name<'p>(&self, p: &'p Payload) -> Result<&'p str> {
        let Some(n) = p.vm_name() else {
            bail!("payload does not contain the instance name");
        };
        validate_ident("instance name", n)?;
        Ok(n)
    }

    fn vm<'p>(&self, p: &'p Payload) -> Result<&'p VirtualMachine> {
        p.vm.as_ref()
            .ok_or_else(|| Error("payload does not contain 'cloudstack.vm.details'".into()))
    }

    /// Current state, or `None` if the container does not exist.
    pub fn state(&self, name: &str) -> Result<Option<State>> {
        let o = self
            .x
            .run(&self.tool("lxc-info", &["-n", name, "-s", "-H"]))?;
        if o.success() {
            return Ok(Some(State::parse(&o.stdout)));
        }
        let msg = o.message();
        if msg.contains("doesn't exist") || msg.contains("does not exist") {
            return Ok(None);
        }
        bail!("lxc-info failed: {msg}")
    }

    fn destroy(&self, name: &str) -> Result<()> {
        self.checked(
            &self.tool("lxc-destroy", &["-n", name, "-f", "-s"]),
            "lxc-destroy",
        )?;
        Ok(())
    }

    fn do_start(&self, name: &str) -> Result<()> {
        let script = format!(
            "{} && {}",
            self.tool("lxc-start", &["-n", name, "-d"]),
            self.tool("lxc-wait", &["-n", name, "-s", "RUNNING", "-t", "30"])
        );
        self.checked(&script, "lxc-start")?;
        Ok(())
    }

    /// Create per-VLAN bridges (vlan_mode=bridge) and rewrite the managed
    /// block of the container config. Runs on create and on every start, so
    /// offering changes and host reboots are picked up.
    fn apply(&self, name: &str, vm: &VirtualMachine) -> Result<()> {
        if let Some(script) = bridge_script(self.s, &vm.nics)? {
            self.checked(&script, "bridge setup")?;
        }
        let lines = render_config(self.s, vm)?;
        self.checked(
            &config_script(self.s, name, &lines),
            "writing container config",
        )?;
        Ok(())
    }

    // ------------------------------------------------------------------
    // lifecycle
    // ------------------------------------------------------------------

    fn prepare(&self) -> Result<()> {
        if self.s.clone_from.is_none()
            && self.s.template == "download"
            && (self.s.dist.is_none() || self.s.release.is_none())
        {
            bail!("details 'dist' and 'release' are required for the 'download' template (or set 'clone_from')");
        }
        Ok(())
    }

    fn create(&self, p: &Payload) -> Result<Value> {
        let name = self.name(p)?;
        let vm = self.vm(p)?;
        self.prepare()?;
        if self.state(name)?.is_some() {
            bail!("container {name} already exists on the LXC host");
        }

        let script = if let Some(src) = &self.s.clone_from {
            let mut a = vec!["-n", src.as_str(), "-N", name];
            if self.s.clone_snapshot {
                a.push("-s");
            }
            if let Some(bs) = &self.s.backingstore {
                a.extend(["-B", bs.as_str()]);
            }
            self.tool("lxc-copy", &a)
        } else {
            let mut a = vec!["-n", name, "-t", self.s.template.as_str()];
            if let Some(bs) = &self.s.backingstore {
                a.extend(["-B", bs.as_str()]);
            }
            if let Some(sz) = &self.s.fssize {
                a.extend(["--fssize", sz.as_str()]);
            }
            a.push("--");
            if self.s.template == "download" {
                a.extend(["-d", self.s.dist.as_deref().unwrap_or_default()]);
                a.extend(["-r", self.s.release.as_deref().unwrap_or_default()]);
                a.extend(["-a", self.s.arch.as_str()]);
                if let Some(v) = &self.s.variant {
                    a.extend(["--variant", v.as_str()]);
                }
            }
            a.extend(self.s.template_options.iter().map(String::as_str));
            self.tool("lxc-create", &a)
        };

        if let Err(e) = self.checked(&script, "container creation") {
            let _ = self.destroy(name);
            return Err(e);
        }
        if let Err(e) = self.apply(name, vm).and_then(|_| self.do_start(name)) {
            let _ = self.destroy(name);
            return Err(e);
        }
        Ok(success("Instance created"))
    }

    fn start(&self, p: &Payload) -> Result<Value> {
        let name = self.name(p)?;
        match self.state(name)? {
            None => bail!("container {name} does not exist on the LXC host"),
            Some(State::Running) => return Ok(success("Instance already running")),
            Some(State::Frozen) => {
                self.checked(&self.tool("lxc-unfreeze", &["-n", name]), "lxc-unfreeze")?;
                return Ok(success("Instance started"));
            }
            Some(_) => {}
        }
        self.apply(name, self.vm(p)?)?;
        self.do_start(name)?;
        Ok(success("Instance started"))
    }

    fn stop(&self, p: &Payload) -> Result<Value> {
        let name = self.name(p)?;
        match self.state(name)? {
            None | Some(State::Stopped) => return Ok(success("Instance stopped")),
            Some(State::Frozen) => {
                self.checked(&self.tool("lxc-unfreeze", &["-n", name]), "lxc-unfreeze")?;
            }
            Some(_) => {}
        }
        let t = self.s.stop_timeout.to_string();
        self.checked(&self.tool("lxc-stop", &["-n", name, "-t", &t]), "lxc-stop")?;
        Ok(success("Instance stopped"))
    }

    fn reboot(&self, p: &Payload) -> Result<Value> {
        let name = self.name(p)?;
        match self.state(name)? {
            None => bail!("container {name} does not exist on the LXC host"),
            Some(State::Running) => {
                self.checked(&self.tool("lxc-stop", &["-n", name, "-r"]), "lxc-stop -r")?;
            }
            Some(_) => {
                self.apply(name, self.vm(p)?)?;
                self.do_start(name)?;
            }
        }
        Ok(success("Instance rebooted"))
    }

    fn delete(&self, p: &Payload) -> Result<Value> {
        let name = self.name(p)?;
        if self.state(name)?.is_some() {
            self.destroy(name)?;
        }
        Ok(success("Instance deleted"))
    }

    fn status(&self, p: &Payload) -> Result<Value> {
        let name = self.name(p)?;
        let ps = self
            .state(name)?
            .map(|s| s.power_state())
            .unwrap_or("poweroff");
        Ok(json!({"status": "success", "power_state": ps}))
    }

    fn statuses(&self) -> Result<Value> {
        let out = self.checked(&self.tool("lxc-ls", &["-f", "-F", "NAME,STATE"]), "lxc-ls")?;
        let mut map = serde_json::Map::new();
        for (name, state) in parse_ls(&out) {
            map.insert(name, Value::String(state.power_state().into()));
        }
        Ok(json!({"status": "success", "power_state": map}))
    }

    fn freeze(&self, p: &Payload, freeze: bool) -> Result<Value> {
        let name = self.name(p)?;
        let tool = if freeze { "lxc-freeze" } else { "lxc-unfreeze" };
        self.checked(&self.tool(tool, &["-n", name]), tool)?;
        Ok(success(if freeze {
            "Instance frozen"
        } else {
            "Instance unfrozen"
        }))
    }

    // ------------------------------------------------------------------
    // snapshots (custom actions)
    // ------------------------------------------------------------------

    fn snap_name(&self, p: &Payload) -> Result<String> {
        let Some(s) = p.parameter("snap_name") else {
            bail!("missing parameter 'snap_name'");
        };
        validate_ident("snapshot name", &s)?;
        Ok(s)
    }

    fn list_snapshots(&self, p: &Payload) -> Result<Value> {
        let name = self.name(p)?;
        let out = self.checked(
            &self.tool("lxc-snapshot", &["-n", name, "-L", "-C"]),
            "lxc-snapshot -L",
        )?;
        Ok(json!({"status": "success", "printmessage": "true", "message": parse_snapshots(&out)}))
    }

    fn create_snapshot(&self, p: &Payload) -> Result<Value> {
        let name = self.name(p)?;
        let script = match p.parameter("snap_comment") {
            None => self.tool("lxc-snapshot", &["-n", name]),
            Some(c) => format!(
                "f=$(mktemp) || exit 1; printf '%s\\n' {} > \"$f\"; {} -c \"$f\"; rc=$?; rm -f \"$f\"; exit $rc",
                quote(&c),
                self.tool("lxc-snapshot", &["-n", name])
            ),
        };
        self.checked(&script, "lxc-snapshot")?;
        Ok(success("Instance Snapshot created"))
    }

    fn restore_snapshot(&self, p: &Payload) -> Result<Value> {
        let name = self.name(p)?;
        let snap = self.snap_name(p)?;
        let was_running = matches!(self.state(name)?, Some(State::Running | State::Frozen));
        if was_running {
            self.stop(p)?;
        }
        self.checked(
            &self.tool("lxc-snapshot", &["-n", name, "-r", &snap]),
            "lxc-snapshot -r",
        )?;
        if was_running {
            self.do_start(name)?;
        }
        Ok(success("Instance Snapshot restored"))
    }

    fn delete_snapshot(&self, p: &Payload) -> Result<Value> {
        let name = self.name(p)?;
        let snap = self.snap_name(p)?;
        self.checked(
            &self.tool("lxc-snapshot", &["-n", name, "-d", &snap]),
            "lxc-snapshot -d",
        )?;
        Ok(success("Instance Snapshot deleted"))
    }
}

// ----------------------------------------------------------------------
// pure helpers (unit tested)
// ----------------------------------------------------------------------

/// Parse `lxc-ls -f -F NAME,STATE`.
pub fn parse_ls(out: &str) -> Vec<(String, State)> {
    out.lines()
        .skip(1) // header
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            Some((it.next()?.to_string(), State::parse(it.next()?)))
        })
        .collect()
}

/// Parse `lxc-snapshot -L -C`. Real LXC (5.x) prints the comment lines
/// unindented right after the snapshot they belong to:
/// ```text
/// snap0 (/var/lib/lxc/c1/snaps) 2026:01:02 10:20:30
/// first comment line
/// second comment line
/// snap1 (/var/lib/lxc/c1/snaps) 2026:01:03 11:00:00
/// ```
/// A line is a snapshot header only if it has exactly that shape; anything
/// else is comment text of the preceding snapshot.
pub fn parse_snapshots(out: &str) -> Vec<Value> {
    let mut snaps: Vec<serde_json::Map<String, Value>> = Vec::new();
    for line in out.lines() {
        if let Some((name, path, time)) = snapshot_header(line) {
            let mut m = serde_json::Map::new();
            m.insert("name".into(), name.into());
            m.insert("snaptime".into(), time.into());
            m.insert("path".into(), path.into());
            m.insert("description".into(), "".into());
            snaps.push(m);
        } else if let Some(last) = snaps.last_mut() {
            let text = line.trim();
            if text.is_empty() {
                continue;
            }
            let prev = last
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("");
            let joined = if prev.is_empty() {
                text.to_string()
            } else {
                format!("{prev}\n{text}")
            };
            last.insert("description".into(), Value::String(joined));
        }
    }
    snaps.into_iter().map(Value::Object).collect()
}

/// `snapN (/path/snaps) YYYY:MM:DD HH:MM:SS` -> (name, path, time)
fn snapshot_header(line: &str) -> Option<(&str, &str, String)> {
    let t: Vec<&str> = line.split_whitespace().collect();
    if t.len() != 4 || line.starts_with(char::is_whitespace) {
        return None;
    }
    let path = t[1].strip_prefix('(')?.strip_suffix(')')?;
    let is_ts = |s: &str, sep: char, parts: usize| {
        s.split(sep).count() == parts && s.chars().all(|c| c.is_ascii_digit() || c == sep)
    };
    if !path.ends_with("/snaps") || !is_ts(t[2], ':', 3) || !is_ts(t[3], ':', 3) {
        return None;
    }
    Some((t[0], path, format!("{} {}", t[2], t[3])))
}

fn bridge_name(s: &Settings, vlan: u16) -> Result<String> {
    let name = s
        .bridge_name_template
        .replace("{device}", &s.guest_device)
        .replace("{vlan}", &vlan.to_string());
    validate_ident("bridge name", &name)?;
    if name.len() > IFNAMSIZ {
        bail!("bridge name '{name}' exceeds {IFNAMSIZ} characters; adjust 'bridge_name_template'");
    }
    Ok(name)
}

/// (bridge to attach to, VLAN id for `lxc.net.N.veth.vlan.id`)
fn nic_link(s: &Settings, nic: &Nic) -> Result<(String, Option<u16>)> {
    match (s.vlan_mode, nic.segment()?) {
        (_, Segment::Untagged) | (VlanMode::None, _) => Ok((s.bridge.clone(), None)),
        (VlanMode::Filter, Segment::Vlan(v)) => Ok((s.bridge.clone(), Some(v))),
        (VlanMode::Bridge, Segment::Vlan(v)) => Ok((bridge_name(s, v)?, None)),
    }
}

/// Idempotently create `<dev>.<vlan>` + bridge for every VLAN in use.
fn bridge_script(s: &Settings, nics: &[Nic]) -> Result<Option<String>> {
    if s.vlan_mode != VlanMode::Bridge {
        return Ok(None);
    }
    let mut vlans = BTreeSet::new();
    for n in nics {
        if let Segment::Vlan(v) = n.segment()? {
            vlans.insert(v);
        }
    }
    if vlans.is_empty() {
        return Ok(None);
    }
    let mut script = String::from("set -e\n");
    for v in vlans {
        let br = quote(&bridge_name(s, v)?);
        let sub = format!("{}.{v}", s.guest_device);
        if sub.len() > IFNAMSIZ {
            bail!("VLAN interface name '{sub}' exceeds {IFNAMSIZ} characters");
        }
        let sub = quote(&sub);
        let dev = quote(&s.guest_device);
        script.push_str(&format!(
            "if ! ip link show dev {sub} >/dev/null 2>&1; then ip link add link {dev} name {sub} type vlan id {v} || ip link show dev {sub} >/dev/null; fi\n\
             if ! ip link show dev {br} >/dev/null 2>&1; then ip link add name {br} type bridge || ip link show dev {br} >/dev/null; fi\n\
             ip link set dev {sub} master {br}\n\
             ip link set dev {sub} up\n\
             ip link set dev {br} up\n"
        ));
    }
    Ok(Some(script))
}

fn netmask_prefix(mask: &str) -> Result<u32> {
    let m: Ipv4Addr = mask
        .parse()
        .map_err(|_| Error(format!("invalid netmask '{mask}'")))?;
    let bits = u32::from(m);
    let ones = bits.leading_ones();
    if bits.checked_shl(ones).unwrap_or(0) != 0 {
        bail!("non-contiguous netmask '{mask}'");
    }
    Ok(ones)
}

fn validate_mac(mac: &str) -> Result<()> {
    let ok = mac.len() == 17
        && mac.split(':').count() == 6
        && mac
            .split(':')
            .all(|o| o.len() == 2 && o.chars().all(|c| c.is_ascii_hexdigit()));
    if !ok {
        bail!("invalid MAC address '{mac}'");
    }
    Ok(())
}

/// The managed block of the container config.
pub fn render_config(s: &Settings, vm: &VirtualMachine) -> Result<Vec<String>> {
    let mut l = vec![
        BEGIN_MARK.to_string(),
        "# Managed by Apache CloudStack, rewritten on every start".into(),
    ];

    let max = vm
        .max_ram
        .filter(|&r| r > 0)
        .or(vm.min_ram)
        .filter(|&r| r > 0);
    let min = vm.min_ram.filter(|&r| r > 0);
    match s.cgroup {
        CgroupVersion::V2 => {
            if let Some(m) = max {
                l.push(format!("lxc.cgroup2.memory.max = {m}"));
            }
            if let (Some(lo), Some(m)) = (min, max) {
                if lo < m {
                    l.push(format!("lxc.cgroup2.memory.low = {lo}"));
                }
            }
        }
        CgroupVersion::V1 => {
            if let Some(m) = max {
                l.push(format!("lxc.cgroup.memory.limit_in_bytes = {m}"));
            }
            if let (Some(lo), Some(m)) = (min, max) {
                if lo < m {
                    l.push(format!("lxc.cgroup.memory.soft_limit_in_bytes = {lo}"));
                }
            }
        }
    }

    if let Some(cpus) = vm.cpus.filter(|&c| c > 0 && s.limit_cpu) {
        let period = 100_000u64;
        let quota = period * cpus as u64;
        match s.cgroup {
            CgroupVersion::V2 => l.push(format!("lxc.cgroup2.cpu.max = {quota} {period}")),
            CgroupVersion::V1 => {
                l.push(format!("lxc.cgroup.cpu.cfs_period_us = {period}"));
                l.push(format!("lxc.cgroup.cpu.cfs_quota_us = {quota}"));
            }
        }
    }

    let mut nics = vm.nics.clone();
    nics.sort_by_key(|n| n.device_id);
    if nics.is_empty() {
        l.push("lxc.net.0.type = empty".into());
    }
    for (i, nic) in nics.iter().enumerate() {
        let (link, vlan) = nic_link(s, nic)?;
        let k = format!("lxc.net.{i}");
        l.push(format!("{k}.type = veth"));
        l.push(format!("{k}.link = {link}"));
        l.push(format!("{k}.flags = up"));
        l.push(format!("{k}.name = eth{i}"));
        if let Some(mac) = nic.mac.as_deref().filter(|m| !m.is_empty()) {
            validate_mac(mac)?;
            l.push(format!("{k}.hwaddr = {}", mac.to_ascii_lowercase()));
        }
        if let Some(mtu) = nic.mtu.filter(|&m| m > 0) {
            l.push(format!("{k}.mtu = {mtu}"));
        }
        if let Some(v) = vlan {
            l.push(format!("{k}.veth.vlan.id = {v}"));
        }
        if s.static_ip {
            if let (Some(ip), Some(mask)) = (nic.ip.as_deref(), nic.netmask.as_deref()) {
                if !ip.is_empty() && !mask.is_empty() {
                    let ip: Ipv4Addr = ip
                        .parse()
                        .map_err(|_| Error(format!("invalid IPv4 address '{ip}'")))?;
                    l.push(format!("{k}.ipv4.address = {ip}/{}", netmask_prefix(mask)?));
                    if nic.default_nic {
                        if let Some(gw) = nic.gateway.as_deref().filter(|g| !g.is_empty()) {
                            let gw: Ipv4Addr = gw
                                .parse()
                                .map_err(|_| Error(format!("invalid gateway '{gw}'")))?;
                            l.push(format!("{k}.ipv4.gateway = {gw}"));
                        }
                    }
                }
            }
            if let Some(ip6) = nic.ip6address.as_deref().filter(|a| !a.is_empty()) {
                let ip6: Ipv6Addr = ip6
                    .parse()
                    .map_err(|_| Error(format!("invalid IPv6 address '{ip6}'")))?;
                let prefix = nic
                    .ip6cidr
                    .as_deref()
                    .and_then(|c| c.split_once('/'))
                    .and_then(|(_, p)| p.parse::<u8>().ok())
                    .filter(|&p| p <= 128)
                    .unwrap_or(64);
                l.push(format!("{k}.ipv6.address = {ip6}/{prefix}"));
                if nic.default_nic {
                    if let Some(gw) = nic.ip6gateway.as_deref().filter(|g| !g.is_empty()) {
                        let gw: Ipv6Addr = gw
                            .parse()
                            .map_err(|_| Error(format!("invalid IPv6 gateway '{gw}'")))?;
                        l.push(format!("{k}.ipv6.gateway = {gw}"));
                    }
                }
            }
        }
    }

    for extra in &s.extra_config {
        l.push(extra.clone());
    }
    l.push(END_MARK.to_string());

    for line in &l {
        validate_config_value("config line", line)?;
    }
    Ok(l)
}

/// Shell script that replaces the managed block (and any template supplied
/// `lxc.net.*` lines) in the container config.
pub fn config_script(s: &Settings, name: &str, lines: &[String]) -> String {
    let lxc_path = match &s.lxc_path {
        Some(p) => quote(p),
        None => "\"$(lxc-config lxc.lxcpath)\"".to_string(),
    };
    format!(
        "set -e\n\
         P={lxc_path}\n\
         C=\"$P\"/{name}/config\n\
         [ -f \"$C\" ] || {{ echo \"container config $C not found\" >&2; exit 1; }}\n\
         T=\"$C.cloudstack.tmp\"\n\
         sed -e '/^lxc\\.net\\./d' -e '/^{begin}$/,/^{end}$/d' \"$C\" > \"$T\"\n\
         printf '%s\\n' {lines} >> \"$T\"\n\
         cat \"$T\" > \"$C\"\n\
         rm -f \"$T\"\n",
        name = quote(name),
        begin = BEGIN_MARK,
        end = END_MARK,
        lines = join(lines),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::Output;
    use std::cell::RefCell;

    fn settings(extra: &str) -> Settings {
        let json = format!(
            r#"{{"externaldetails": {{"host": {{"host": "10.0.0.5" {extra}}},
                "virtualmachine": {{"dist": "debian", "release": "bookworm"}}}}}}"#
        );
        Settings::from_payload(&serde_json::from_str(&json).unwrap()).unwrap()
    }

    fn vm() -> VirtualMachine {
        VirtualMachine {
            name: Some("i-2-10-VM".into()),
            cpus: Some(2),
            min_ram: Some(512 * 1024 * 1024),
            max_ram: Some(1024 * 1024 * 1024),
            nics: vec![
                Nic {
                    device_id: 1,
                    mac: Some("02:00:4C:5E:00:02".into()),
                    broadcast_uri: Some("vlan://untagged".into()),
                    ..Default::default()
                },
                Nic {
                    device_id: 0,
                    mac: Some("02:00:4c:5e:00:01".into()),
                    ip: Some("10.1.1.10".into()),
                    netmask: Some("255.255.255.0".into()),
                    gateway: Some("10.1.1.1".into()),
                    broadcast_uri: Some("vlan://1910".into()),
                    default_nic: true,
                    mtu: Some(1450),
                    ..Default::default()
                },
            ],
        }
    }

    #[test]
    fn renders_config_filter_mode() {
        let l = render_config(&settings(r#", "static_ip": "true""#), &vm()).unwrap();
        let text = l.join("\n");
        assert!(text.contains("lxc.cgroup2.memory.max = 1073741824"));
        assert!(text.contains("lxc.cgroup2.memory.low = 536870912"));
        assert!(text.contains("lxc.cgroup2.cpu.max = 200000 100000"));
        // sorted by deviceId
        assert!(text.contains("lxc.net.0.hwaddr = 02:00:4c:5e:00:01"));
        assert!(text.contains("lxc.net.0.link = cloudbr0"));
        assert!(text.contains("lxc.net.0.veth.vlan.id = 1910"));
        assert!(text.contains("lxc.net.0.mtu = 1450"));
        assert!(text.contains("lxc.net.0.ipv4.address = 10.1.1.10/24"));
        assert!(text.contains("lxc.net.0.ipv4.gateway = 10.1.1.1"));
        assert!(text.contains("lxc.net.1.hwaddr = 02:00:4c:5e:00:02"));
        assert!(!text.contains("lxc.net.1.veth.vlan.id"));
        assert_eq!(l.first().unwrap(), BEGIN_MARK);
        assert_eq!(l.last().unwrap(), END_MARK);
    }

    #[test]
    fn renders_config_bridge_mode_and_v1() {
        let s = settings(r#", "vlan_mode": "bridge", "cgroup_version": "1""#);
        let text = render_config(&s, &vm()).unwrap().join("\n");
        assert!(text.contains("lxc.net.0.link = breth1-1910"));
        assert!(!text.contains("veth.vlan.id"));
        assert!(
            !text.contains("ipv4.address"),
            "static_ip defaults to false"
        );
        assert!(text.contains("lxc.cgroup.memory.limit_in_bytes = 1073741824"));
        assert!(text.contains("lxc.cgroup.cpu.cfs_quota_us = 200000"));
        let script = bridge_script(&s, &vm().nics).unwrap().unwrap();
        assert!(script.contains("ip link add link eth1 name eth1.1910 type vlan id 1910"));
        assert!(script.contains("ip link add name breth1-1910 type bridge"));
        assert!(bridge_script(&settings(""), &vm().nics).unwrap().is_none());
    }

    #[test]
    fn rejects_hostile_values() {
        let mut v = vm();
        v.nics[0].mac = Some("02:00:00:00:00:01\nlxc.mount.entry = / x".into());
        assert!(render_config(&settings(""), &v).is_err());
        let s = settings(
            r#", "vlan_mode": "bridge", "bridge_name_template": "averylongbridge-{vlan}""#,
        );
        assert!(render_config(&s, &vm()).is_err());
    }

    #[test]
    fn netmasks() {
        assert_eq!(netmask_prefix("255.255.255.0").unwrap(), 24);
        assert_eq!(netmask_prefix("255.255.255.255").unwrap(), 32);
        assert_eq!(netmask_prefix("0.0.0.0").unwrap(), 0);
        assert!(netmask_prefix("255.0.255.0").is_err());
    }

    #[test]
    fn config_script_is_quoted() {
        let s = settings("");
        let sc = config_script(&s, "i-2-10-VM", &["lxc.net.0.type = veth".into()]);
        assert!(sc.contains("C=\"$P\"/i-2-10-VM/config"));
        assert!(sc.contains("printf '%s\\n' 'lxc.net.0.type = veth' >> \"$T\""));
        assert!(!sc.contains("sed -i"), "must not rely on GNU sed -i");
        assert!(sc.contains("P=\"$(lxc-config lxc.lxcpath)\""));
    }

    #[test]
    fn parses_lxc_ls() {
        let out =
            "NAME       STATE   \ni-2-10-VM  RUNNING \ni-2-11-VM  STOPPED \nweird      FROZEN\n";
        let v = parse_ls(out);
        assert_eq!(v.len(), 3);
        assert_eq!(v[0], ("i-2-10-VM".into(), State::Running));
        assert_eq!(v[1].1.power_state(), "poweroff");
        assert_eq!(v[2].1.power_state(), "poweron");
        assert!(parse_ls("NAME STATE\n").is_empty());
    }

    #[test]
    fn parses_snapshots() {
        // verbatim shape of LXC 5.0 `lxc-snapshot -L -C`
        let out = "snap0 (/var/lib/lxc/c1/snaps) 2026:12:02 14:24:34\nfirst line\nsecond line\nsnap1 (/var/lib/lxc/c1/snaps) 2026:12:02 14:24:35\n";
        let v = parse_snapshots(out);
        assert_eq!(v.len(), 2);
        assert_eq!(v[0]["name"], "snap0");
        assert_eq!(v[0]["snaptime"], "2026:12:02 14:24:34");
        assert_eq!(v[0]["description"], "first line\nsecond line");
        assert_eq!(v[1]["path"], "/var/lib/lxc/c1/snaps");
        assert_eq!(v[1]["description"], "");
        assert!(parse_snapshots("").is_empty());
        assert!(parse_snapshots("No snapshots\n").is_empty());
        // comment text that merely looks similar is not a header
        let tricky = "snap0 (/x/snaps) 2026:01:01 00:00:00\nsnap9 (see notes) and more\n";
        let v = parse_snapshots(tricky);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0]["description"], "snap9 (see notes) and more");
    }

    /// Records scripts and answers based on the first matching substring.
    struct Mock {
        rules: Vec<(&'static str, Output)>,
        seen: RefCell<Vec<String>>,
    }

    impl Mock {
        fn new(rules: Vec<(&'static str, i32, &'static str, &'static str)>) -> Self {
            Mock {
                rules: rules
                    .into_iter()
                    .map(|(p, c, o, e)| {
                        (
                            p,
                            Output {
                                code: Some(c),
                                stdout: o.into(),
                                stderr: e.into(),
                            },
                        )
                    })
                    .collect(),
                seen: RefCell::new(vec![]),
            }
        }
    }

    impl Executor for Mock {
        fn run(&self, script: &str) -> Result<Output> {
            self.seen.borrow_mut().push(script.to_string());
            Ok(self
                .rules
                .iter()
                .find(|(p, _)| script.contains(p))
                .map(|(_, o)| o.clone())
                .unwrap_or(Output {
                    code: Some(0),
                    ..Default::default()
                }))
        }
    }

    fn payload() -> Payload {
        Payload {
            vm: Some(vm()),
            ..Default::default()
        }
    }

    #[test]
    fn create_flow() {
        let s = settings("");
        let m = Mock::new(vec![("lxc-info", 1, "", "i-2-10-VM doesn't exist")]);
        let out = Lxc::new(&s, &m)
            .dispatch("create", &payload())
            .unwrap()
            .unwrap();
        assert_eq!(out["status"], "success");
        let seen = m.seen.borrow();
        assert!(seen[0].starts_with("lxc-info -n i-2-10-VM -s -H"));
        assert_eq!(
            seen[1],
            "lxc-create -n i-2-10-VM -t download -- -d debian -r bookworm -a amd64"
        );
        assert!(seen[2].contains("lxc.net.0.veth.vlan.id = 1910"));
        assert!(seen[3].starts_with("lxc-start -n i-2-10-VM -d && lxc-wait"));
        assert_eq!(seen.len(), 4);
    }

    #[test]
    fn create_rolls_back_on_start_failure() {
        let s = settings("");
        let m = Mock::new(vec![
            ("lxc-info", 1, "", "i-2-10-VM doesn't exist"),
            ("lxc-start", 1, "", "boom"),
        ]);
        let err = Lxc::new(&s, &m).dispatch("create", &payload()).unwrap_err();
        assert!(err.0.contains("boom"));
        assert!(m
            .seen
            .borrow()
            .last()
            .unwrap()
            .starts_with("lxc-destroy -n i-2-10-VM -f -s"));
    }

    #[test]
    fn create_requires_image() {
        let json = r#"{"externaldetails": {"host": {"host": "h"}}}"#;
        let s = Settings::from_payload(&serde_json::from_str(json).unwrap()).unwrap();
        let m = Mock::new(vec![]);
        assert!(Lxc::new(&s, &m).dispatch("prepare", &payload()).is_err());
        assert!(m.seen.borrow().is_empty());
    }

    #[test]
    fn stop_and_delete_are_idempotent() {
        let s = settings("");
        let m = Mock::new(vec![("lxc-info", 1, "", "i-2-10-VM doesn't exist")]);
        let l = Lxc::new(&s, &m);
        assert_eq!(
            l.dispatch("stop", &payload()).unwrap().unwrap()["status"],
            "success"
        );
        assert_eq!(
            l.dispatch("delete", &payload()).unwrap().unwrap()["status"],
            "success"
        );
        assert_eq!(
            l.dispatch("status", &payload()).unwrap().unwrap()["power_state"],
            "poweroff"
        );
        assert!(m.seen.borrow().iter().all(|c| c.starts_with("lxc-info")));
    }

    #[test]
    fn stop_running_uses_timeout_and_lxc_path() {
        let s = settings(r#", "lxc_path": "/srv/lxc", "stop_timeout": "30""#);
        let m = Mock::new(vec![("lxc-info", 0, "RUNNING\n", "")]);
        Lxc::new(&s, &m).dispatch("stop", &payload()).unwrap();
        assert_eq!(
            m.seen.borrow()[1],
            "lxc-stop -P /srv/lxc -n i-2-10-VM -t 30"
        );
    }

    #[test]
    fn statuses_and_console() {
        let s = settings("");
        let m = Mock::new(vec![("lxc-ls", 0, "NAME STATE\ni-2-10-VM RUNNING\n", "")]);
        let l = Lxc::new(&s, &m);
        let v = l
            .dispatch("statuses", &Payload::default())
            .unwrap()
            .unwrap();
        assert_eq!(v["power_state"]["i-2-10-VM"], "poweron");
        assert!(l.dispatch("getconsole", &payload()).is_err());
        assert!(l.dispatch("bogus", &payload()).is_err());
    }

    fn param_payload(params: serde_json::Value) -> Payload {
        Payload {
            vm: Some(vm()),
            parameters: Some(params),
            ..Default::default()
        }
    }

    const MISSING: (&str, i32, &str, &str) = ("lxc-info", 1, "", "i-2-10-VM doesn't exist");

    #[test]
    fn create_with_clone_and_storage_options() {
        let s = settings(
            r#", "clone_from": "golden", "clone_snapshot": "true", "backingstore": "btrfs""#,
        );
        let m = Mock::new(vec![MISSING]);
        Lxc::new(&s, &m).dispatch("create", &payload()).unwrap();
        assert_eq!(
            m.seen.borrow()[1],
            "lxc-copy -n golden -N i-2-10-VM -s -B btrfs"
        );
    }

    #[test]
    fn create_with_custom_template_has_no_download_args() {
        let s = settings(
            r#", "template": "busybox", "backingstore": "lvm", "fssize": "10G", "template_options": "--foo bar""#,
        );
        let m = Mock::new(vec![MISSING]);
        Lxc::new(&s, &m).dispatch("create", &payload()).unwrap();
        assert_eq!(
            m.seen.borrow()[1],
            "lxc-create -n i-2-10-VM -t busybox -B lvm --fssize 10G -- --foo bar"
        );
    }

    #[test]
    fn create_with_variant() {
        let s = settings(r#", "variant": "cloud""#);
        let m = Mock::new(vec![MISSING]);
        Lxc::new(&s, &m).dispatch("create", &payload()).unwrap();
        assert!(m.seen.borrow()[1].ends_with("-a amd64 --variant cloud"));
    }

    #[test]
    fn create_fails_if_container_exists() {
        let s = settings("");
        let m = Mock::new(vec![("lxc-info", 0, "STOPPED", "")]);
        let e = Lxc::new(&s, &m).dispatch("create", &payload()).unwrap_err();
        assert!(e.0.contains("already exists"));
        assert_eq!(m.seen.borrow().len(), 1, "nothing destroyed or created");
    }

    #[test]
    fn create_rolls_back_on_lxc_create_failure() {
        let s = settings("");
        let m = Mock::new(vec![MISSING, ("lxc-create", 1, "", "no such image")]);
        let e = Lxc::new(&s, &m).dispatch("create", &payload()).unwrap_err();
        assert!(e.0.contains("no such image"));
        assert!(m.seen.borrow().last().unwrap().starts_with("lxc-destroy"));
    }

    #[test]
    fn create_in_bridge_mode_sets_up_bridges_first() {
        let s = settings(r#", "vlan_mode": "bridge""#);
        let m = Mock::new(vec![MISSING]);
        Lxc::new(&s, &m).dispatch("create", &payload()).unwrap();
        let seen = m.seen.borrow();
        assert!(seen[2].contains("ip link add name breth1-1910 type bridge"));
        assert!(seen[3].contains("lxc.net.0.link = breth1-1910"));
        assert!(seen[4].starts_with("lxc-start"));
    }

    #[test]
    fn renders_ipv6_empty_nics_and_extra_config() {
        let s = settings(
            r#", "static_ip": "true", "lxc_config": "lxc.apparmor.profile = generated; lxc.start.auto = 1""#,
        );
        let mut v = vm();
        v.nics = vec![Nic {
            ip6address: Some("fd00::10".into()),
            ip6cidr: Some("fd00::/56".into()),
            ip6gateway: Some("fd00::1".into()),
            default_nic: true,
            ..Default::default()
        }];
        let text = render_config(&s, &v).unwrap().join("\n");
        assert!(text.contains("lxc.net.0.ipv6.address = fd00::10/56"));
        assert!(text.contains("lxc.net.0.ipv6.gateway = fd00::1"));
        assert!(!text.contains("hwaddr"));
        let n = text.find("lxc.apparmor.profile = generated").unwrap();
        assert!(
            n < text.find(END_MARK).unwrap(),
            "extra config inside the managed block"
        );
        assert!(text.contains("lxc.start.auto = 1"));

        v.nics.clear();
        assert!(render_config(&s, &v)
            .unwrap()
            .contains(&"lxc.net.0.type = empty".to_string()));
    }

    #[test]
    fn renders_without_cpu_limit_and_with_min_ram_only() {
        let s = settings(r#", "limit_cpu": "false""#);
        let mut v = vm();
        v.max_ram = None;
        let text = render_config(&s, &v).unwrap().join("\n");
        assert!(!text.contains("cpu.max"));
        assert!(text.contains("lxc.cgroup2.memory.max = 536870912"));
        assert!(!text.contains("memory.low"));
    }

    #[test]
    fn rejects_invalid_addresses() {
        let s = settings(r#", "static_ip": "true""#);
        for (ip, mask, gw) in [
            ("10.1.1.300", "255.255.255.0", "10.1.1.1"),
            ("10.1.1.10", "255.0.255.0", "10.1.1.1"),
            ("10.1.1.10", "255.255.255.0", "gw; reboot"),
        ] {
            let mut v = vm();
            v.nics[1].ip = Some(ip.into());
            v.nics[1].netmask = Some(mask.into());
            v.nics[1].gateway = Some(gw.into());
            assert!(render_config(&s, &v).is_err(), "{ip} {mask} {gw}");
        }
    }

    #[test]
    fn unsupported_broadcast_type_fails_create_before_start() {
        let s = settings("");
        let mut p = payload();
        p.vm.as_mut().unwrap().nics[0].broadcast_uri = Some("vxlan://5000".into());
        let m = Mock::new(vec![MISSING]);
        let e = Lxc::new(&s, &m).dispatch("create", &p).unwrap_err();
        assert!(e.0.contains("vxlan"));
        assert!(!m.seen.borrow().iter().any(|c| c.starts_with("lxc-start")));
        assert!(m.seen.borrow().last().unwrap().starts_with("lxc-destroy"));
    }

    #[test]
    fn start_states() {
        let s = settings("");
        let m = Mock::new(vec![("lxc-info", 0, "RUNNING", "")]);
        Lxc::new(&s, &m).dispatch("start", &payload()).unwrap();
        assert_eq!(m.seen.borrow().len(), 1, "running: nothing to do");

        let m = Mock::new(vec![("lxc-info", 0, "FROZEN", "")]);
        Lxc::new(&s, &m).dispatch("start", &payload()).unwrap();
        assert_eq!(m.seen.borrow()[1], "lxc-unfreeze -n i-2-10-VM");

        let m = Mock::new(vec![MISSING]);
        assert!(Lxc::new(&s, &m).dispatch("start", &payload()).is_err());

        let m = Mock::new(vec![("lxc-info", 0, "STOPPED", "")]);
        Lxc::new(&s, &m).dispatch("start", &payload()).unwrap();
        let seen = m.seen.borrow();
        assert!(
            seen[1].contains("# BEGIN cloudstack-lxc"),
            "config rewritten on start"
        );
        assert!(seen[2].starts_with("lxc-start"));
    }

    #[test]
    fn stop_frozen_unfreezes_first() {
        let s = settings("");
        let m = Mock::new(vec![("lxc-info", 0, "FROZEN", "")]);
        Lxc::new(&s, &m).dispatch("stop", &payload()).unwrap();
        let seen = m.seen.borrow();
        assert_eq!(seen[1], "lxc-unfreeze -n i-2-10-VM");
        assert!(seen[2].starts_with("lxc-stop -n i-2-10-VM -t 60"));
    }

    #[test]
    fn reboot_states() {
        let s = settings("");
        let m = Mock::new(vec![("lxc-info", 0, "RUNNING", "")]);
        Lxc::new(&s, &m).dispatch("reboot", &payload()).unwrap();
        assert_eq!(m.seen.borrow()[1], "lxc-stop -n i-2-10-VM -r");

        let m = Mock::new(vec![("lxc-info", 0, "STOPPED", "")]);
        Lxc::new(&s, &m).dispatch("reboot", &payload()).unwrap();
        assert!(m.seen.borrow().last().unwrap().starts_with("lxc-start"));

        let m = Mock::new(vec![MISSING]);
        assert!(Lxc::new(&s, &m).dispatch("reboot", &payload()).is_err());
    }

    #[test]
    fn lxc_info_errors_are_not_treated_as_missing() {
        let s = settings("");
        let m = Mock::new(vec![("lxc-info", 1, "", "Permission denied")]);
        let l = Lxc::new(&s, &m);
        assert!(l.dispatch("status", &payload()).is_err());
        assert!(l.dispatch("delete", &payload()).is_err());
        assert!(l.dispatch("stop", &payload()).is_err());
    }

    #[test]
    fn state_parsing() {
        assert_eq!(State::parse("State:          RUNNING\n"), State::Running);
        assert_eq!(State::parse("stopped"), State::Stopped);
        assert_eq!(State::parse("STARTING").power_state(), "unknown");
    }

    #[test]
    fn missing_name_or_vm() {
        let s = settings("");
        let m = Mock::new(vec![]);
        let l = Lxc::new(&s, &m);
        assert!(l.dispatch("status", &Payload::default()).is_err());
        let p = Payload {
            virtualmachinename: Some("i-2-10-VM".into()),
            ..Default::default()
        };
        // status only needs the name ...
        let m2 = Mock::new(vec![MISSING]);
        assert!(Lxc::new(&s, &m2).dispatch("status", &p).is_ok());
        // ... create needs the full VM
        assert!(Lxc::new(&s, &m2).dispatch("create", &p).is_err());
        let bad = Payload {
            virtualmachinename: Some("i-2;reboot".into()),
            ..Default::default()
        };
        assert!(l.dispatch("stop", &bad).is_err());
        assert!(m.seen.borrow().is_empty());
    }

    #[test]
    fn snapshot_actions() {
        let s = settings("");
        let m = Mock::new(vec![
            (
                "lxc-snapshot -n i-2-10-VM -L",
                0,
                "snap0 (/x/snaps) 2026:01:01 00:00:00\n",
                "",
            ),
            ("lxc-info", 0, "RUNNING", ""),
        ]);
        let l = Lxc::new(&s, &m);

        let v = l.dispatch("ListSnapshots", &payload()).unwrap().unwrap();
        assert_eq!(v["printmessage"], "true");
        assert_eq!(v["message"][0]["name"], "snap0");

        l.dispatch("CreateSnapshot", &payload()).unwrap();
        assert_eq!(m.seen.borrow().last().unwrap(), "lxc-snapshot -n i-2-10-VM");

        l.dispatch(
            "createsnapshot",
            &param_payload(json!({"snap_comment": "it's $(bad)"})),
        )
        .unwrap();
        let last = m.seen.borrow().last().unwrap().clone();
        assert!(last.contains(r#"printf '%s\n' 'it'\''s $(bad)' > "$f""#));
        assert!(last.contains("lxc-snapshot -n i-2-10-VM -c \"$f\""));

        m.seen.borrow_mut().clear();
        l.dispatch(
            "RestoreSnapshot",
            &param_payload(json!({"snap_name": "snap0"})),
        )
        .unwrap();
        let seen = m.seen.borrow().clone();
        let stop = seen.iter().position(|c| c.starts_with("lxc-stop")).unwrap();
        let restore = seen.iter().position(|c| c.contains("-r snap0")).unwrap();
        let start = seen
            .iter()
            .position(|c| c.starts_with("lxc-start"))
            .unwrap();
        assert!(stop < restore && restore < start, "{seen:?}");

        l.dispatch(
            "DeleteSnapshot",
            &param_payload(json!({"snap_name": "snap0"})),
        )
        .unwrap();
        assert_eq!(
            m.seen.borrow().last().unwrap(),
            "lxc-snapshot -n i-2-10-VM -d snap0"
        );

        assert!(l.dispatch("DeleteSnapshot", &payload()).is_err());
        assert!(l
            .dispatch(
                "DeleteSnapshot",
                &param_payload(json!({"snap_name": "../x"}))
            )
            .is_err());
    }

    #[test]
    fn freeze_unfreeze() {
        let s = settings("");
        let m = Mock::new(vec![]);
        let l = Lxc::new(&s, &m);
        l.dispatch("Freeze", &payload()).unwrap();
        l.dispatch("UNFREEZE", &payload()).unwrap();
        assert_eq!(
            *m.seen.borrow(),
            ["lxc-freeze -n i-2-10-VM", "lxc-unfreeze -n i-2-10-VM"]
        );
    }
}
