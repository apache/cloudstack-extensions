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

//! POSIX shell quoting. Every value that ends up in a command executed on
//! the LXC host goes through [`quote`], because the remote side always
//! parses the command with `sh`.

use crate::bail;
use crate::error::Result;

fn is_safe(c: char) -> bool {
    c.is_ascii_alphanumeric() || "_./:=,@%+-".contains(c)
}

/// Quote a single word for a POSIX shell.
pub fn quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(is_safe) {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Quote and join words into a single command line.
pub fn join<S: AsRef<str>>(words: &[S]) -> String {
    words
        .iter()
        .map(|w| quote(w.as_ref()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Validate an identifier (container name, distribution, snapshot name, ...)
/// that is used both as a command argument and inside file paths.
pub fn validate_ident(what: &str, value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 128
        || value.starts_with('-')
        || value.starts_with('.')
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
    {
        bail!(
            "invalid {what} '{value}': only [A-Za-z0-9_.-] allowed, must not start with '-' or '.'"
        );
    }
    Ok(())
}

/// Validate a value that is written verbatim into an LXC config line.
pub fn validate_config_value(what: &str, value: &str) -> Result<()> {
    if value.contains(['\n', '\r', '\0']) {
        bail!("invalid {what}: must not contain line breaks");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting() {
        assert_eq!(quote("i-2-10-VM"), "i-2-10-VM");
        assert_eq!(quote(""), "''");
        assert_eq!(quote("a b"), "'a b'");
        assert_eq!(quote("it's"), r"'it'\''s'");
        assert_eq!(quote("$(rm -rf /)"), "'$(rm -rf /)'");
        assert_eq!(join(&["lxc-start", "-n", "a b"]), "lxc-start -n 'a b'");
    }

    #[test]
    fn idents() {
        assert!(validate_ident("name", "i-2-10-VM").is_ok());
        assert!(validate_ident("name", "ubuntu_24.04").is_ok());
        assert!(validate_ident("name", "-rf").is_err());
        assert!(validate_ident("name", "../etc").is_err());
        assert!(validate_ident("name", "a/b").is_err());
        assert!(validate_ident("name", "a b").is_err());
        assert!(validate_ident("name", "").is_err());
    }
}
