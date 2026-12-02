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

//! Resolution of extension settings from the `externaldetails` sections.
//!
//! Lookup order is most specific first: `virtualmachine` → `host` →
//! `resourcemap` (details given when registering the extension with a
//! cluster) → `extension`. The `virtualmachine` section is populated from
//! template, service offering and instance details (`deployVirtualMachine`
//! accepts `externaldetails`), which are under the control of end users, so only
//! the keys in [`VM_OVERRIDABLE`] are honoured there. Everything that
//! affects where commands run or what ends up in the container config
//! verbatim must come from the host or extension.

use std::collections::HashMap;

use crate::bail;
use crate::error::Result;
use crate::payload::Payload;
use crate::shell::{validate_config_value, validate_ident};

/// Keys that may be set per instance/template.
pub const VM_OVERRIDABLE: &[&str] = &["dist", "release", "arch", "variant"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transport {
    /// Run commands on the management server itself.
    Local,
    Ssh(SshTarget),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshTarget {
    pub host: String,
    pub port: u16,
    pub username: String,
    /// Inline PEM key, or a path to a key file on the management server.
    pub sshkey: Option<String>,
    pub password: Option<String>,
    pub strict_host_key_checking: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VlanMode {
    /// One VLAN-aware bridge; LXC tags the host-side veth
    /// (`lxc.net.N.veth.vlan.id`, LXC >= 4.0, bridge needs `vlan_filtering=1`).
    Filter,
    /// One bridge per VLAN on top of a VLAN sub-interface, created on demand
    /// (same layout as the Network-Namespace extension: `br<dev>-<vlan>`).
    Bridge,
    /// Ignore VLANs; everything goes onto `bridge`.
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CgroupVersion {
    V1,
    V2,
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub transport: Transport,
    pub sudo: bool,
    pub lxc_path: Option<String>,

    // image / creation
    pub template: String,
    pub dist: Option<String>,
    pub release: Option<String>,
    pub arch: String,
    pub variant: Option<String>,
    pub template_options: Vec<String>,
    pub clone_from: Option<String>,
    pub clone_snapshot: bool,
    pub backingstore: Option<String>,
    pub fssize: Option<String>,

    // networking
    pub bridge: String,
    pub vlan_mode: VlanMode,
    pub guest_device: String,
    pub bridge_name_template: String,
    pub static_ip: bool,

    // resources / lifecycle
    pub cgroup: CgroupVersion,
    pub limit_cpu: bool,
    pub stop_timeout: u64,
    pub extra_config: Vec<String>,
}

struct Lookup {
    vm: HashMap<String, String>,
    host: HashMap<String, String>,
    resource_map: HashMap<String, String>,
    extension: HashMap<String, String>,
}

impl Lookup {
    fn get(&self, key: &str) -> Option<String> {
        let pick = |m: &HashMap<String, String>| {
            m.get(key)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let vm = if VM_OVERRIDABLE.contains(&key) {
            pick(&self.vm)
        } else {
            None
        };
        vm.or_else(|| pick(&self.host))
            .or_else(|| pick(&self.resource_map))
            .or_else(|| pick(&self.extension))
    }

    fn first(&self, keys: &[&str]) -> Option<String> {
        keys.iter().find_map(|k| self.get(k))
    }

    fn bool(&self, key: &str, default: bool) -> Result<bool> {
        match self.get(key).map(|v| v.to_ascii_lowercase()) {
            None => Ok(default),
            Some(v) if ["true", "yes", "1", "on"].contains(&v.as_str()) => Ok(true),
            Some(v) if ["false", "no", "0", "off"].contains(&v.as_str()) => Ok(false),
            Some(v) => bail!("invalid boolean for '{key}': '{v}'"),
        }
    }

    fn ident(&self, key: &str) -> Result<Option<String>> {
        let v = self.get(key);
        if let Some(v) = &v {
            validate_ident(key, v)?;
        }
        Ok(v)
    }
}

impl Settings {
    pub fn from_payload(p: &Payload) -> Result<Self> {
        let l = Lookup {
            vm: p.details("virtualmachine"),
            host: p.details("host"),
            resource_map: p.details("resourcemap"),
            extension: p.details("extension"),
        };

        let transport = match l.get("transport").as_deref().unwrap_or("ssh") {
            "local" => Transport::Local,
            "ssh" => {
                let Some(host) = l.first(&["host", "url", "address"]) else {
                    bail!("missing required detail 'host' (address of the LXC host)");
                };
                if host.starts_with('-') || host.contains(char::is_whitespace) {
                    bail!("invalid host '{host}'");
                }
                let port = match l.get("port") {
                    None => 22,
                    Some(p) => p
                        .parse()
                        .map_err(|_| crate::error::Error(format!("invalid port '{p}'")))?,
                };
                let username = l
                    .first(&["username", "user"])
                    .unwrap_or_else(|| "root".into());
                validate_ident("username", &username)?;
                Transport::Ssh(SshTarget {
                    host,
                    port,
                    username,
                    sshkey: l.first(&["sshkey", "ssh_key"]),
                    password: l.get("password"),
                    strict_host_key_checking: l
                        .get("ssh_strict_host_key_checking")
                        .unwrap_or_else(|| "accept-new".into()),
                })
            }
            other => bail!("invalid transport '{other}', expected 'ssh' or 'local'"),
        };

        let sudo_default = match &transport {
            Transport::Ssh(t) => t.username != "root",
            Transport::Local => false,
        };

        let lxc_path = l.get("lxc_path");
        if let Some(p) = &lxc_path {
            if !p.starts_with('/') || p.contains("..") {
                bail!("lxc_path must be an absolute path");
            }
            validate_config_value("lxc_path", p)?;
        }

        let vlan_mode = match l.get("vlan_mode").as_deref().unwrap_or("filter") {
            "filter" => VlanMode::Filter,
            "bridge" => VlanMode::Bridge,
            "none" => VlanMode::None,
            other => bail!("invalid vlan_mode '{other}', expected 'filter', 'bridge' or 'none'"),
        };

        let cgroup = match l.get("cgroup_version").as_deref().unwrap_or("2") {
            "1" | "v1" => CgroupVersion::V1,
            "2" | "v2" => CgroupVersion::V2,
            other => bail!("invalid cgroup_version '{other}'"),
        };

        let stop_timeout = match l.get("stop_timeout") {
            None => 60,
            Some(v) => v
                .parse()
                .map_err(|_| crate::error::Error(format!("invalid stop_timeout '{v}'")))?,
        };

        let bridge = l.get("bridge").unwrap_or_else(|| "cloudbr0".into());
        validate_ident("bridge", &bridge)?;
        let guest_device = l
            .get("guest_network_device")
            .unwrap_or_else(|| "eth1".into());
        validate_ident("guest_network_device", &guest_device)?;

        let template = l.get("template").unwrap_or_else(|| "download".into());
        validate_ident("template", &template)?;

        let fssize = l.get("fssize");
        if let Some(s) = &fssize {
            if !s.chars().all(|c| c.is_ascii_alphanumeric()) {
                bail!("invalid fssize '{s}'");
            }
        }

        // `lxc_config` holds raw config lines separated by newlines or `;`.
        let extra_config = l
            .get("lxc_config")
            .map(|raw| {
                raw.split(['\n', ';'])
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();

        Ok(Settings {
            sudo: l.bool("sudo", sudo_default)?,
            transport,
            lxc_path,
            template,
            dist: l.ident("dist")?,
            release: l.ident("release")?,
            arch: l.ident("arch")?.unwrap_or_else(|| "amd64".into()),
            variant: l.ident("variant")?,
            template_options: l
                .get("template_options")
                .map(|s| s.split_whitespace().map(String::from).collect())
                .unwrap_or_default(),
            clone_from: l.ident("clone_from")?,
            clone_snapshot: l.bool("clone_snapshot", false)?,
            backingstore: l.ident("backingstore")?,
            fssize,
            bridge,
            vlan_mode,
            guest_device,
            bridge_name_template: l
                .get("bridge_name_template")
                .unwrap_or_else(|| "br{device}-{vlan}".into()),
            static_ip: l.bool("static_ip", false)?,
            cgroup,
            limit_cpu: l.bool("limit_cpu", true)?,
            stop_timeout,
            extra_config,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(json: &str) -> Payload {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn defaults_and_precedence() {
        let p = payload(
            r#"{"externaldetails": {
                "extension": {"bridge": "lxcbr0", "release": "bookworm", "dist": "debian"},
                "host": {"host": "10.0.0.5", "bridge": "cloudbr1", "username": "cloud"},
                "virtualmachine": {"release": "trixie"}
            }}"#,
        );
        let s = Settings::from_payload(&p).unwrap();
        assert_eq!(s.bridge, "cloudbr1");
        assert_eq!(s.release.as_deref(), Some("trixie"));
        assert_eq!(s.dist.as_deref(), Some("debian"));
        assert_eq!(s.arch, "amd64");
        assert_eq!(s.vlan_mode, VlanMode::Filter);
        assert!(s.sudo, "non-root user defaults to sudo");
        match s.transport {
            Transport::Ssh(t) => {
                assert_eq!(t.host, "10.0.0.5");
                assert_eq!(t.port, 22);
                assert_eq!(t.username, "cloud");
            }
            _ => panic!("expected ssh"),
        }
    }

    #[test]
    fn cluster_registration_details_sit_between_host_and_extension() {
        let p = payload(
            r#"{"externaldetails": {
                "extension": {"bridge": "ext-br", "vlan_mode": "none", "stop_timeout": "10"},
                "resourcemap": {"bridge": "cluster-br", "vlan_mode": "bridge"},
                "host": {"host": "10.0.0.5", "vlan_mode": "filter"}
            }}"#,
        );
        let s = Settings::from_payload(&p).unwrap();
        assert_eq!(s.bridge, "cluster-br");
        assert_eq!(s.vlan_mode, VlanMode::Filter);
        assert_eq!(s.stop_timeout, 10);
    }

    #[test]
    fn vm_details_cannot_override_sensitive_keys() {
        let p = payload(
            r#"{"externaldetails": {
                "host": {"host": "10.0.0.5"},
                "virtualmachine": {"host": "evil", "lxc_config": "lxc.mount.entry = / host none bind", "clone_from": "other-tenant"}
            }}"#,
        );
        let s = Settings::from_payload(&p).unwrap();
        assert!(matches!(s.transport, Transport::Ssh(ref t) if t.host == "10.0.0.5"));
        assert!(s.extra_config.is_empty());
        assert!(s.clone_from.is_none());
    }

    #[test]
    fn rejects_bad_values() {
        for bad in [
            r#"{"externaldetails": {"host": {}}}"#,
            r#"{"externaldetails": {"host": {"host": "-oProxyCommand=x"}}}"#,
            r#"{"externaldetails": {"host": {"host": "h", "vlan_mode": "x"}}}"#,
            r#"{"externaldetails": {"host": {"host": "h"}, "virtualmachine": {"dist": "a;b"}}}"#,
            r#"{"externaldetails": {"host": {"host": "h", "lxc_path": "relative"}}}"#,
        ] {
            assert!(Settings::from_payload(&payload(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn local_transport() {
        let s = Settings::from_payload(&payload(
            r#"{"externaldetails": {"extension": {"transport": "local"}}}"#,
        ))
        .unwrap();
        assert_eq!(s.transport, Transport::Local);
        assert!(!s.sudo);
    }
}
