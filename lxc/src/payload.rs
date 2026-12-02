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

//! The JSON payload file written by CloudStack's
//! `ExternalPathPayloadProvisioner`. Only the fields this extension uses are
//! modelled; everything is optional so that minor changes on the CloudStack
//! side do not break deserialisation.

use std::collections::HashMap;
use std::path::Path;

use serde::Deserialize;
use serde_json::Value;

use crate::bail;
use crate::error::Result;

#[derive(Debug, Default, Deserialize)]
pub struct Payload {
    /// `{"extension": {...}, "host": {...}, "virtualmachine": {...}, ...}`
    #[serde(default)]
    pub externaldetails: HashMap<String, Value>,

    /// Gson serialisation of `VirtualMachineTO`.
    #[serde(rename = "cloudstack.vm.details", default)]
    pub vm: Option<VirtualMachine>,

    #[serde(default)]
    pub virtualmachinename: Option<String>,

    /// Parameters of a custom action.
    #[serde(default)]
    pub parameters: Option<Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VirtualMachine {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub cpus: Option<u32>,
    /// Bytes.
    #[serde(default)]
    pub min_ram: Option<u64>,
    /// Bytes.
    #[serde(default)]
    pub max_ram: Option<u64>,
    #[serde(default)]
    pub nics: Vec<Nic>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Nic {
    #[serde(default)]
    pub device_id: u32,
    #[serde(default)]
    pub mac: Option<String>,
    #[serde(default)]
    pub ip: Option<String>,
    #[serde(default)]
    pub netmask: Option<String>,
    #[serde(default)]
    pub gateway: Option<String>,
    #[serde(default)]
    pub ip6address: Option<String>,
    #[serde(default)]
    pub ip6cidr: Option<String>,
    #[serde(default)]
    pub ip6gateway: Option<String>,
    #[serde(default)]
    pub broadcast_uri: Option<String>,
    #[serde(default)]
    pub default_nic: bool,
    #[serde(default)]
    pub mtu: Option<u32>,
}

/// How a NIC is attached to the physical network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Segment {
    Untagged,
    Vlan(u16),
}

impl Nic {
    /// Interpret `broadcastUri` (`vlan://100`, `vlan://untagged`, absent, ...).
    pub fn segment(&self) -> Result<Segment> {
        let Some(uri) = self.broadcast_uri.as_deref().filter(|u| !u.is_empty()) else {
            return Ok(Segment::Untagged);
        };
        let (scheme, rest) = uri.split_once("://").unwrap_or(("vlan", uri));
        match scheme.to_ascii_lowercase().as_str() {
            "vlan" => {
                if rest.eq_ignore_ascii_case("untagged") {
                    return Ok(Segment::Untagged);
                }
                match rest.parse::<u16>() {
                    Ok(id) if (1..=4094).contains(&id) => Ok(Segment::Vlan(id)),
                    _ => bail!("invalid VLAN in broadcast URI '{uri}'"),
                }
            }
            "native" => Ok(Segment::Untagged),
            other => bail!("unsupported broadcast domain type '{other}' (URI '{uri}'); only VLAN and untagged networks are supported"),
        }
    }
}

impl Payload {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path).map_err(|e| {
            crate::error::Error(format!("cannot read payload file {}: {e}", path.display()))
        })?;
        Ok(serde_json::from_str(&raw)?)
    }

    /// One section of `externaldetails` (`extension`, `host`, `virtualmachine`)
    /// flattened to strings.
    pub fn details(&self, section: &str) -> HashMap<String, String> {
        let mut out = HashMap::new();
        if let Some(Value::Object(map)) = self.externaldetails.get(section) {
            for (k, v) in map {
                if let Some(s) = value_to_string(v) {
                    out.insert(k.clone(), s);
                }
            }
        }
        out
    }

    /// The CloudStack internal instance name, used as container name.
    pub fn vm_name(&self) -> Option<&str> {
        self.vm
            .as_ref()
            .and_then(|v| v.name.as_deref())
            .or(self.virtualmachinename.as_deref())
            .filter(|n| !n.is_empty())
    }

    /// A custom action parameter as a string.
    pub fn parameter(&self, key: &str) -> Option<String> {
        match &self.parameters {
            Some(Value::Object(map)) => map.get(key).and_then(value_to_string),
            _ => None,
        }
        .filter(|s| !s.is_empty())
    }
}

fn value_to_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{
      "externaldetails": {
        "extension": {"bridge": "cloudbr0"},
        "host": {"host": "10.0.0.5", "username": "root"},
        "virtualmachine": {"dist": "debian", "release": "bookworm"}
      },
      "virtualmachineid": "6b8b1a6a-0000-0000-0000-000000000000",
      "virtualmachinename": "i-2-10-VM",
      "cloudstack.vm.details": {
        "id": 10, "name": "i-2-10-VM", "cpus": 2, "minRam": 536870912, "maxRam": 1073741824,
        "uuid": "6b8b1a6a-0000-0000-0000-000000000000",
        "nics": [
          {"deviceId": 0, "mac": "02:00:4c:5e:00:01", "ip": "10.1.1.10", "netmask": "255.255.255.0",
           "gateway": "10.1.1.1", "broadcastUri": "vlan://1910", "defaultNic": true, "type": "Guest"}
        ]
      },
      "parameters": {"snap_name": "snap0", "n": 3}
    }"#;

    #[test]
    fn parses_cloudstack_payload() {
        let p: Payload = serde_json::from_str(SAMPLE).unwrap();
        assert_eq!(p.vm_name(), Some("i-2-10-VM"));
        let vm = p.vm.as_ref().unwrap();
        assert_eq!(vm.cpus, Some(2));
        assert_eq!(vm.max_ram, Some(1073741824));
        assert_eq!(vm.nics[0].segment().unwrap(), Segment::Vlan(1910));
        assert_eq!(p.details("host")["host"], "10.0.0.5");
        assert_eq!(p.details("virtualmachine")["release"], "bookworm");
        assert_eq!(p.parameter("snap_name").as_deref(), Some("snap0"));
        assert_eq!(p.parameter("n").as_deref(), Some("3"));
        assert_eq!(p.parameter("missing"), None);
    }

    #[test]
    fn segments() {
        let nic = |u: Option<&str>| Nic {
            broadcast_uri: u.map(String::from),
            ..Default::default()
        };
        assert_eq!(nic(None).segment().unwrap(), Segment::Untagged);
        assert_eq!(
            nic(Some("vlan://untagged")).segment().unwrap(),
            Segment::Untagged
        );
        assert_eq!(nic(Some("vlan://42")).segment().unwrap(), Segment::Vlan(42));
        assert!(nic(Some("vlan://0")).segment().is_err());
        assert!(nic(Some("vlan://5000")).segment().is_err());
        assert!(nic(Some("vxlan://5000")).segment().is_err());
    }
}
