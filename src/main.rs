// SPDX-License-Identifier: Apache-2.0
// Copyright (c) NVIDIA CORPORATION

use ::NVRC::daemon::{FmFabric, FABRIC_MODE_FULL, FABRIC_MODE_SHARED};
use ::NVRC::kata_agent::{self, SYSLOG_POLL_FOREVER as POLL_FOREVER};
use ::NVRC::mode::{Fabric, Mode};
use ::NVRC::nvrc::NVRC;
use ::NVRC::toolkit::{nvidia_ctk_cdi, nvidia_ctk_imex_cdi};
use ::NVRC::{
    gpu_extension, guest_extension_image, hash, init, kmsg, lockdown, mode, modprobe, mount, net,
    nic_cdi, syslog,
};
use log::info;
use pcilibs_rs::platform::Topology;
use pcilibs_rs::{Sysfs, SYSFS};
use std::path::Path;

/// VMs with GPU passthrough need driver setup, clock tuning, and monitoring
/// daemons before workloads can use the GPU. A fabric assigned alongside the
/// GPUs starts its services first, in full-passthrough mode.
fn mode_gpu(init: &mut NVRC, fabric: Option<Fabric>, topology: &Topology) {
    modprobe::load("nvidia-uvm");
    init.setup_uvm_tools();

    if let Some(fabric) = fabric {
        start_fabric(init, fabric, FABRIC_MODE_FULL, topology);
    }

    init.nv_imex();
    init.nvidia_persistenced();

    init.nvidia_smi_lmc();
    init.nvidia_smi_lgc();
    init.nvidia_smi_pl();

    init.nv_hostengine();
    init.dcgm_exporter();
    nvidia_ctk_cdi();
    if init.imex_enabled {
        nvidia_ctk_imex_cdi();
    }
    init.nvidia_smi_srs();
    init.health_checks();
}

/// Starts the services of the assigned NVLink fabric. Direct NVSwitches are
/// driven by the NVIDIA driver, which is already loaded, and need only Fabric
/// Manager. ConnectX management PFs need NVLSM first and then Fabric Manager,
/// both on the GUID of the management port.
fn start_fabric(init: &mut NVRC, fabric: Fabric, fabric_mode: u8, topology: &Topology) {
    match fabric {
        Fabric::DirectNvSwitch => {
            let generation = mode::direct_switch_generation(topology);
            init.nv_fabricmanager(FmFabric::DirectNvSwitch(generation), fabric_mode)
        }
        Fabric::ConnectX => {
            // A port has a GUID only after the RDMA drivers have registered
            // the management PFs.
            modprobe::load_rdma(Path::new(SYSFS));
            let guid = mode::management_port_guid(topology, &Sysfs::default());
            init.nv_nvlsm(&guid);
            init.health_checks();
            init.nv_fabricmanager(FmFabric::ConnectX { port_guid: &guid }, fabric_mode);
        }
    }
    init.health_checks();
}

fn main() {
    init::as_pid1();

    lockdown::set_panic_hook();
    let mut init = NVRC::default();
    mount::setup();
    net::loopback_up();
    kmsg::kernlog_setup();
    syslog::poll();
    init.process_kernel_params(None);
    hash::self_exe();

    // Before disable_modules_loading() so dm-verity/erofs modules can still load.
    let extensions = guest_extension_image::mount_all();

    // Expose gpu-extension libs/firmware before any driver load. No-op if absent.
    gpu_extension::setup();

    let topology = mode::discover(&Sysfs::default());

    // A NIC can be assigned to any VM, so this runs whatever the mode.
    nic_cdi::write_spec(&topology);

    let mode = mode::select(&topology);
    if let Some(nvlink) = mode.nvidia_driver() {
        modprobe::load_nvidia(nvlink, init.imex_enabled);
    }
    match mode {
        Mode::Cpu => info!("executing cpu mode"),
        Mode::Gpu { fabric, .. } => mode_gpu(&mut init, fabric, &topology),
        // A Service VM has no GPU: only the fabric services run.
        Mode::ServiceVm(fabric) => start_fabric(&mut init, fabric, FABRIC_MODE_SHARED, &topology),
    }

    let service_exits = ::NVRC::extension_services::start(&mut init, &extensions)
        .expect("start extension services");
    init.health_checks();

    lockdown::disable_modules_loading();
    kata_agent::fork_agent_with_services(POLL_FOREVER, &service_exits);
}
