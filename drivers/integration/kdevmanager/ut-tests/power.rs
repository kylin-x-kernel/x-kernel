// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

use alloc::vec;
use core::sync::atomic::{AtomicBool, Ordering};

use kdevice::{
    BoxedDriver, BusTypeId, DeviceDriver, DeviceId, DeviceKind, DeviceMatcher, DriverId,
    NeverMatcher,
};
use kspin::SpinNoIrq;
use unittest::def_test;

use super::*;

struct TestDriver {
    number: u8,
    must_fail: Arc<AtomicBool>,
    visits: Arc<SpinNoIrq<Vec<u8>>>,
}

impl DeviceDriver for TestDriver {
    type Data = ();
    fn name(&self) -> &'static str {
        "pm-owned-fixture"
    }

    fn device_kind(&self) -> DeviceKind {
        DeviceKind::Char
    }

    fn bus_types(&self) -> &'static [BusTypeId] {
        &[]
    }

    fn matcher(&self) -> &dyn DeviceMatcher {
        &NeverMatcher
    }

    fn probe_device(&self, _: &kdevice::ProbeContext<'_>) -> DriverResult<()> {
        Ok(())
    }

    fn supports_suspend(&self) -> bool {
        true
    }

    fn suspend(&self, _: &kdevice::PmContext<'_>, _: Option<&mut ()>) -> DriverResult<()> {
        self.visits.lock().push(self.number);
        if self.number == 2 && self.must_fail.load(Ordering::Relaxed) {
            Err(DriverError::ResourceBusy)
        } else {
            Ok(())
        }
    }

    fn resume(&self, _: &kdevice::PmContext<'_>, _: Option<&mut ()>) -> DriverResult<()> {
        self.visits.lock().push(self.number + 10);
        Ok(())
    }
}

#[def_test]
fn failed_device_prefix_recovers_before_a_complete_retry() {
    let visits = Arc::new(SpinNoIrq::new(Vec::with_capacity(12)));
    let must_fail = Arc::new(AtomicBool::new(true));
    let devices = (1..=3)
        .map(|number| {
            let device = Arc::new(DeviceObject::new_bound_for_test(
                DeviceId::new(number as u64),
                DeviceKind::Char,
            ));
            Participant {
                binding: device.binding_ref().unwrap(),
                device,
                driver: Arc::new(DriverObject::new(
                    DriverId::new(0),
                    BoxedDriver::new(TestDriver {
                        number,
                        must_fail: must_fail.clone(),
                        visits: visits.clone(),
                    }),
                )),
                depth: 0,
            }
        })
        .collect();
    let mut power = PowerDevices {
        devices,
        pci: vec![],
        config: None,
        suspended: 0,
        pci_suspended: 0,
    };
    assert!(matches!(
        power.suspend_for_system_sleep(),
        Err(DriverError::ResourceBusy)
    ));
    assert!(matches!(
        power.suspend_for_system_sleep(),
        Err(DriverError::ResourceBusy)
    ));
    power.resume().unwrap();
    assert_eq!(&*visits.lock(), &[1, 2, 11]);
    visits.lock().clear();
    must_fail.store(false, Ordering::Relaxed);
    power.suspend_for_system_sleep().unwrap().resume().unwrap();
    power.resume().unwrap();
    assert_eq!(&*visits.lock(), &[1, 2, 3, 13, 12, 11]);
}

struct SnapshotDriver {
    name: &'static str,
    matcher: kdevice::CompatibleAliasMatcher,
}

impl DeviceDriver for SnapshotDriver {
    type Data = ();
    fn name(&self) -> &'static str {
        self.name
    }
    fn device_kind(&self) -> DeviceKind {
        DeviceKind::Char
    }
    fn bus_types(&self) -> &'static [BusTypeId] {
        &[BusTypeId::PLATFORM]
    }
    fn matcher(&self) -> &dyn DeviceMatcher {
        &self.matcher
    }
    fn probe_device(&self, _ctx: &kdevice::ProbeContext<'_>) -> DriverResult<()> {
        Ok(())
    }
    fn supports_suspend(&self) -> bool {
        true
    }
    fn suspend(&self, _: &kdevice::PmContext<'_>, _: Option<&mut ()>) -> DriverResult<()> {
        Ok(())
    }
    fn resume(&self, _: &kdevice::PmContext<'_>, _: Option<&mut ()>) -> DriverResult<()> {
        Ok(())
    }
}

fn snapshot_desc(bus: &kdevice::BusInstance, location: u16, alias: &'static str) -> kdevice::DeviceDesc {
    kdevice::device_desc_add(kdevice::DeviceDescSpec {
        bus_id: bus.id(),
        parent: None,
        location: kdevice::DeviceLocation::PlatformStatic { id: location },
        origin: kdevice::DiscoveryOrigin::PlatformStatic,
        identity: DeviceIdentity::Platform(kdevice::PlatformIdentity {
            alias: Some(alias),
            firmware_id: None,
        }),
        transport: None,
        resources: kdevice::ResourceSet::new(),
        dma: None,
        intx: None,
        firmware_node: None,
    })
    .unwrap()
}

#[def_test(serial)]
fn power_snapshot_holds_device_refs() {
    // B32/C4: `prepare` must build its participants from the strong Arc
    // device snapshot alone. The shape half pins "no find_device re-query":
    // the shipped source of `PowerDevices::prepare` may not call the registry
    // id lookup at all. The behavioral half pins "refs stay valid": objects
    // captured through the snapshot remain usable after the device leaves
    // the Active binding.
    const POWER_SRC: &str = include_str!("../src/power.rs");
    let body_start = POWER_SRC
        .find("pub fn prepare()")
        .expect("prepare exists in the shipped source");
    let brace_at = POWER_SRC[body_start..]
        .find('{')
        .map(|offset| body_start + offset)
        .expect("prepare has a body");
    let mut depth = 0usize;
    let mut body_end = POWER_SRC.len();
    for (offset, ch) in POWER_SRC[brace_at..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    body_end = brace_at + offset + 1;
                    break;
                }
            }
            _ => {}
        }
    }
    let prepare_body = &POWER_SRC[brace_at..body_end];
    assert!(
        !prepare_body.contains("find_device("),
        "C4: prepare must not re-query ids through find_device"
    );

    let (_bus_type, bus) = kdevice::reset_and_setup_platform_bus_for_tests("power-snapshot-bus");
    let driver = kdevice::register_driver_object(kdevice::BoxedDriver::new(SnapshotDriver {
        name: "pm-snapshot-a",
        matcher: kdevice::CompatibleAliasMatcher("pm-snapshot-a"),
    }));
    let first = snapshot_desc(&bus, 0x9001, "pm-snapshot-a");
    let second = snapshot_desc(&bus, 0x9002, "pm-snapshot-a");
    assert_eq!(
        kdevice::probe_device_desc(first.id()).unwrap(),
        kdevice::ProbeOutcome::Activated
    );
    assert_eq!(
        kdevice::probe_device_desc(second.id()).unwrap(),
        kdevice::ProbeOutcome::Activated
    );

    let snapshot = kdevice::live_device_objects();
    let held: Vec<Arc<DeviceObject>> = snapshot
        .iter()
        .filter(|device| device.record_snapshot().driver_id == Some(driver.id()))
        .cloned()
        .collect();
    assert_eq!(held.len(), 2, "both bound devices must be in the snapshot");

    let power = PowerDevices::prepare().expect("fixture profile is suspendable");
    assert_eq!(power.devices.len(), 2);
    for participant in &power.devices {
        assert!(
            held.iter().any(|device| Arc::ptr_eq(device, &participant.device)),
            "participants must be the snapshot objects, not re-queried ids"
        );
    }

    let removed = held[0].id();
    let survivor = held[1].id();
    kdevice::remove_device_managed(removed).unwrap();
    // Strong refs in the snapshot and in `power` keep both objects usable
    // after one device left its binding.
    assert_eq!(held[0].record_snapshot().driver_id, None);
    assert_ne!(held[0].state(), kdevice::DeviceState::Active);
    assert_eq!(held[1].state(), kdevice::DeviceState::Active);
    assert_eq!(survivor, held[1].id());
    let after = kdevice::live_device_objects();
    assert!(
        after.iter().any(|device| Arc::ptr_eq(device, &held[1])),
        "the surviving object must be the same strong reference"
    );

    kdevice::remove_device_managed(survivor).unwrap();
}
