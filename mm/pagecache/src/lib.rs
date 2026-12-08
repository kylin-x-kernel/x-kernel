// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Page-cache storage and algorithms.
//!
//! [`MappingPages`] is an implementation component owned by the VFS inode
//! address space. It is not a second Linux `address_space` analogue and must
//! not be held directly by VMA or open-file runtimes.
#![no_std]

extern crate alloc;

pub mod diag;
mod filemap;
mod folio;
mod folio_batch;
mod invalidate;
mod mapping_pages;
mod readahead;
pub mod reclaim;
mod truncate;
mod writeback;
mod writeback_control;

pub use folio::{Folio, FolioGuard, FolioRead, FolioReadPart, MappedFolio, PinnedFolio};
pub use folio_batch::FolioBatch;
pub use mapping_pages::{CacheResidency, MappingPages};
pub use writeback::{
    OwnedWritebackCompletion, WritebackBatch, WritebackCompletion, WritebackRangeResult,
};
pub use writeback_control::{WritebackControl, WritebackSyncMode};

/// Page index within a mapping.
pub type PageIndex = u64;

unittest::path_mod_test!(pagecache_unittest, "../ut-tests/pagecache_unittest.rs");
