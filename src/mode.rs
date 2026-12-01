// SPDX-License-Identifier: Apache-2.0
// Copyright (c) NVIDIA CORPORATION

//! Selects what NVRC starts from the devices assigned to the VM, not from a
//! fixed device count.

use crate::macros::ResultExt;
use crate::modprobe::NvLink;
use log::{debug, info};
use pcilibs_rs::{
    nvlink::NVIDIA,
    platform::{self, FabricInterface, NvSwitchGeneration, Topology},
    Sysfs,
};
use std::num::NonZeroUsize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fabric {
    DirectNvSwitch,
    ConnectX,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Mode {
    Cpu,
    Gpu {
        fabric: Option<Fabric>,
        /// NVIDIA GPUs assigned to this VM.
        gpus: NonZeroUsize,
    },
    ServiceVm(Fabric),
}

impl Mode {
    /// How nvidia.ko is loaded, or `None` when the mode does not use it. It
    /// drives GPUs and direct NVSwitches; ConnectX management PFs use the RDMA
    /// drivers. A single GPU with no fabric has no NVLink peer.
    pub fn nvidia_driver(&self) -> Option<NvLink> {
        match self {
            Mode::Cpu | Mode::ServiceVm(Fabric::ConnectX) => None,
            Mode::Gpu { fabric: None, gpus } if gpus.get() == 1 => Some(NvLink::Disabled),
            Mode::Gpu { .. } | Mode::ServiceVm(Fabric::DirectNvSwitch) => Some(NvLink::Enabled),
        }
    }
}

/// Scans the VM's PCI devices once. Mode selection and the management port
/// lookup both use the result.
pub fn discover(sysfs: &Sysfs) -> Topology {
    platform::discover_topology(sysfs).or_panic("discover PCI topology")
}

pub fn select(topology: &Topology) -> Mode {
    debug!("topology: {topology:?}");
    let fabric = match topology.fabric_interface() {
        FabricInterface::None => None,
        FabricInterface::DirectNvSwitch => Some(Fabric::DirectNvSwitch),
        FabricInterface::ConnectX => Some(Fabric::ConnectX),
        FabricInterface::Mixed => panic!("mixed direct NVSwitch and ConnectX management topology"),
    };

    let gpus = NonZeroUsize::new(topology.gpus_by_vendor(Some(NVIDIA)).count());
    let mode = match (gpus, fabric) {
        (None, None) => Mode::Cpu,
        (None, Some(fabric)) => Mode::ServiceVm(fabric),
        (Some(gpus), fabric) => Mode::Gpu { fabric, gpus },
    };
    info!("mode: {mode:?}");
    mode
}

/// The generation of the VM's direct NVSwitches. Fabric Manager is
/// configured per generation.
pub fn direct_switch_generation(topology: &Topology) -> NvSwitchGeneration {
    topology.switch_generation().unwrap_or_else(|| {
        panic!(
            "direct NVSwitches of no single known generation: {:x?}",
            topology.switches
        )
    })
}

/// The GUID of the port NVLSM and FM use: the first SM-enabled port of a
/// management PF, ordered by PCI address and then port number. Call it after
/// the RDMA drivers are loaded, because the ports do not exist before that.
pub fn management_port_guid(topology: &Topology, sysfs: &Sysfs) -> String {
    let ports = topology
        .management_ports(sysfs)
        .or_panic("discover NVLink management ports");
    let port = ports
        .first()
        .expect("ConnectX fabric management requires an SM-enabled management port");
    let guid = port.guid_string();
    debug!(
        "{} {} port {}: GUID {guid}",
        port.pci_bdf, port.ib_device, port.port
    );
    guid
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::add_ib_port;
    use pcilibs_rs::testfs::{fake, Fake, A100_NVSWITCH, H100_NVSWITCH};
    use rstest::rstest;
    use std::fs;

    fn detect(sysfs: &Sysfs) -> Mode {
        select(&discover(sysfs))
    }

    fn guid(f: &Fake) -> String {
        management_port_guid(&discover(&f.sysfs), &f.sysfs)
    }

    fn gpu(fabric: Option<Fabric>, gpus: usize) -> Mode {
        Mode::Gpu {
            fabric,
            gpus: NonZeroUsize::new(gpus).unwrap(),
        }
    }

    // Mode selection reads vendor and class only; the device IDs are examples.
    fn add_gpu(f: &Fake, bdf: &str) {
        f.add_pci_device(bdf, NVIDIA as u16, 0x2330, 0x030200, None);
    }

    fn add_switch(f: &Fake, bdf: &str) {
        f.add_pci_device(bdf, NVIDIA as u16, 0x22a3, 0x068000, None);
    }

    #[rstest]
    #[case(0, 0, 0, Mode::Cpu)]
    #[case(1, 0, 0, gpu(None, 1))]
    #[case(2, 0, 0, gpu(None, 2))]
    #[case(8, 0, 0, gpu(None, 8))]
    #[case(0, 4, 0, Mode::ServiceVm(Fabric::DirectNvSwitch))]
    #[case(8, 4, 0, gpu(Some(Fabric::DirectNvSwitch), 8))]
    #[case(8, 6, 0, gpu(Some(Fabric::DirectNvSwitch), 8))]
    #[case(0, 1, 0, Mode::ServiceVm(Fabric::DirectNvSwitch))]
    #[case(1, 1, 0, gpu(Some(Fabric::DirectNvSwitch), 1))]
    #[case(2, 2, 0, gpu(Some(Fabric::DirectNvSwitch), 2))]
    #[case(0, 0, 1, Mode::ServiceVm(Fabric::ConnectX))]
    #[case(0, 0, 2, Mode::ServiceVm(Fabric::ConnectX))]
    #[case(0, 0, 4, Mode::ServiceVm(Fabric::ConnectX))]
    #[case(0, 0, 6, Mode::ServiceVm(Fabric::ConnectX))]
    #[case(8, 0, 2, gpu(Some(Fabric::ConnectX), 8))]
    #[case(8, 0, 4, gpu(Some(Fabric::ConnectX), 8))]
    #[case(1, 0, 1, gpu(Some(Fabric::ConnectX), 1))]
    fn assigned_devices_select_the_mode(
        #[case] gpus: usize,
        #[case] switches: usize,
        #[case] management_pfs: usize,
        #[case] expected: Mode,
    ) {
        let f = fake();
        for i in 0..gpus {
            add_gpu(&f, &format!("0000:01:{i:02x}.0"));
        }
        for i in 0..switches {
            add_switch(&f, &format!("0000:02:{i:02x}.0"));
        }
        for i in 0..management_pfs {
            f.add_connectx(&format!("0000:03:00.{i}"), i % 2 == 0);
        }
        assert_eq!(detect(&f.sysfs), expected);
    }

    #[rstest]
    #[case::hgx_a100(A100_NVSWITCH, NvSwitchGeneration::Lr10)]
    #[case::hgx_h100(H100_NVSWITCH, NvSwitchGeneration::Ls10)]
    fn direct_switch_generation_follows_the_device_id(
        #[case] device: u16,
        #[case] generation: NvSwitchGeneration,
    ) {
        let f = fake();
        for i in 0..6 {
            f.add_nvswitch(&format!("0000:02:{i:02x}.0"), device);
        }
        assert_eq!(direct_switch_generation(&discover(&f.sysfs)), generation);
    }

    #[test]
    #[should_panic(expected = "direct NVSwitches of no single known generation")]
    fn unlisted_switch_id_stops_the_boot() {
        let f = fake();
        f.add_nvswitch("0000:02:00.0", 0x1234);
        direct_switch_generation(&discover(&f.sysfs));
    }

    #[test]
    fn ordinary_nic_does_not_select_fabric_services() {
        let f = fake();
        f.add_connectx("0000:03:00.0", false);
        assert_eq!(detect(&f.sysfs), Mode::Cpu);
    }

    // The guest sees the host's VPD, but QEMU puts each passed-through PF in
    // its own slot. An unmarked sibling PF therefore never shares a slot with
    // a marked PF, and the marked PFs alone must select the fabric.
    #[test]
    fn guest_layout_with_one_pf_per_slot_selects_connectx() {
        let f = fake();
        for (i, marked) in [true, true, false, false].into_iter().enumerate() {
            f.add_connectx(&format!("0000:{:02x}:00.0", 5 + i), marked);
        }
        assert_eq!(detect(&f.sysfs), Mode::ServiceVm(Fabric::ConnectX));
        add_gpu(&f, "0000:09:00.0");
        assert_eq!(detect(&f.sysfs), gpu(Some(Fabric::ConnectX), 1));
    }

    #[rstest]
    #[case(Mode::Cpu, None)]
    #[case(gpu(None, 1), Some(NvLink::Disabled))]
    #[case(gpu(None, 2), Some(NvLink::Enabled))]
    #[case(gpu(Some(Fabric::DirectNvSwitch), 1), Some(NvLink::Enabled))]
    #[case(gpu(Some(Fabric::ConnectX), 1), Some(NvLink::Enabled))]
    #[case(Mode::ServiceVm(Fabric::DirectNvSwitch), Some(NvLink::Enabled))]
    #[case(Mode::ServiceVm(Fabric::ConnectX), None)]
    fn nvidia_driver_load_per_mode(#[case] mode: Mode, #[case] nvidia_driver: Option<NvLink>) {
        assert_eq!(mode.nvidia_driver(), nvidia_driver);
    }

    #[test]
    fn other_vendors_display_functions_do_not_select_gpu_services() {
        let f = fake();
        f.add_pci_device("0000:01:00.0", 0x1002, 0x2330, 0x030000, None);
        assert_eq!(detect(&f.sysfs), Mode::Cpu);
        add_gpu(&f, "0000:02:00.0");
        assert_eq!(detect(&f.sysfs), gpu(None, 1));
    }

    #[test]
    #[should_panic(expected = "mixed direct NVSwitch and ConnectX")]
    fn mixed_interfaces_are_rejected() {
        let f = fake();
        add_switch(&f, "0000:02:00.0");
        f.add_connectx("0000:03:00.0", true);
        detect(&f.sysfs);
    }

    #[test]
    #[should_panic(expected = "discover PCI topology")]
    fn incomplete_scan_cannot_select_cpu_mode() {
        let f = fake();
        f.add_device("0000:01:00.0", None);
        detect(&f.sysfs);
    }

    #[test]
    #[should_panic(expected = "discover PCI topology")]
    fn malformed_vpd_stops_the_boot() {
        let f = fake();
        f.add_connectx("0000:03:00.0", true);
        fs::write(f.device("0000:03:00.0").join("vpd"), [0x90]).unwrap();
        detect(&f.sysfs);
    }

    #[test]
    fn management_port_is_the_first_sm_enabled_port_of_a_management_pf() {
        let f = fake();
        // An ordinary NIC with an SM-enabled port on the lowest address.
        f.add_connectx("0000:01:00.0", false);
        f.add_infiniband("mlx5_0", "0000:01:00.0", "1: CA", "");
        add_ib_port(&f, "mlx5_0", 1, "0x0", "fe80::9");
        f.add_connectx("0000:05:00.0", true);
        f.add_infiniband("mlx5_1", "0000:05:00.0", "1: CA", "");
        add_ib_port(&f, "mlx5_1", 1, "0x0", "fe80::5");
        f.add_connectx("0000:03:00.0", true);
        f.add_infiniband("mlx5_2", "0000:03:00.0", "1: CA", "");
        // SM disabled on the first port of the lowest management PF.
        add_ib_port(&f, "mlx5_2", 1, "0x400", "fe80::2");
        add_ib_port(&f, "mlx5_2", 2, "0x0", "fe80::3");
        assert_eq!(guid(&f), "0x0000000000000003");
    }

    #[test]
    #[should_panic(expected = "SM-enabled management port")]
    fn sm_disabled_ports_cannot_start_nvlsm() {
        let f = fake();
        f.add_connectx("0000:05:00.0", true);
        f.add_infiniband("mlx5_0", "0000:05:00.0", "1: CA", "");
        add_ib_port(&f, "mlx5_0", 1, "0x400", "fe80::5");
        guid(&f);
    }

    #[test]
    #[should_panic(expected = "discover NVLink management ports")]
    fn missing_rdma_tree_is_an_error_not_an_empty_fabric() {
        let f = fake();
        f.add_connectx("0000:05:00.0", true);
        guid(&f);
    }
}
