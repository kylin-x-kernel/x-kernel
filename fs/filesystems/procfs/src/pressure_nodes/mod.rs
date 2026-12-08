// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! `/proc/pressure/{memory,cpu,io}` — PSI readouts and pollable stall triggers.
//!
//! The accounting, averaging and trigger state belong to `kpsi`; this module is
//! only the procfs adapter. Each open file description owns at most one trigger
//! (created by writing `some|full <threshold_us> <window_us>`); closing the file
//! or writing a replacement drops the previous trigger and unregisters it.

pub(crate) mod file;
pub(crate) mod root;
