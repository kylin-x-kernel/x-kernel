// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

use std::{alloc::Layout, ptr::NonNull};

pub(super) struct MemoryPool {
    ptr: NonNull<u8>,
    layout: Layout,
}

impl MemoryPool {
    pub(super) fn new(size: usize) -> Self {
        let layout = Layout::from_size_align(size, 4096).unwrap();
        // SAFETY: benchmark callers request a nonzero pool with valid page alignment.
        let ptr = NonNull::new(unsafe { std::alloc::alloc_zeroed(layout) }).unwrap();
        Self { ptr, layout }
    }

    pub(super) fn as_slice(&mut self) -> &mut [u8] {
        // SAFETY: the pool owns the initialized allocation, and exclusive self
        // access prevents another live slice until this borrow ends.
        unsafe { core::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.layout.size()) }
    }
}

impl Drop for MemoryPool {
    fn drop(&mut self) {
        // SAFETY: all borrowed slices have ended, and the pointer and layout
        // are the original allocation pair still owned by this pool.
        unsafe { std::alloc::dealloc(self.ptr.as_ptr(), self.layout) };
    }
}
