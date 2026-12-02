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

//! Best-effort file logging.
//!
//! CloudStack merges stderr into stdout and parses the result as JSON, so
//! nothing may be written to either stream except the final answer. Debug
//! output goes to `$CLOUDSTACK_LXC_LOG`, or by default to
//! `/var/log/cloudstack/extensions/lxc-extension.log`. Failures to log are
//! ignored.

use std::fs::OpenOptions;
use std::io::Write;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

static PATH: OnceLock<Option<String>> = OnceLock::new();

fn path() -> Option<&'static str> {
    PATH.get_or_init(|| {
        if cfg!(test) {
            return None;
        }
        match std::env::var("CLOUDSTACK_LXC_LOG") {
            Ok(p) if p.is_empty() || p == "none" => None,
            Ok(p) => Some(p),
            Err(_) => Some("/var/log/cloudstack/extensions/lxc-extension.log".into()),
        }
    })
    .as_deref()
}

pub fn write(msg: &str) {
    let Some(p) = path() else { return };
    if let Some(dir) = std::path::Path::new(p).parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p) {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(f, "[{ts}] [{}] {msg}", std::process::id());
    }
}
