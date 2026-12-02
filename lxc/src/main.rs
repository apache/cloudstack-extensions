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

//! Apache CloudStack Orchestrator extension for LXC.
//!
//! Invoked by the management server as:
//!
//! ```text
//! lxc-extension <action> <payload-file> <timeout-seconds>
//! ```
//!
//! and answers with a single JSON object on stdout. Exit code 0 means
//! success, anything else failure.

mod config;
mod error;
mod exec;
mod log;
mod lxc;
mod payload;
mod shell;

use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::config::Settings;
use crate::error::Result;
use crate::exec::ProcessExecutor;
use crate::lxc::Lxc;
use crate::payload::Payload;

/// Seconds reserved to report a timeout before CloudStack kills us.
const TIMEOUT_MARGIN: u64 = 3;

fn run(args: &[String], started: Instant) -> Result<Option<Value>> {
    if args.len() < 3 {
        bail!(
            "usage: {} <action> <payload-file> [timeout-seconds]",
            args.first().map(String::as_str).unwrap_or("lxc-extension")
        );
    }
    let action = args[1].as_str();
    let timeout: u64 = args
        .get(3)
        .and_then(|t| t.parse().ok())
        .filter(|&t| t > 0)
        .unwrap_or(300);
    let deadline = started + Duration::from_secs(timeout.saturating_sub(TIMEOUT_MARGIN).max(5));

    let payload = Payload::load(Path::new(&args[2]))?;
    log::write(&format!(
        "action={action} instance={:?} timeout={timeout}",
        payload.vm_name()
    ));

    let settings = Settings::from_payload(&payload)?;
    let executor = ProcessExecutor::new(settings.transport.clone(), settings.sudo, deadline)?;
    Lxc::new(&settings, &executor).dispatch(action, &payload)
}

fn main() -> ExitCode {
    let started = Instant::now();
    let args: Vec<String> = std::env::args().collect();
    match run(&args, started) {
        Ok(Some(v)) => {
            println!("{v}");
            ExitCode::SUCCESS
        }
        Ok(None) => ExitCode::SUCCESS,
        Err(e) => {
            log::write(&format!("error: {e}"));
            println!("{}", json!({"status": "error", "error": e.to_string()}));
            ExitCode::from(1)
        }
    }
}
