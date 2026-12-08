// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! POSIX memory management syscall implementations.

#![no_std]

#[macro_use]
extern crate klogger;

extern crate alloc;

mod binder_arena;
mod brk;
mod limits;
mod memfd;
mod mincore;
mod mmap;
mod uffd;

pub use self::{binder_arena::*, brk::*, memfd::*, mincore::*, mmap::*, uffd::*};

unittest::path_mod_test!(tests, "../ut-tests/lib.rs");
