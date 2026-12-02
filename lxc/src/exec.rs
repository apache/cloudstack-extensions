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

//! Running shell scripts on the LXC host, either locally or over SSH.
//!
//! The system `ssh` client is used rather than an SSH library so the binary
//! has no native dependencies and honours the management server's existing
//! `~/.ssh/config`, known hosts and agent.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::bail;
use crate::config::{SshTarget, Transport};
use crate::error::Result;
use crate::log;
use crate::shell::quote;

#[derive(Debug, Clone, Default)]
pub struct Output {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }

    /// The most useful text to report on failure.
    pub fn message(&self) -> String {
        let e = self.stderr.trim();
        if e.is_empty() {
            self.stdout.trim().to_string()
        } else {
            e.to_string()
        }
    }
}

/// Runs a `sh` script on the LXC host.
pub trait Executor {
    fn run(&self, script: &str) -> Result<Output>;
}

/// Private key written to a temporary 0600 file, removed on drop.
struct TempKey(PathBuf);

impl TempKey {
    fn create(pem: &str) -> Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!("cs-lxc-key-{}-{nanos}", std::process::id()));
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        let mut pem = pem.replace("\\n", "\n");
        if !pem.ends_with('\n') {
            pem.push('\n');
        }
        f.write_all(pem.as_bytes())?;
        Ok(TempKey(path))
    }
}

impl Drop for TempKey {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub struct ProcessExecutor {
    transport: Transport,
    sudo: bool,
    deadline: Instant,
    key: Option<TempKey>,
}

impl ProcessExecutor {
    pub fn new(transport: Transport, sudo: bool, deadline: Instant) -> Result<Self> {
        let key = match &transport {
            Transport::Ssh(SshTarget {
                sshkey: Some(k), ..
            }) if k.contains("PRIVATE KEY") => Some(TempKey::create(k)?),
            _ => None,
        };
        Ok(ProcessExecutor {
            transport,
            sudo,
            deadline,
            key,
        })
    }

    fn command(&self, script: &str) -> Command {
        let mut argv: Vec<String> = Vec::new();
        if self.sudo {
            argv.extend(["sudo".into(), "-n".into()]);
        }
        argv.extend(["sh".into(), "-c".into(), script.to_string()]);

        match &self.transport {
            Transport::Local => {
                let mut c = Command::new(&argv[0]);
                c.args(&argv[1..]);
                c
            }
            Transport::Ssh(t) => {
                let mut c = match &t.password {
                    Some(pw) if self.key.is_none() && t.sshkey.is_none() => {
                        // Password via environment, never on the command line.
                        let mut c = Command::new("sshpass");
                        c.env("SSHPASS", pw).arg("-e").arg("ssh");
                        c
                    }
                    _ => {
                        let mut c = Command::new("ssh");
                        c.args(["-o", "BatchMode=yes"]);
                        c
                    }
                };
                c.args([
                    "-T",
                    "-o",
                    "ConnectTimeout=15",
                    "-o",
                    "ServerAliveInterval=15",
                ]);
                c.arg("-o").arg(format!(
                    "StrictHostKeyChecking={}",
                    t.strict_host_key_checking
                ));
                c.arg("-p").arg(t.port.to_string());
                c.arg("-l").arg(&t.username);
                if let Some(k) = &self.key {
                    c.arg("-i").arg(&k.0).args(["-o", "IdentitiesOnly=yes"]);
                } else if let Some(path) = &t.sshkey {
                    c.arg("-i").arg(path).args(["-o", "IdentitiesOnly=yes"]);
                }
                c.arg(&t.host);
                // ssh hands a single string to the remote login shell.
                c.arg(argv.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" "));
                c
            }
        }
    }
}

impl Executor for ProcessExecutor {
    fn run(&self, script: &str) -> Result<Output> {
        log::write(&format!("run: {script}"));
        let mut child = self
            .command(script)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| crate::error::Error(format!("failed to spawn command: {e}")))?;

        let mut so = child.stdout.take().expect("piped stdout");
        let mut se = child.stderr.take().expect("piped stderr");
        let t_out = thread::spawn(move || {
            let mut b = Vec::new();
            let _ = so.read_to_end(&mut b);
            b
        });
        let t_err = thread::spawn(move || {
            let mut b = Vec::new();
            let _ = se.read_to_end(&mut b);
            b
        });

        let status = loop {
            if let Some(st) = child.try_wait()? {
                break st;
            }
            if Instant::now() >= self.deadline {
                let _ = child.kill();
                let _ = child.wait();
                bail!("timed out waiting for command on the LXC host");
            }
            thread::sleep(Duration::from_millis(50));
        };

        let out = Output {
            code: status.code(),
            stdout: String::from_utf8_lossy(&t_out.join().unwrap_or_default()).into_owned(),
            stderr: String::from_utf8_lossy(&t_err.join().unwrap_or_default()).into_owned(),
        };
        log::write(&format!(
            "exit={:?} stdout={:?} stderr={:?}",
            out.code,
            out.stdout.trim(),
            out.stderr.trim()
        ));
        if matches!(self.transport, Transport::Ssh(_)) && out.code == Some(255) {
            bail!("SSH connection to the LXC host failed: {}", out.message());
        }
        Ok(out)
    }
}
