// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Bring-up diagnostic: `xkernel.pathtrace=<substring>` logs directory and
//! metadata syscalls whose path contains the substring, with pid and result.

use alloc::{format, string::String};

use kerrno::KResult;
use kvfs::{Filename, LookupFlags, LookupIntent};
use posix_types::UserConstPtr;

fn filter() -> Option<&'static str> {
    static FILTER: klazy::Once<Option<String>> = klazy::Once::new();
    FILTER
        .call_once(|| {
            khal::firmware::cmdline()
                .unwrap_or("")
                .split_ascii_whitespace()
                .find_map(|arg| arg.strip_prefix("xkernel.pathtrace="))
                .filter(|value| !value.is_empty())
                .map(String::from)
        })
        .as_deref()
}

/// Logs `op` on `path` when it matches the configured filter.
pub(crate) fn trace(
    op: &str,
    dirfd: i32,
    path: UserConstPtr<core::ffi::c_char>,
    arg: u64,
    result: &KResult<isize>,
) {
    let Some(needle) = filter() else {
        return;
    };
    let Ok(path) = path.load_string() else {
        return;
    };
    if !path.contains(needle) {
        return;
    }
    warn!(
        "PATHTRACE pid={} {op} dirfd={dirfd} path={path} arg={arg:#o} -> {result:?}",
        kprocess::current_user_pid()
    );
    if result.is_err() && path.starts_with('/') {
        explain_lookup(&path);
    }
}

/// Re-resolves each prefix of an absolute `path` in the caller's own root,
/// cwd and credentials, reporting where it lands and the first prefix that
/// fails, so a failing call can be attributed to a specific component.
fn explain_lookup(path: &str) {
    let Ok(fs_struct) = kprocess::current_user_process().fs_context() else {
        return;
    };
    let fs = fs_struct.lock();
    let cred = kprocess::current_cred();
    let mut prefix = String::new();
    for component in path.split('/').filter(|c| !c.is_empty()) {
        prefix.push('/');
        prefix.push_str(component);
        match Filename::new(prefix.as_str()).lookup_at(
            fs.root(),
            fs.pwd(),
            LookupIntent::Stat,
            LookupFlags::follow(),
            &cred,
        ) {
            Ok(location) => {
                let detail = format!(
                    "mnt={} ino={}",
                    location.mount().mount_id(),
                    location.inode().metadata().inode
                );
                warn!("PATHTRACE   ok   {prefix} {detail}");
            }
            Err(error) => {
                warn!("PATHTRACE   FAIL {prefix} -> {error:?}");
                return;
            }
        }
    }
}
