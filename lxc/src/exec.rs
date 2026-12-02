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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    fn far() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

    fn ssh(sshkey: Option<&str>, password: Option<&str>) -> Transport {
        Transport::Ssh(SshTarget {
            host: "10.0.0.5".into(),
            port: 2222,
            username: "cloud".into(),
            sshkey: sshkey.map(String::from),
            password: password.map(String::from),
            strict_host_key_checking: "accept-new".into(),
        })
    }

    fn argv(c: &Command) -> (String, Vec<String>) {
        (
            c.get_program().to_string_lossy().into_owned(),
            c.get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect(),
        )
    }

    #[test]
    fn local_command_with_and_without_sudo() {
        let x = ProcessExecutor::new(Transport::Local, false, far()).unwrap();
        assert_eq!(
            argv(&x.command("echo hi")),
            ("sh".into(), vec!["-c".into(), "echo hi".into()])
        );
        let x = ProcessExecutor::new(Transport::Local, true, far()).unwrap();
        let (prog, args) = argv(&x.command("echo hi"));
        assert_eq!(prog, "sudo");
        assert_eq!(args, ["-n", "sh", "-c", "echo hi"]);
    }

    #[test]
    fn ssh_command_with_key_path() {
        let x = ProcessExecutor::new(ssh(Some("/etc/key"), None), true, far()).unwrap();
        let (prog, args) = argv(&x.command("lxc-ls 'a b'"));
        assert_eq!(prog, "ssh");
        let joined = args.join(" ");
        assert!(joined.contains("-o BatchMode=yes"));
        assert!(joined.contains("-o StrictHostKeyChecking=accept-new"));
        assert!(joined.contains("-p 2222 -l cloud"));
        assert!(joined.contains("-i /etc/key -o IdentitiesOnly=yes"));
        // host, then the remote command as a single, re-quoted argument
        let n = args.len();
        assert_eq!(args[n - 2], "10.0.0.5");
        assert_eq!(args[n - 1], r#"sudo -n sh -c 'lxc-ls '\''a b'\'''"#);
    }

    #[test]
    fn ssh_password_goes_through_env_only() {
        let x = ProcessExecutor::new(ssh(None, Some("s3cret")), false, far()).unwrap();
        let c = x.command("true");
        let (prog, args) = argv(&c);
        assert_eq!(prog, "sshpass");
        assert_eq!(&args[..2], ["-e", "ssh"]);
        assert!(!args.iter().any(|a| a.contains("s3cret")));
        assert!(
            !args.iter().any(|a| a == "BatchMode=yes"),
            "BatchMode would disable password auth"
        );
        let env: Vec<_> = c.get_envs().collect();
        assert!(env
            .iter()
            .any(|(k, v)| *k == "SSHPASS" && v.map(|v| v == "s3cret").unwrap_or(false)));
    }

    #[test]
    fn key_wins_over_password() {
        let x = ProcessExecutor::new(ssh(Some("/etc/key"), Some("pw")), false, far()).unwrap();
        assert_eq!(argv(&x.command("true")).0, "ssh");
    }

    #[test]
    fn inline_key_is_private_and_removed() {
        let pem = "-----BEGIN OPENSSH PRIVATE KEY-----\\nAAAA\\n-----END OPENSSH PRIVATE KEY-----";
        let x = ProcessExecutor::new(ssh(Some(pem), None), false, far()).unwrap();
        let path = x.key.as_ref().unwrap().0.clone();
        let meta = fs::metadata(&path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        let content = fs::read_to_string(&path).unwrap();
        assert!(
            content.contains("\nAAAA\n"),
            "escaped newlines are expanded"
        );
        assert!(content.ends_with('\n'));
        let (_, args) = argv(&x.command("true"));
        assert!(args.contains(&path.to_string_lossy().into_owned()));
        drop(x);
        assert!(!path.exists());
    }

    #[test]
    fn runs_and_captures_output() {
        let x = ProcessExecutor::new(Transport::Local, false, far()).unwrap();
        let o = x.run("echo out; echo err >&2; exit 3").unwrap();
        assert_eq!(o.code, Some(3));
        assert_eq!(o.stdout, "out\n");
        assert_eq!(o.message(), "err");
        assert!(!o.success());
        let o = x.run("echo only-stdout; exit 1").unwrap();
        assert_eq!(o.message(), "only-stdout");
    }

    #[test]
    fn deadline_kills_command() {
        let x = ProcessExecutor::new(
            Transport::Local,
            false,
            Instant::now() + Duration::from_millis(300),
        )
        .unwrap();
        let start = Instant::now();
        let e = x.run("sleep 10").unwrap_err();
        assert!(e.0.contains("timed out"));
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
