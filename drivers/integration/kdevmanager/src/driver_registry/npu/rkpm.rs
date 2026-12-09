// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Rockchip RK3588 power-domain (PMU1) bring-up.
//!
//! NPU registers read as zero until four power domains are up, and the
//! version check that follows is indistinguishable from "wrong hardware"
//! when they are not — so this runs *before* anything touches an NPU window.
//!
//! Deliberately driver-private rather than a framework subsystem. It is ~100
//! lines of EL1 MMIO with a four-entry table, and it is the only consumer
//! today; `core/kclk` is the standing evidence that generalising a Rockchip
//! block before its second consumer costs more than it saves. It moves to a
//! shared home when a second device needs a power domain, not before.

use alloc::vec::Vec;

use super::regs::PmuRegs;

/// NPU power-domain indices, matching [`DOMAINS`].
///
/// The RK3588 device tree lists only `NPUTOP`/`NPU1`/`NPU2` under the NPU
/// node's `power-domains`; `PD_NPU` is their parent and Linux's genpd pulls it
/// in implicitly. Nothing here is a generic power-domain provider, so the
/// parent is powered explicitly — copying the device tree verbatim would leave
/// the island off.
pub(crate) const PD_NPU: usize = 0;
/// NPU bus and logic.
pub(crate) const PD_NPUTOP: usize = 1;
/// NPU core 1.
pub(crate) const PD_NPU1: usize = 2;
/// NPU core 2.
pub(crate) const PD_NPU2: usize = 3;

/// Poll budget for a domain coming up. Upstream Linux polls on the same order.
const MAX_WAIT: usize = 10_000;

/// A power domain that did not come up in time.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PowerTimeout(pub &'static str);

/// One domain's bit positions across the PMU1 registers.
///
/// Sourced from Linux `rk3588_pm_domains[]`. The power bit's *position* is
/// deliberately absent: every domain here is written through the write-mask
/// protocol, so the value written already names the bit. A domain without
/// `pwr_w_mask` would need a read-modify-write path and would bring the
/// position back with it.
struct Domain {
    name: &'static str,
    /// Write-enable mask for the power bit, pre-shifted to the high half.
    pwr_w_mask: u32,
    /// Bit in the PMU status register that is 0 once powered; 0 = consult repair status.
    status_mask: u32,
    /// Bit in the PMU repair-status register that goes 1 when ready; 0 = consult status.
    repair_status_mask: u32,
}

/// The four NPU domains, in power-on order.
static DOMAINS: [Domain; 4] = [
    Domain {
        name: "npu",
        pwr_w_mask: (1 << 1) << 16,
        status_mask: 1 << 1,
        repair_status_mask: 0,
    },
    Domain {
        name: "nputop",
        pwr_w_mask: (1 << 3) << 16,
        status_mask: 0,
        repair_status_mask: 1 << 2,
    },
    Domain {
        name: "npu1",
        pwr_w_mask: (1 << 4) << 16,
        status_mask: 0,
        repair_status_mask: 1 << 3,
    },
    Domain {
        name: "npu2",
        pwr_w_mask: (1 << 5) << 16,
        status_mask: 0,
        repair_status_mask: 1 << 4,
    },
];

/// The PMU1 window, used during probe; the devm mapping outlives this value.
pub(crate) struct PowerDomains {
    regs: PmuRegs,
}

impl PowerDomains {
    /// Takes ownership of the mapped PMU1 window.
    pub(crate) fn new(regs: PmuRegs) -> Self {
        Self { regs }
    }

    /// Powers one domain and waits for it to report ready.
    ///
    /// `id` is one of [`PD_NPU`], [`PD_NPUTOP`], [`PD_NPU1`], [`PD_NPU2`].
    pub(crate) fn power_on(&self, id: usize) -> Result<(), PowerTimeout> {
        let domain = DOMAINS
            .get(id)
            .ok_or(PowerTimeout("out-of-range domain index"))?;

        // PMU1 uses a write-mask protocol: the high half of the word enables
        // writes to the corresponding bit of the low half. Clearing the power
        // bit turns the domain *on*, so the whole write is the mask alone.
        self.regs.set_power(domain.pwr_w_mask);

        self.wait_ready(domain)
    }

    /// Powers every NPU domain, in the order the hardware expects.
    ///
    /// Returns the domains that timed out — empty on success. A timeout is
    /// reported to the caller rather than treated as fatal: the domains are
    /// independent, and a later one failing does not un-power an earlier one,
    /// so the caller can still try the version check and let the hardware say
    /// whether it came up.
    pub(crate) fn power_on_npu(&self) -> Vec<&'static str> {
        let mut timed_out = Vec::new();
        for id in [PD_NPU, PD_NPUTOP, PD_NPU1, PD_NPU2] {
            if let Err(PowerTimeout(_)) = self.power_on(id) {
                timed_out.push(DOMAINS[id].name);
            }
        }
        timed_out
    }

    /// Polls a domain until it reports ready or the budget runs out.
    ///
    /// Two readiness shapes exist in the table and neither is universal, so
    /// the choice is per-domain rather than per-call.
    fn wait_ready(&self, domain: &Domain) -> Result<(), PowerTimeout> {
        if domain.repair_status_mask != 0 {
            for _ in 0..MAX_WAIT {
                if self.regs.repair_status() & domain.repair_status_mask != 0 {
                    return Ok(());
                }
            }
            return Err(PowerTimeout(domain.name));
        }

        if domain.status_mask != 0 {
            for _ in 0..MAX_WAIT {
                if self.regs.status() & domain.status_mask == 0 {
                    return Ok(());
                }
            }
            return Err(PowerTimeout(domain.name));
        }

        // Neither signal is wired for this domain: there is nothing to wait on.
        Ok(())
    }
}

impl core::fmt::Debug for PowerDomains {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PowerDomains").finish_non_exhaustive()
    }
}
