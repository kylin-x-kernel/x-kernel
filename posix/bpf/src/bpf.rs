// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

use alloc::{string::String, sync::Arc, vec, vec::Vec};
use core::{
    ffi::c_char,
    mem::{offset_of, size_of},
};

#[cfg(feature = "cgroup2")]
use bpffs::device;
use bpffs::{BpfMap, BpfProgram, BpfProgramMapValue};
#[cfg(feature = "cgroup2")]
use kbpf::uapi::bpf_attach_type::BPF_CGROUP_DEVICE as BPF_CGROUP_DEVICE_ATTACH_TYPE;
// The uapi ABI values come from the single generated table
// (`core/kbpf/src/uapi.rs`, produced from Linux's `include/uapi/linux/bpf.h`
// and checked by `cargo test -p kbpf --test uapi_conformance`). They are used
// directly — the generated constants carry `u32`, so they work as `match`
// patterns without an alias layer.
use kbpf::uapi::bpf_cmd::{
    BPF_LINK_CREATE, BPF_MAP_CREATE, BPF_MAP_DELETE_ELEM, BPF_MAP_FREEZE, BPF_MAP_GET_NEXT_KEY,
    BPF_MAP_LOOKUP_ELEM, BPF_MAP_UPDATE_ELEM, BPF_OBJ_GET, BPF_OBJ_GET_INFO_BY_FD, BPF_OBJ_PIN,
    BPF_PROG_GET_FD_BY_ID, BPF_PROG_GET_NEXT_ID, BPF_PROG_LOAD, BPF_PROG_TEST_RUN,
};
#[cfg(feature = "cgroup2")]
use kbpf::uapi::bpf_cmd::{BPF_PROG_ATTACH, BPF_PROG_DETACH, BPF_PROG_QUERY};
#[cfg(feature = "cgroup2")]
use kbpf::uapi::defines::{BPF_F_ALLOW_MULTI, BPF_F_ALLOW_OVERRIDE, BPF_F_QUERY_EFFECTIVE};
use kbpf::uapi::{
    bpf_anon_bpf_f_no_prealloc::{BPF_F_RDONLY, BPF_F_WRONLY},
    bpf_prog_type::{
        BPF_PROG_TYPE_CGROUP_DEVICE, BPF_PROG_TYPE_CGROUP_SOCK, BPF_PROG_TYPE_CGROUP_SOCK_ADDR,
        BPF_PROG_TYPE_CGROUP_SOCKOPT, BPF_PROG_TYPE_CGROUP_SYSCTL, BPF_PROG_TYPE_EXT,
        BPF_PROG_TYPE_FLOW_DISSECTOR, BPF_PROG_TYPE_KPROBE, BPF_PROG_TYPE_LSM,
        BPF_PROG_TYPE_LWT_IN, BPF_PROG_TYPE_LWT_OUT, BPF_PROG_TYPE_LWT_SEG6LOCAL,
        BPF_PROG_TYPE_LWT_XMIT, BPF_PROG_TYPE_NETFILTER, BPF_PROG_TYPE_PERF_EVENT,
        BPF_PROG_TYPE_RAW_TRACEPOINT, BPF_PROG_TYPE_RAW_TRACEPOINT_WRITABLE,
        BPF_PROG_TYPE_SCHED_ACT, BPF_PROG_TYPE_SCHED_CLS, BPF_PROG_TYPE_SK_MSG,
        BPF_PROG_TYPE_SK_SKB, BPF_PROG_TYPE_SOCK_OPS, BPF_PROG_TYPE_STRUCT_OPS,
        BPF_PROG_TYPE_TRACEPOINT, BPF_PROG_TYPE_TRACING, BPF_PROG_TYPE_XDP,
    },
    defines::{BPF_DW, BPF_IMM, BPF_LD, BPF_PSEUDO_MAP_VALUE},
};
use kerrno::{KError, KResult};
use klogger::debug;
use kuaccess::vm_load_string;
use kvfs::{Filename, LookupFlags, LookupIntent};
use posix_types::{UserConstPtr, UserPtr, UserRead, UserWrite};

/// `lddw` opcode (`BPF_LD | BPF_DW | BPF_IMM`).
const BPF_LD_DW_IMM: u8 = (BPF_LD | BPF_DW | BPF_IMM) as u8;
/// `lddw` source marker for direct map-value addresses.
const BPF_PSEUDO_MAP_VALUE_BYTE: u8 = BPF_PSEUDO_MAP_VALUE as u8;

/// Minimum `size` for `BPF_MAP_CREATE` covering fields through `map_flags`
/// (Linux `union bpf_attr` map_create prefix).
const BPF_MAP_CREATE_MIN_ATTR_SIZE: usize = size_of::<BpfMapCreateAttrPrefix>();

#[repr(C)]
#[derive(Clone, Copy, UserRead)]
struct BpfMapCreateAttrPrefix {
    map_type: u32,
    key_size: u32,
    value_size: u32,
    max_entries: u32,
    map_flags: u32,
}

const _: () = assert!(size_of::<BpfMapCreateAttrPrefix>() == 20);

/// Minimum `size` for `BPF_MAP_UPDATE_ELEM`.
const BPF_MAP_UPDATE_ELEM_MIN_ATTR_SIZE: usize = size_of::<BpfMapElemAttrPrefix>();

#[repr(C)]
#[derive(Clone, Copy, UserRead)]
struct BpfMapElemAttrPrefix {
    map_fd: u32,
    _pad: u32,
    key: u64,
    value: u64,
    flags: u64,
}

const _: () = assert!(size_of::<BpfMapElemAttrPrefix>() == 32);

/// Minimum `size` for `BPF_MAP_LOOKUP_ELEM`.
const BPF_MAP_LOOKUP_ELEM_MIN_ATTR_SIZE: usize = size_of::<BpfMapLookupElemAttrPrefix>();

#[repr(C)]
#[derive(Clone, Copy, UserRead)]
struct BpfMapLookupElemAttrPrefix {
    map_fd: u32,
    _pad: u32,
    key: u64,
    value: u64,
}

const _: () = assert!(size_of::<BpfMapLookupElemAttrPrefix>() == 24);

/// Minimum `size` for `BPF_MAP_FREEZE`.
const BPF_MAP_FREEZE_MIN_ATTR_SIZE: usize = size_of::<BpfMapFreezeAttrPrefix>();

#[repr(C)]
#[derive(Clone, Copy, UserRead)]
struct BpfMapFreezeAttrPrefix {
    map_fd: u32,
}

const _: () = assert!(size_of::<BpfMapFreezeAttrPrefix>() == 4);

/// Minimum `size` for `BPF_PROG_LOAD` covering fields through `prog_flags`
/// (Linux `union bpf_attr` prog_load prefix).
const BPF_PROG_LOAD_MIN_ATTR_SIZE: usize = size_of::<BpfProgLoadAttrPrefix>();

#[repr(C)]
#[derive(Clone, Copy, UserRead, UserWrite)]
struct BpfProgLoadAttrPrefix {
    prog_type: u32,
    insn_cnt: u32,
    insns: u64,
    license: u64,
    log_level: u32,
    log_size: u32,
    log_buf: u64,
    kern_version: u32,
    prog_flags: u32,
}

const _: () = assert!(size_of::<BpfProgLoadAttrPrefix>() == 48);

/// Minimum `size` for `BPF_OBJ_ATTR` covering fields through `file_flags`
/// (Linux `union bpf_attr` obj_attr prefix).
const BPF_OBJ_ATTR_MIN_SIZE: usize = size_of::<BpfObjAttrPrefix>();

#[repr(C)]
#[derive(Clone, Copy, UserRead)]
struct BpfObjAttrPrefix {
    pathname: u64,
    bpf_fd: u32,
    file_flags: u32,
}

const _: () = assert!(size_of::<BpfObjAttrPrefix>() == 16);

/// Minimum `size` for `BPF_PROG_TEST_RUN` covering fields through `duration`.
const BPF_PROG_TEST_RUN_MIN_ATTR_SIZE: usize = size_of::<BpfProgTestRunAttrPrefix>();

#[repr(C)]
#[derive(Clone, Copy, UserRead)]
struct BpfProgTestRunAttrPrefix {
    prog_fd: u32,
    retval: u32,
    data_size_in: u32,
    data_size_out: u32,
    data_in: u64,
    data_out: u64,
    repeat: u32,
    #[expect(
        clippy::allow_attributes,
        reason = "CG-024-lint-exceptions: Dylint lint is unknown to ordinary Clippy"
    )]
    #[allow(
        unknown_lints,
        unitless_time_integer,
        reason = "CG-011-time-unit-names: Linux UAPI name `union bpf_attr` test-run field \
                  `duration` from `include/uapi/linux/bpf.h`"
    )]
    duration: u32,
}

const _: () = assert!(size_of::<BpfProgTestRunAttrPrefix>() == 40);

/// Minimum `size` for `BPF_OBJ_GET_INFO_BY_FD` (`union bpf_attr info` prefix).
const BPF_OBJ_GET_INFO_BY_FD_MIN_ATTR_SIZE: usize = size_of::<BpfObjInfoAttrPrefix>();

#[repr(C)]
#[derive(Clone, Copy, UserRead)]
struct BpfObjInfoAttrPrefix {
    bpf_fd: u32,
    info_len: u32,
    info: u64,
}

const _: () = assert!(size_of::<BpfObjInfoAttrPrefix>() == 16);

const BPF_PROG_INFO_PREFIX_SIZE: usize = 24;
const BPF_PROG_INFO_TYPE_OFFSET: usize = 0;
const BPF_PROG_INFO_XLATED_PROG_LEN_OFFSET: usize = 20;

/// Returns whether loading `prog_type` additionally requires
/// `CAP_NET_ADMIN` or `CAP_SYS_ADMIN`.
///
/// This mirrors Linux `is_net_admin_prog_type()`. The check is kept separate
/// from `bpf_capable()` so a network administrator can load the program types
/// that attach to network and cgroup hooks without holding `CAP_BPF`.
fn is_net_admin_prog_type(prog_type: u32) -> bool {
    matches!(
        prog_type,
        BPF_PROG_TYPE_SCHED_CLS
            | BPF_PROG_TYPE_SCHED_ACT
            | BPF_PROG_TYPE_XDP
            | BPF_PROG_TYPE_LWT_IN
            | BPF_PROG_TYPE_LWT_OUT
            | BPF_PROG_TYPE_LWT_XMIT
            | BPF_PROG_TYPE_LWT_SEG6LOCAL
            | BPF_PROG_TYPE_SK_SKB
            | BPF_PROG_TYPE_SK_MSG
            | BPF_PROG_TYPE_FLOW_DISSECTOR
            | BPF_PROG_TYPE_CGROUP_DEVICE
            | BPF_PROG_TYPE_CGROUP_SOCK
            | BPF_PROG_TYPE_CGROUP_SOCK_ADDR
            | BPF_PROG_TYPE_CGROUP_SOCKOPT
            | BPF_PROG_TYPE_CGROUP_SYSCTL
            | BPF_PROG_TYPE_SOCK_OPS
            | BPF_PROG_TYPE_EXT
            | BPF_PROG_TYPE_NETFILTER
    )
}

/// Returns whether Linux requires `perfmon_capable()` for this program type.
///
/// Linux's `is_perfmon_prog_type()` covers the tracing/perf program families.
/// `BPF_PROG_TYPE_EXT` is also in Linux's list (and in `is_net_admin_prog_type`),
/// so either gate is enough for it.
fn is_perfmon_prog_type(prog_type: u32) -> bool {
    matches!(
        prog_type,
        BPF_PROG_TYPE_KPROBE
            | BPF_PROG_TYPE_TRACEPOINT
            | BPF_PROG_TYPE_PERF_EVENT
            | BPF_PROG_TYPE_RAW_TRACEPOINT
            | BPF_PROG_TYPE_RAW_TRACEPOINT_WRITABLE
            | BPF_PROG_TYPE_TRACING
            | BPF_PROG_TYPE_LSM
            | BPF_PROG_TYPE_STRUCT_OPS
            | BPF_PROG_TYPE_EXT
    )
}

/// Linux `bpf(cmd, attr, size)` — see `man 2 bpf`.
pub fn sys_bpf(cmd: i32, attr_ptr: usize, size: u32) -> KResult<isize> {
    if cmd < 0 {
        return Err(KError::InvalidInput);
    }
    let cmd_u = cmd as u32;

    // `BPF_PROG_QUERY` is gated by Linux `bpf_net_capable()`
    // (`CAP_NET_ADMIN || CAP_SYS_ADMIN`), not by `bpf_capable()`. Handle it
    // before the general gate so either network authority can inspect the
    // cgroup-device attachments it manages.
    #[cfg(feature = "cgroup2")]
    if cmd_u == BPF_PROG_QUERY {
        return bpf_prog_query(attr_ptr, size).map(|()| 0);
    }

    // `BPF_PROG_ATTACH`/`BPF_PROG_DETACH` check capability per attach type
    // inside the handler: cgroup-device needs `bpf_capable()`, cgroup inet
    // (ingress/egress) needs only `bpf_net_capable()` — Android netd holds
    // `CAP_NET_ADMIN` alone and must attach its trafficcontroller skb programs
    // (G32). Handle them before the general gate.
    #[cfg(feature = "cgroup2")]
    if cmd_u == BPF_PROG_ATTACH {
        return bpf_prog_attach(attr_ptr, size).map(|()| 0);
    }
    #[cfg(feature = "cgroup2")]
    if cmd_u == BPF_PROG_DETACH {
        return bpf_prog_detach(attr_ptr, size).map(|()| 0);
    }

    // Linux does NOT gate these commands behind `bpf_capable()`: they operate
    // on an already-open object fd (permission is the fd's `FMODE_CAN_READ/
    // WRITE`, checked per-command) or resolve a pinned path by inode permission
    // (`BPF_OBJ_GET`). Android `netd` holds only `CAP_NET_ADMIN` (no `CAP_BPF`/
    // `CAP_SYS_ADMIN`) yet must `BPF_OBJ_GET` the bpfloader-pinned maps and
    // lookup/update elements; gating them here made netd's trafficcontroller
    // fail with EPERM and exit, restarting zygote (G32). Handle them before the
    // capability gate, matching kernel/bpf/syscall.c (map_lookup_elem et al.
    // check `map_get_sys_perms`, bpf_obj_get checks the path inode).
    match cmd_u {
        BPF_MAP_LOOKUP_ELEM => return bpf_map_lookup_elem(attr_ptr, size),
        BPF_MAP_UPDATE_ELEM => return bpf_map_update_elem(attr_ptr, size),
        BPF_MAP_DELETE_ELEM => return bpf_map_delete_elem(attr_ptr, size),
        BPF_MAP_GET_NEXT_KEY => return bpf_map_get_next_key(attr_ptr, size),
        BPF_OBJ_GET => return bpf_obj_get(attr_ptr, size),
        BPF_OBJ_GET_INFO_BY_FD => return bpf_obj_get_info_by_fd(attr_ptr, size),
        BPF_PROG_TEST_RUN => return bpf_prog_test_run(attr_ptr, size),
        _ => {}
    }

    // The remaining commands create/load/pin/attach objects and sit behind
    // Linux's `bpf_capable()` gate; this kernel has no unprivileged-bpf
    // configuration.
    let cred = kprocess::current_cred();
    if !cred.has_cap(kcred::CAP_BPF) && !cred.has_sys_admin() {
        return Err(KError::OperationNotPermitted);
    }
    match cmd_u {
        BPF_MAP_CREATE => bpf_map_create(attr_ptr, size),
        BPF_PROG_LOAD => bpf_prog_load(attr_ptr, size),
        BPF_OBJ_PIN => bpf_obj_pin(attr_ptr, size),
        BPF_MAP_FREEZE => bpf_map_freeze(attr_ptr, size),
        #[cfg(feature = "cgroup2")]
        BPF_LINK_CREATE => bpf_link_create(attr_ptr, size),
        BPF_PROG_GET_NEXT_ID => bpf_prog_get_next_id(attr_ptr, size),
        BPF_PROG_GET_FD_BY_ID => bpf_prog_get_fd_by_id(attr_ptr, size),
        _ => {
            debug!("sys_bpf: cmd {cmd} not implemented");
            Err(KError::OperationNotSupported)
        }
    }
}

fn bpf_map_create(attr_ptr: usize, size: u32) -> KResult<isize> {
    if attr_ptr == 0 {
        return Err(KError::InvalidInput);
    }
    if (size as usize) < BPF_MAP_CREATE_MIN_ATTR_SIZE {
        return Err(KError::InvalidInput);
    }

    let attr = UserConstPtr::<BpfMapCreateAttrPrefix>::from(attr_ptr).read_vm()?;
    if !bpffs::is_supported_map_type(attr.map_type) {
        return Err(KError::OperationNotSupported);
    }

    let fd = kprocess::current_files().add_file(
        BpfMap::new_file(
            attr.map_type,
            attr.key_size,
            attr.value_size,
            attr.max_entries,
            attr.map_flags,
            kprocess::current_cred(),
        )?,
        true,
    )?;
    Ok(fd as isize)
}

fn bpf_map_lookup_elem(attr_ptr: usize, size: u32) -> KResult<isize> {
    if attr_ptr == 0 {
        return Err(KError::InvalidInput);
    }
    if (size as usize) < BPF_MAP_LOOKUP_ELEM_MIN_ATTR_SIZE {
        return Err(KError::InvalidInput);
    }

    let attr = UserConstPtr::<BpfMapLookupElemAttrPrefix>::from(attr_ptr).read_vm()?;
    if attr.key == 0 || attr.value == 0 {
        return Err(KError::InvalidInput);
    }

    let map = kprocess::current_files().get_file_private::<BpfMap>(attr.map_fd as _)?;
    let key = UserConstPtr::<u8>::from(attr.key as usize).load_vm_vec(map.key_size() as _)?;
    let mut value = vec![0; map.value_size() as usize];
    map.lookup_elem_bytes(&key, &mut value)?;
    UserPtr::<u8>::from(attr.value as usize).write_vm_slice(&value)?;
    Ok(0)
}

fn bpf_map_update_elem(attr_ptr: usize, size: u32) -> KResult<isize> {
    if attr_ptr == 0 {
        return Err(KError::InvalidInput);
    }
    if (size as usize) < BPF_MAP_UPDATE_ELEM_MIN_ATTR_SIZE {
        return Err(KError::InvalidInput);
    }

    let attr = UserConstPtr::<BpfMapElemAttrPrefix>::from(attr_ptr).read_vm()?;
    if attr.key == 0 || attr.value == 0 {
        return Err(KError::InvalidInput);
    }

    let map = kprocess::current_files().get_file_private::<BpfMap>(attr.map_fd as _)?;
    let key = UserConstPtr::<u8>::from(attr.key as usize).load_vm_vec(map.key_size() as _)?;
    let value = UserConstPtr::<u8>::from(attr.value as usize).load_vm_vec(map.value_size() as _)?;
    map.update_elem_bytes(&key, &value, attr.flags)?;
    Ok(0)
}

fn bpf_map_delete_elem(attr_ptr: usize, size: u32) -> KResult<isize> {
    if attr_ptr == 0 {
        return Err(KError::InvalidInput);
    }
    if (size as usize) < size_of::<BpfMapLookupElemAttrPrefix>() {
        return Err(KError::InvalidInput);
    }
    // delete uses the same {map_fd, _pad, key} prefix as lookup.
    let attr = UserConstPtr::<BpfMapLookupElemAttrPrefix>::from(attr_ptr).read_vm()?;
    if attr.key == 0 {
        return Err(KError::InvalidInput);
    }
    let map = kprocess::current_files().get_file_private::<BpfMap>(attr.map_fd as _)?;
    let key = UserConstPtr::<u8>::from(attr.key as usize).load_vm_vec(map.key_size() as _)?;
    map.delete_elem_bytes(&key)?;
    Ok(0)
}

fn bpf_map_get_next_key(attr_ptr: usize, size: u32) -> KResult<isize> {
    if attr_ptr == 0 {
        return Err(KError::InvalidInput);
    }
    if (size as usize) < BPF_MAP_LOOKUP_ELEM_MIN_ATTR_SIZE {
        return Err(KError::InvalidInput);
    }
    // get_next_key uses {map_fd, _pad, key, next_key}; `key` may be NULL
    // (return the first key). The prefix through `key` matches lookup, and
    // `next_key` occupies the lookup `value` slot.
    let attr = UserConstPtr::<BpfMapLookupElemAttrPrefix>::from(attr_ptr).read_vm()?;
    if attr.value == 0 {
        return Err(KError::InvalidInput);
    }
    let map = kprocess::current_files().get_file_private::<BpfMap>(attr.map_fd as _)?;
    let key_size = map.key_size() as usize;
    let prev = if attr.key == 0 {
        None
    } else {
        Some(UserConstPtr::<u8>::from(attr.key as usize).load_vm_vec(key_size)?)
    };
    let mut next = vec![0u8; key_size];
    map.get_next_key_bytes(prev.as_deref(), &mut next)?;
    UserPtr::<u8>::from(attr.value as usize).write_vm_slice(&next)?;
    Ok(0)
}

fn bpf_map_freeze(attr_ptr: usize, size: u32) -> KResult<isize> {
    if attr_ptr == 0 {
        return Err(KError::InvalidInput);
    }
    if (size as usize) < BPF_MAP_FREEZE_MIN_ATTR_SIZE {
        return Err(KError::InvalidInput);
    }

    let attr = UserConstPtr::<BpfMapFreezeAttrPrefix>::from(attr_ptr).read_vm()?;
    let map = kprocess::current_files().get_file_private::<BpfMap>(attr.map_fd as _)?;
    map.freeze();
    Ok(0)
}

/// `BPF_PROG_LOAD`: copies the instruction bytes and publishes a program
/// object. `BPF_PROG_TYPE_CGROUP_DEVICE` programs skip the map-value binding
/// step (device programs carry no `BPF_PSEUDO_MAP_VALUE` references).
///
/// Requires a current process thread: instructions and license are copied
/// from user memory and the program fd installs into the current files
/// table; the copies may fault and sleep. Never call from IRQ context.
fn bpf_prog_load(attr_ptr: usize, size: u32) -> KResult<isize> {
    if attr_ptr == 0 {
        return Err(KError::InvalidInput);
    }
    if (size as usize) < BPF_PROG_LOAD_MIN_ATTR_SIZE {
        return Err(KError::InvalidInput);
    }

    let prefix = UserConstPtr::<BpfProgLoadAttrPrefix>::from(attr_ptr).read_vm()?;
    let cred = kprocess::current_cred();
    if is_net_admin_prog_type(prefix.prog_type)
        && !cred.has_cap(kcred::CAP_NET_ADMIN)
        && !cred.has_sys_admin()
    {
        return Err(KError::OperationNotPermitted);
    }
    // Linux `perfmon_capable()` admits `CAP_PERFMON || CAP_SYS_ADMIN`; the
    // general `bpf_capable()` entry gate above does not imply it.
    if is_perfmon_prog_type(prefix.prog_type)
        && !cred.has_cap(kcred::CAP_PERFMON)
        && !cred.has_sys_admin()
    {
        return Err(KError::OperationNotPermitted);
    }

    let prog_bytes = (prefix.insn_cnt as usize)
        .checked_mul(8)
        .ok_or(KError::InvalidInput)?;

    let insns = if prog_bytes == 0 {
        Vec::new()
    } else {
        UserConstPtr::<u8>::from(prefix.insns as usize).load_vm_vec(prog_bytes)?
    };
    if prefix.prog_type == BPF_PROG_TYPE_CGROUP_DEVICE {
        // The device controller's programs run inside the kernel on every
        // device access; their instructions are interpreted, so map-value
        // binding (load-time only) does not apply.
        let arc_insns: Arc<[u8]> = Arc::from(insns);
        let fd = kprocess::current_files().add_file(
            BpfProgram::new_file(arc_insns, prefix.prog_type, Arc::from(Vec::new()), cred)?,
            true,
        )?;
        return Ok(fd as isize);
    }

    let map_values = bind_program_map_values(&insns)?;

    let arc_insns: Arc<[u8]> = Arc::from(insns);
    let fd = kprocess::current_files().add_file(
        BpfProgram::new_file(arc_insns, prefix.prog_type, map_values, cred)?,
        true,
    )?;
    Ok(fd as isize)
}

fn bpf_obj_pin(attr_ptr: usize, size: u32) -> KResult<isize> {
    let attr = read_obj_attr(attr_ptr, size)?;
    if attr.file_flags != 0 {
        return Err(KError::InvalidInput);
    }
    let pathname = load_pathname(attr.pathname)?;
    let file = kprocess::current_files().get_file(attr.bpf_fd as _)?;

    let fs_struct = kprocess::current_fs_context();
    let fs = fs_struct.lock();
    let cred = kprocess::current_cred();
    let (parent, name) = Filename::new(pathname.as_str())
        .parent_at(fs.root(), fs.pwd(), LookupIntent::Open, &cred)?
        .into_normal()?;
    // The fd may name a program or a map; pin whichever it carries.
    if let Some(program) = bpffs::program_from_file(&file) {
        bpffs::pin_program(&parent, name.as_str(), program, &cred)?;
    } else if let Some(map) = bpffs::map_from_file(&file) {
        bpffs::pin_map(&parent, name.as_str(), map, &cred)?;
    } else {
        return Err(KError::InvalidInput);
    }
    Ok(0)
}

fn bpf_obj_get(attr_ptr: usize, size: u32) -> KResult<isize> {
    let attr = read_obj_attr(attr_ptr, size)?;
    // Linux accepts BPF_F_RDONLY/BPF_F_WRONLY (BPF_OBJ_FLAG_MASK) to request a
    // read-only/write-only fd; netd's trafficcontroller gets pinned programs
    // with BPF_F_RDONLY. Rejecting any nonzero flag here made it fail EINVAL
    // (G32). The bring-up fd is always read/write; the requested access mode is
    // not enforced (documented limitation).
    if attr.file_flags & !(BPF_F_RDONLY | BPF_F_WRONLY) != 0 {
        return Err(KError::InvalidInput);
    }
    let pathname = load_pathname(attr.pathname)?;

    let fs_struct = kprocess::current_fs_context();
    let fs = fs_struct.lock();
    let cred = kprocess::current_cred();
    let location = Filename::new(pathname.as_str()).lookup_at(
        fs.root(),
        fs.pwd(),
        LookupIntent::Open,
        LookupFlags::follow(),
        &cred,
    )?;
    // A pinned location may hold a program or a map.
    let file = if let Ok(program) = bpffs::program_from_location(&location) {
        program.into_file(cred)?
    } else {
        let map = bpffs::map_from_location(&location)?;
        map.into_file(cred)?
    };
    let fd = kprocess::current_files().add_file(file, true)?;
    Ok(fd as isize)
}

fn bpf_prog_test_run(attr_ptr: usize, size: u32) -> KResult<isize> {
    if attr_ptr == 0 {
        return Err(KError::InvalidInput);
    }
    if (size as usize) < BPF_PROG_TEST_RUN_MIN_ATTR_SIZE {
        return Err(KError::InvalidInput);
    }

    let attr = UserConstPtr::<BpfProgTestRunAttrPrefix>::from(attr_ptr).read_vm()?;
    let program = kprocess::current_files().get_file_private::<BpfProgram>(attr.prog_fd as _)?;
    let mut vm = kbpf::Vm::new();
    for map_value in program.map_values() {
        vm.add_read_only_memory(kbpf::ReadOnlyMemory::map_value(
            map_value.id(),
            map_value.bytes(),
        ));
    }
    let retval = vm.run(program.insns()).map_err(|_| KError::InvalidInput)?;

    UserPtr::<u32>::from(attr_ptr + 4).write_vm(retval as u32)?;
    UserPtr::<u32>::from(attr_ptr + 36).write_vm(0)?;
    Ok(0)
}

fn bpf_obj_get_info_by_fd(attr_ptr: usize, size: u32) -> KResult<isize> {
    if attr_ptr == 0 {
        return Err(KError::InvalidInput);
    }
    if (size as usize) < BPF_OBJ_GET_INFO_BY_FD_MIN_ATTR_SIZE {
        return Err(KError::InvalidInput);
    }

    let attr = UserConstPtr::<BpfObjInfoAttrPrefix>::from(attr_ptr).read_vm()?;
    if attr.info == 0 {
        return Err(KError::InvalidInput);
    }

    let file = kprocess::current_files().get_file(attr.bpf_fd as _)?;
    if let Some(map) = bpffs::map_from_file(&file) {
        // `struct bpf_map_info` prefix: type, id, key_size, value_size,
        // max_entries, map_flags (Linux `include/uapi/linux/bpf.h`).
        let mut info = [0u8; 24];
        info[0..4].copy_from_slice(&map.map_type().to_ne_bytes());
        info[8..12].copy_from_slice(&map.key_size().to_ne_bytes());
        info[12..16].copy_from_slice(&map.value_size().to_ne_bytes());
        info[16..20].copy_from_slice(&map.max_entries().to_ne_bytes());
        info[20..24].copy_from_slice(&map.flags().to_ne_bytes());
        let info_len = (attr.info_len as usize).min(info.len());
        UserPtr::<u8>::from(attr.info as usize).write_vm_slice(&info[..info_len])?;
        UserPtr::<u32>::from(attr_ptr + 4).write_vm(info.len() as u32)?;
        return Ok(0);
    }

    let program = bpffs::program_from_file(&file).ok_or(KError::BadFileDescriptor)?;
    let info_len = (attr.info_len as usize).min(BPF_PROG_INFO_PREFIX_SIZE);
    let mut info = [0u8; BPF_PROG_INFO_PREFIX_SIZE];
    info[BPF_PROG_INFO_TYPE_OFFSET..BPF_PROG_INFO_TYPE_OFFSET + 4]
        .copy_from_slice(&program.prog_type().to_ne_bytes());
    info[BPF_PROG_INFO_XLATED_PROG_LEN_OFFSET..BPF_PROG_INFO_XLATED_PROG_LEN_OFFSET + 4]
        .copy_from_slice(&(program.insns().len() as u32).to_ne_bytes());

    UserPtr::<u8>::from(attr.info as usize).write_vm_slice(&info[..info_len])?;
    UserPtr::<u32>::from(attr_ptr + 4).write_vm(BPF_PROG_INFO_PREFIX_SIZE as u32)?;
    Ok(0)
}

fn read_obj_attr(attr_ptr: usize, size: u32) -> KResult<BpfObjAttrPrefix> {
    if attr_ptr == 0 {
        return Err(KError::InvalidInput);
    }
    if (size as usize) < BPF_OBJ_ATTR_MIN_SIZE {
        return Err(KError::InvalidInput);
    }

    Ok(UserConstPtr::<BpfObjAttrPrefix>::from(attr_ptr).read_vm()?)
}

fn load_pathname(pathname: u64) -> KResult<String> {
    if pathname == 0 {
        return Err(KError::InvalidInput);
    }
    vm_load_string(pathname as *const c_char)
}

fn bind_program_map_values(insns: &[u8]) -> KResult<Arc<[BpfProgramMapValue]>> {
    if !insns.len().is_multiple_of(kbpf::SLOT_SIZE) {
        return Err(KError::InvalidInput);
    }

    let mut values = Vec::<BpfProgramMapValue>::new();
    let slots = insns.len() / kbpf::SLOT_SIZE;
    for slot in 0..slots {
        let off = slot * kbpf::SLOT_SIZE;
        if insns[off] != BPF_LD_DW_IMM
            || ((insns[off + 1] >> 4) & 0x0f) != BPF_PSEUDO_MAP_VALUE_BYTE
        {
            continue;
        }
        if slot + 1 >= slots {
            return Err(KError::InvalidInput);
        }

        let map_fd = i32::from_le_bytes([
            insns[off + 4],
            insns[off + 5],
            insns[off + 6],
            insns[off + 7],
        ]);
        if map_fd < 0 {
            return Err(KError::InvalidInput);
        }
        let map_id = map_fd as u32;
        if values.iter().any(|value| value.id() == map_id) {
            continue;
        }

        let file = kprocess::current_files().get_file(map_fd as _)?;
        let map = bpffs::map_from_file(&file).ok_or(KError::BadFileDescriptor)?;
        values.push(BpfProgramMapValue::new(map_id, map.snapshot_values()));
    }

    Ok(Arc::from(values))
}

#[cfg(feature = "cgroup2")]
/// `union bpf_attr` prefixes for the cgroup-device controller commands
/// (Linux `include/uapi/linux/bpf.h`). `BpfCgroupAttr` serves both
/// `BPF_PROG_ATTACH` and `BPF_PROG_DETACH`; `relative_fd` is the uapi's
/// `relative_fd`/`relative_id` union member.
#[repr(C)]
#[derive(Clone, Copy, UserRead)]
struct BpfCgroupAttr {
    target_fd: i32,
    attach_bpf_fd: i32,
    attach_type: u32,
    attach_flags: u32,
    replace_bpf_fd: i32,
    relative_fd: u32,
    expected_revision: u64,
}
#[cfg(feature = "cgroup2")]
const _: () = assert!(size_of::<BpfCgroupAttr>() == 32);

#[repr(C)]
#[derive(Clone, Copy, UserRead)]
struct BpfLinkCreateAttr {
    prog_fd: i32,
    target_fd: i32,
    attach_type: u32,
    flags: u32,
    /// `attr->link_create.cgroup.relative_fd`: anchor ordering, unmodelled.
    relative_fd: u32,
}
const _: () = assert!(size_of::<BpfLinkCreateAttr>() == 20);

/// `BPF_PROG_QUERY` layout through `query.revision` (Linux's per-cgroup
/// attach revision counter, written as 0). The skipped per-program flag
/// outputs (`prog_attach_flags`, `link_ids`, `link_attach_flags`) keep their
/// offsets so a caller declaring them still gets `revision` at the right
/// address.
#[repr(C)]
#[derive(Clone, Copy, UserRead)]
struct BpfProgQueryAttr {
    target_fd: i32,
    attach_type: u32,
    query_flags: u32,
    /// Output: the attachment's flags (0 for effective queries).
    attach_flags: u32,
    prog_ids: u64,
    /// Input: caller capacity. Output: total count.
    prog_cnt: u32,
    _type_id: u32,
    _prog_attach_flags: u64,
    _link_ids: u64,
    _link_attach_flags: u64,
    /// Output: the cgroup's attach revision (0; revisions are not counted).
    revision: u64,
}
const _: () = assert!(size_of::<BpfProgQueryAttr>() == 64);

/// Copies a `bpf(2)` attribute out of user memory with Linux's bounded
/// semantics: only `min(size, size_of::<T>())` bytes are read and the
/// remaining fields keep their zero value
/// (`copy_from_user(&attr, uattr, min(size, sizeof(attr)))` in
/// `kernel/bpf/syscall.c`). Trailing-garbage rejection (`CHECK_ATTR`) is not
/// implemented: shorter-than-declared or larger-than-modelled inputs are
/// accepted, never misread.
fn read_attr_bounded<T: Copy>(attr_ptr: usize, size: u32) -> KResult<T> {
    let total = size_of::<T>();
    let declared = (size as usize).min(total);
    let mut buf = vec![0u8; total];
    if declared > 0 {
        let copied = UserConstPtr::<u8>::from(attr_ptr).load_vm_vec(declared)?;
        buf[..declared].copy_from_slice(&copied);
    }
    // SAFETY: `T` is a `repr(C)` aggregate of plain integers, so any bit
    // pattern is a valid value and `buf` is exactly `size_of::<T>()` long.
    Ok(unsafe { core::ptr::read_unaligned(buf.as_ptr().cast::<T>()) })
}

#[cfg(feature = "cgroup2")]
fn is_cgroup_device_attach_type(attach_type: u32) -> bool {
    attach_type == BPF_CGROUP_DEVICE_ATTACH_TYPE
}

#[cfg(feature = "cgroup2")]
fn is_cgroup_inet_attach_type(attach_type: u32) -> bool {
    // All cgroup sock/inet attach types the netd trafficcontroller and system
    // server use (ingress/egress, sock_create/ops, bind/connect/post_bind,
    // sendmsg/recvmsg, sysctl, get/setsockopt). cgroup-device (6) has its own
    // store; the non-cgroup types (sk_skb 4/5, sk_msg 7, lirc 16, flow 17) are
    // excluded.
    matches!(
        attach_type,
        0 | 1 | 2 | 3 | 8 | 9 | 10 | 11 | 12 | 13 | 14 | 15 | 18 | 19 | 20 | 21 | 22
    )
}

#[cfg(feature = "cgroup2")]
/// Bring-up cgroup inet (ingress/egress) BPF attachment store.
///
/// Android `netd`'s trafficcontroller attaches `BPF_PROG_TYPE_CGROUP_SKB`
/// programs to the root cgroup's `BPF_CGROUP_INET_INGRESS`/`EGRESS` hooks and
/// queries them via `BPF_PROG_QUERY`. The device-only store rejects those
/// attach types with `EINVAL`, which made trafficcontroller initialization fail
/// and netd exit (restarting zygote, G32). This records the attachments so
/// query/attach/detach succeed; the programs are not actually executed on the
/// packet path (no ingress/egress hook is wired), which is a documented bring-up
/// limitation — traffic accounting is inert, but netd stays up.
mod inet {
    use alloc::{
        collections::BTreeMap,
        sync::{Arc, Weak},
        vec::Vec,
    };

    use bpffs::BpfProgram;
    use kcgroup::Cgroup;
    use kerrno::{KError, KResult};
    use ksync::{Mutex, static_lock};

    struct InetState {
        cgroup: Weak<Cgroup>,
        flags: u32,
        progs: Vec<Arc<BpfProgram>>,
    }

    static_lock! {
        static INET_PROGRAMS: Mutex<BTreeMap<(usize, u32), InetState>> =
            Mutex::new(BTreeMap::new());
    }

    fn key(target: &Arc<Cgroup>, attach_type: u32) -> (usize, u32) {
        (Arc::as_ptr(target) as usize, attach_type)
    }

    pub(super) fn attach(
        target: &Arc<Cgroup>,
        program: &Arc<BpfProgram>,
        attach_type: u32,
        flags: u32,
    ) -> KResult<()> {
        let mut progs = INET_PROGRAMS.lock();
        let entry = progs
            .entry(key(target, attach_type))
            .or_insert_with(|| InetState {
                cgroup: Arc::downgrade(target),
                flags: 0,
                progs: Vec::new(),
            });
        if entry.flags != flags {
            return Err(KError::OperationNotPermitted);
        }
        // BPF_F_ALLOW_MULTI (1) appends; NONE/OVERRIDE replace.
        if flags & 1 == 0 {
            entry.progs.clear();
        } else if entry.progs.iter().any(|p| p.id() == program.id()) {
            return Err(KError::InvalidInput);
        }
        entry.flags = flags;
        entry.progs.push(program.clone());
        Ok(())
    }

    pub(super) fn detach(
        target: &Arc<Cgroup>,
        attach_type: u32,
        prog_id: Option<u32>,
    ) -> KResult<()> {
        let mut progs = INET_PROGRAMS.lock();
        let Some(state) = progs.get_mut(&key(target, attach_type)) else {
            return Err(KError::NotFound);
        };
        match prog_id {
            Some(id) => {
                let before = state.progs.len();
                state.progs.retain(|p| p.id() != id);
                if state.progs.len() == before {
                    return Err(KError::NotFound);
                }
            }
            None => state.progs.clear(),
        }
        Ok(())
    }

    pub(super) fn query(target: &Arc<Cgroup>, attach_type: u32) -> (Vec<u32>, u32) {
        let progs = INET_PROGRAMS.lock();
        match progs.get(&key(target, attach_type)) {
            Some(state) if state.cgroup.strong_count() > 0 => {
                (state.progs.iter().map(|p| p.id()).collect(), state.flags)
            }
            _ => (Vec::new(), 0),
        }
    }
}

#[cfg(feature = "cgroup2")]
/// Resolves a descriptor to a cgroup inet (CGROUP_SKB) program for the
/// ingress/egress hooks. Mirrors `program_from_fd_typed` but accepts the skb
/// program type the trafficcontroller loads.
fn program_from_fd_inet(fd: i32) -> KResult<Arc<BpfProgram>> {
    let file = kprocess::current_files().get_file(fd)?;
    let program = BpfProgram::from_file(&file)
        .or_else(|_| bpffs::program_from_file(&file).ok_or(KError::BadFileDescriptor))?;
    // Accept the cgroup program types attached to the inet/sock hooks: SKB(8),
    // SOCK(9), SOCK_OPS(13), SOCK_ADDR(18), SYSCTL(23), SOCKOPT(25).
    if !matches!(program.prog_type(), 8 | 9 | 13 | 18 | 23 | 25) {
        return Err(KError::InvalidInput);
    }
    Ok(program)
}

#[cfg(feature = "cgroup2")]
/// Resolves a cgroup2 descriptor to its cgroup object.
///
/// Requires a current process thread: the descriptor is looked up in the
/// current files table, which may lock and sleep; never call from IRQ
/// context or with kernel-internal spinlocks held beyond file-table ones.
fn cgroup_for_fd(fd: i32) -> KResult<Arc<kcgroup::Cgroup>> {
    let file = kprocess::current_files().get_file(fd)?;
    cgroup2fs::cgroup_from_file(&file).ok_or(KError::BadFileDescriptor)
}

#[cfg(feature = "cgroup2")]
/// Resolves a descriptor to a device program — Linux's
/// `bpf_prog_get_type(fd, BPF_PROG_TYPE_CGROUP_DEVICE)`: a descriptor for a
/// file that is not a program, or a program of any other type, is
/// `EINVAL`/unresolvable so callers fall back to the NULL-program paths.
///
/// Requires a current process thread (current files table lookup, may sleep).
fn program_from_fd_typed(fd: i32) -> KResult<Arc<BpfProgram>> {
    let file = kprocess::current_files().get_file(fd)?;
    // Accepts both an anonymous program fd and a bpffs-pinned one (the
    // pinned file's private data is the location node, which wraps the
    // program).
    let program = BpfProgram::from_file(&file)
        .or_else(|_| bpffs::program_from_file(&file).ok_or(KError::BadFileDescriptor))?;
    if program.prog_type() != BPF_PROG_TYPE_CGROUP_DEVICE {
        return Err(KError::InvalidInput);
    }
    Ok(program)
}

#[cfg(feature = "cgroup2")]
/// `BPF_PROG_ATTACH`: attaches a loaded device program to a cgroup.
///
/// `attach_flags` selects the attachment mode: `0` (NONE) and
/// `BPF_F_ALLOW_OVERRIDE` replace whatever the cgroup carried,
/// `BPF_F_ALLOW_MULTI` appends. The OVERRIDE/MULTI combination and any other
/// flags are `EINVAL`; `BPF_F_REPLACE`-style replacement (`replace_bpf_fd`)
/// and the `relative_fd`/`expected_revision` ordering inputs are not modelled
/// and are rejected with `EINVAL`.
fn bpf_prog_attach(attr_ptr: usize, size: u32) -> KResult<()> {
    let attr = read_attr_bounded::<BpfCgroupAttr>(attr_ptr, size)?;
    let is_device = is_cgroup_device_attach_type(attr.attach_type);
    let is_inet = is_cgroup_inet_attach_type(attr.attach_type);
    if !is_device && !is_inet {
        return Err(KError::InvalidInput);
    }
    // Linux gates cgroup-device attach by `bpf_capable()` and cgroup inet
    // attach by `bpf_net_capable()`; netd attaches inet programs with only
    // `CAP_NET_ADMIN`.
    let cred = kprocess::current_cred();
    let capable = if is_inet {
        cred.has_cap(kcred::CAP_NET_ADMIN) || cred.has_sys_admin()
    } else {
        cred.has_cap(kcred::CAP_BPF) || cred.has_sys_admin()
    };
    if !capable {
        return Err(KError::OperationNotPermitted);
    }
    if attr.replace_bpf_fd != 0 || attr.relative_fd != 0 || attr.expected_revision != 0 {
        return Err(KError::InvalidInput);
    }
    // `__cgroup_bpf_attach` rejects OVERRIDE+MULTI together and
    // REPLACE without MULTI; the three single values are the legal modes.
    if attr.attach_flags & !(BPF_F_ALLOW_OVERRIDE | BPF_F_ALLOW_MULTI) != 0
        || attr.attach_flags == (BPF_F_ALLOW_OVERRIDE | BPF_F_ALLOW_MULTI)
    {
        return Err(KError::InvalidInput);
    }

    let target = cgroup_for_fd(attr.target_fd)?;
    if is_inet {
        let program = program_from_fd_inet(attr.attach_bpf_fd)?;
        return inet::attach(&target, &program, attr.attach_type, attr.attach_flags);
    }
    let program = program_from_fd_typed(attr.attach_bpf_fd)?;
    device::attach(&target, &program, attr.attach_flags)
}

#[cfg(feature = "cgroup2")]
/// `BPF_PROG_DETACH`: removes device programs from a cgroup.
///
/// Linux's cgroup branch rejects any `attach_flags` or `relative_fd`, then
/// resolves `attach_bpf_fd`: a device-program fd detaches that program (only
/// a direct attachment matches on a multi-attached cgroup), while an fd that
/// does not resolve acts as the NULL-program detach — legacy removal of the
/// single attachment, `EINVAL` in multi mode (`find_detach_entry`). The
/// revision input is not modelled.
fn bpf_prog_detach(attr_ptr: usize, size: u32) -> KResult<()> {
    let attr = read_attr_bounded::<BpfCgroupAttr>(attr_ptr, size)?;
    let is_device = is_cgroup_device_attach_type(attr.attach_type);
    let is_inet = is_cgroup_inet_attach_type(attr.attach_type);
    if !is_device && !is_inet {
        return Err(KError::InvalidInput);
    }
    let cred = kprocess::current_cred();
    let capable = if is_inet {
        cred.has_cap(kcred::CAP_NET_ADMIN) || cred.has_sys_admin()
    } else {
        cred.has_cap(kcred::CAP_BPF) || cred.has_sys_admin()
    };
    if !capable {
        return Err(KError::OperationNotPermitted);
    }
    if attr.attach_flags != 0 || attr.relative_fd != 0 {
        return Err(KError::InvalidInput);
    }
    // Linux resolves the target first (EBADF on a bad fd) and only then
    // answers -ESTALE for a revision mismatch. Revisions are never counted
    // here (QUERY always reports 0), so any nonzero `expected_revision` is
    // a mismatch and always stale.
    let target = cgroup_for_fd(attr.target_fd)?;
    if attr.expected_revision != 0 {
        return Err(KError::Stale);
    }
    if is_inet {
        let prog_id = program_from_fd_inet(attr.attach_bpf_fd)
            .ok()
            .map(|p| p.id());
        return inet::detach(&target, attr.attach_type, prog_id);
    }
    match program_from_fd_typed(attr.attach_bpf_fd) {
        Ok(program) => device::detach(&target, program.id()),
        Err(_) => device::detach_legacy(&target),
    }
}

#[cfg(feature = "cgroup2")]
/// `BPF_LINK_CREATE`: creates a link whose lifetime owns the attachment.
///
/// Requires a current process thread: the cgroup and program fds resolve
/// through the current files table, the link fd installs into it, and the
/// anonymous-inode allocation may sleep; never call from IRQ context or with
/// unrelated kernel locks held.
///
/// The link file owns its attachment: if the fd install fails, the dropped
/// file's release detaches exactly this link's entry by identity, and the
/// original error (for example `EMFILE`) reaches user space unchanged.
fn bpf_link_create(attr_ptr: usize, size: u32) -> KResult<isize> {
    let attr = read_attr_bounded::<BpfLinkCreateAttr>(attr_ptr, size)?;
    if !is_cgroup_device_attach_type(attr.attach_type) {
        return Err(KError::InvalidInput);
    }
    // Linux rejects anchor/insertion flags for cgroup links
    // (`cgroup_bpf_link_create`'s mask check, and `relative_fd` requires
    // `BPF_F_LINK`); ordering is not modelled.
    if attr.flags != 0 || attr.relative_fd != 0 {
        return Err(KError::InvalidInput);
    }

    let target = cgroup_for_fd(attr.target_fd)?;
    let program = program_from_fd_typed(attr.prog_fd)?;

    let file = device::link_file(&target, &program, kprocess::current_cred())?;
    let fd = kprocess::current_files().add_file(file, true)?;
    Ok(fd as isize)
}

#[cfg(feature = "cgroup2")]
/// `BPF_PROG_QUERY`: reports attached (or effective) program ids.
///
/// Mirrors `__cgroup_bpf_query`: `attach_flags` (the recorded mode for a
/// non-effective query, 0 for an effective one) and `revision` are always
/// written back, then `prog_cnt` receives the total. Queries with no capacity, no ids buffer,
/// or an empty result end there (the count-only path libbpf uses); otherwise
/// up to `prog_cnt` ids are copied and a shortfall answers `ENOSPC`.
fn bpf_prog_query(attr_ptr: usize, size: u32) -> KResult<()> {
    let cred = kprocess::current_cred();
    if !cred.has_cap(kcred::CAP_NET_ADMIN) && !cred.has_sys_admin() {
        return Err(KError::OperationNotPermitted);
    }
    let attr = read_attr_bounded::<BpfProgQueryAttr>(attr_ptr, size)?;
    let is_device = is_cgroup_device_attach_type(attr.attach_type);
    let is_inet = is_cgroup_inet_attach_type(attr.attach_type);
    if !is_device && !is_inet {
        return Err(KError::InvalidInput);
    }
    let query_flags = attr.query_flags;
    if query_flags & !BPF_F_QUERY_EFFECTIVE != 0 {
        return Err(KError::InvalidInput);
    }

    let target = cgroup_for_fd(attr.target_fd)?;
    // One controller-lock acquisition for the whole answer: flags and ids
    // describe a single attachment state, not two.
    let (ids, attach_flags) = if is_inet {
        inet::query(&target, attr.attach_type)
    } else {
        device::query(&target, query_flags & BPF_F_QUERY_EFFECTIVE != 0)
    };

    // Linux writes the outputs into the user union regardless of the
    // declared size; `revision` is only produced when the caller declared
    // through the end of it.
    UserPtr::<u32>::from(attr_ptr + offset_of!(BpfProgQueryAttr, attach_flags))
        .write_vm(attach_flags)?;
    UserPtr::<u32>::from(attr_ptr + offset_of!(BpfProgQueryAttr, prog_cnt))
        .write_vm(ids.len() as u32)?;
    if (size as usize) >= size_of::<BpfProgQueryAttr>() {
        UserPtr::<u64>::from(attr_ptr + offset_of!(BpfProgQueryAttr, revision)).write_vm(0)?;
    }
    if attr.prog_cnt == 0 || attr.prog_ids == 0 || ids.is_empty() {
        return Ok(());
    }

    let capacity = attr.prog_cnt as usize;
    let written = ids.len().min(capacity);
    if written > 0 {
        UserPtr::<u32>::from(attr.prog_ids as usize).write_vm_slice(&ids[..written])?;
    }
    if ids.len() > capacity {
        return Err(KError::StorageFull);
    }
    Ok(())
}

/// `BPF_PROG_GET_NEXT_ID`: enumerates live program ids.
fn bpf_prog_get_next_id(attr_ptr: usize, size: u32) -> KResult<isize> {
    if !kprocess::current_cred().has_sys_admin() {
        return Err(KError::OperationNotPermitted);
    }
    let start = read_attr_bounded::<u32>(attr_ptr, size)?;
    if start >= i32::MAX as u32 {
        return Err(KError::InvalidInput);
    }
    let next = BpfProgram::next_id_after(start).ok_or(KError::NotFound)?;
    UserPtr::<u32>::from(attr_ptr + size_of::<u32>()).write_vm(next)?;
    Ok(0)
}

/// `BPF_PROG_GET_FD_BY_ID`: mints a new descriptor for a live program.
///
/// Requires a current process thread: the new descriptor installs into the
/// current files table (may sleep); never call from IRQ context.
fn bpf_prog_get_fd_by_id(attr_ptr: usize, size: u32) -> KResult<isize> {
    if !kprocess::current_cred().has_sys_admin() {
        return Err(KError::OperationNotPermitted);
    }
    let id = read_attr_bounded::<u32>(attr_ptr, size)?;
    let program = BpfProgram::from_id(id)?;
    let fd = kprocess::current_files()
        .add_file(program.clone().into_file(kprocess::current_cred())?, true)?;
    Ok(fd as isize)
}

unittest::path_mod_test!(tests, "../ut-tests/bpf.rs");
