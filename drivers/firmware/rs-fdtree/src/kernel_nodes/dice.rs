// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Kylin Dice

use crate::{FdtNode, RegIter};

/// Represents the node with interrupt-controller property
#[derive(Clone, Copy, Debug)]
pub struct Dice<'b, 'a> {
    pub(crate) node: FdtNode<'b, 'a>,
}

impl<'b, 'a: 'b> Dice<'b, 'a> {
    /// Returns the structure offset of the DICE node.
    ///
    /// Only the fwnode backend compares a node offset against a stored identity,
    /// so the accessor shares that feature gate: without it the method has no
    /// caller and the host lane reports it as dead code.
    #[cfg(feature = "fwnode")]
    pub(crate) fn node_offset(&self) -> u32 {
        self.node.offset()
    }

    /// Returns an iterator over all of the available memory regions
    pub fn regions(&self) -> Option<RegIter<'a>> {
        self.node.reg()
    }
}
