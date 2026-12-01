use crate::execute::foreground;
use crate::gpu_extension;
use log::debug;
use std::path::Path;

const MODPROBE: &str = "/sbin/modprobe";

/// Whether nvidia.ko brings up NVLink. A GPU without an NVLink peer loads the
/// driver with NVLink disabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NvLink {
    Enabled,
    Disabled,
}

impl NvLink {
    fn module_params(self) -> &'static [&'static str] {
        match self {
            NvLink::Enabled => &[],
            NvLink::Disabled => &["NVreg_NvLinkDisable=1"],
        }
    }
}

pub fn load(module: &str) {
    run(module, &[])
}

/// Creates IMEX channel 0 when nvidia.ko loads. The driver creates no IMEX
/// channel by default. Without one, CUDA fabric memory calls fail with
/// insufficient permission.
const IMEX_CHANNEL0: &str = "NVreg_CreateImexChannel0=1";

pub fn load_nvidia(nvlink: NvLink, imex: bool) {
    run("nvidia", &nvidia_params(nvlink, imex))
}

/// A GPU's NVLink peers can be in other VMs of the IMEX domain. With IMEX, a
/// lone GPU keeps NVLink enabled.
fn nvidia_params(nvlink: NvLink, imex: bool) -> Vec<&'static str> {
    if imex {
        return vec![IMEX_CHANNEL0];
    }
    nvlink.module_params().to_vec()
}

/// For drivers that may be built into the kernel. modprobe fails for those
/// when the image has no module tree, so the load is skipped when `marker`
/// exists: a sysfs node that the driver creates, built in or loaded.
fn load_unless_present(module: &str, marker: &Path) {
    if marker.exists() {
        debug!("{module}: {} exists, not loading", marker.display());
        return;
    }
    run(module, &[])
}

/// The RDMA drivers a ConnectX function needs, each with the sysfs node that
/// shows it is present. mlx5_ib creates the InfiniBand device, ib_umad the MAD
/// devices, and rdma_ucm /dev/infiniband/rdma_cm. A workload cannot load
/// rdma_ucm itself after the module lockdown.
const RDMA_DRIVERS: [(&str, &str); 3] = [
    ("mlx5_ib", "bus/auxiliary/drivers/mlx5_ib.rdma"),
    ("ib_umad", "class/infiniband_mad"),
    ("rdma_ucm", "class/misc/rdma_cm"),
];

/// Loading a driver creates the functions' sysfs nodes before modprobe
/// returns, so they can be read right after this call.
pub fn load_rdma(sysfs: &Path) {
    RDMA_DRIVERS
        .iter()
        .for_each(|(module, marker)| load_unless_present(module, &sysfs.join(marker)));
}

/// The GPU extension supplies modules matching its userspace driver stack.
fn run(module: &str, params: &[&str]) {
    let dirname = gpu_extension::modprobe_dirname(module);
    let args = build_args(module, dirname.as_deref(), params);
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    foreground(MODPROBE, &arg_refs);
}

fn build_args(module: &str, dirname: Option<&str>, params: &[&str]) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(dir) = dirname {
        args.push("--dirname".to_owned());
        args.push(dir.to_owned());
    }
    args.push(module.to_owned());
    args.extend(params.iter().map(|param| (*param).to_owned()));
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::require_root;
    use serial_test::serial;
    use std::panic;

    // Kernel module loading must be serialized - parallel modprobe
    // calls can race and cause spurious failures.

    #[test]
    #[cfg_attr(
        miri,
        ignore = "root-gated: require_root re-execs the test binary via sudo, which miri cannot emulate"
    )]
    #[cfg_attr(not(miri), serial)]
    fn test_load_loop() {
        require_root();
        load("loop");
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "root-gated: require_root re-execs the test binary via sudo, which miri cannot emulate"
    )]
    #[cfg_attr(not(miri), serial)]
    fn test_load_nonexistent() {
        require_root();
        let result = panic::catch_unwind(|| {
            load("nonexistent_module_xyz123");
        });
        assert!(result.is_err());
    }

    // === build_args ===

    #[test]
    fn test_build_args_plain() {
        assert_eq!(build_args("erofs", None, &[]), vec!["erofs"]);
    }

    #[test]
    fn present_marker_skips_modprobe() {
        let tmpdir = tempfile::tempdir().unwrap();
        load_unless_present("nvrc-no-such-module", tmpdir.path());
    }

    #[test]
    fn present_rdma_drivers_are_not_loaded() {
        let sysfs = tempfile::tempdir().unwrap();
        RDMA_DRIVERS
            .iter()
            .for_each(|(_, marker)| std::fs::create_dir_all(sysfs.path().join(marker)).unwrap());
        load_rdma(sysfs.path());
    }

    #[test]
    #[cfg_attr(miri, ignore = "miri cannot emulate process spawn")]
    #[cfg_attr(not(miri), serial)]
    #[should_panic(expected = "modprobe")]
    fn missing_marker_loads_the_module() {
        let tmpdir = tempfile::tempdir().unwrap();
        let marker = tmpdir.path().join("absent");
        load_unless_present("nvrc-no-such-module", &marker);
    }

    #[test]
    fn test_build_args_nvlink_disabled() {
        assert_eq!(
            build_args("nvidia", None, NvLink::Disabled.module_params()),
            vec!["nvidia", "NVreg_NvLinkDisable=1"]
        );
    }

    #[test]
    fn test_build_args_extension_dirname() {
        assert_eq!(
            build_args(
                "nvidia",
                Some(gpu_extension::ROOT),
                NvLink::Enabled.module_params()
            ),
            vec!["--dirname", gpu_extension::ROOT, "nvidia"]
        );
    }

    #[test]
    fn test_build_args_extension_dirname_nvlink_disabled() {
        assert_eq!(
            build_args(
                "nvidia",
                Some(gpu_extension::ROOT),
                NvLink::Disabled.module_params()
            ),
            vec![
                "--dirname",
                gpu_extension::ROOT,
                "nvidia",
                "NVreg_NvLinkDisable=1"
            ]
        );
    }

    #[test]
    fn test_nvidia_params_create_imex_channel0_only_with_imex() {
        assert!(nvidia_params(NvLink::Enabled, false).is_empty());
        assert_eq!(nvidia_params(NvLink::Enabled, true), [IMEX_CHANNEL0]);
    }

    #[test]
    fn test_nvidia_params_imex_keeps_nvlink_on_a_lone_gpu() {
        assert_eq!(
            nvidia_params(NvLink::Disabled, false),
            ["NVreg_NvLinkDisable=1"]
        );
        assert_eq!(nvidia_params(NvLink::Disabled, true), [IMEX_CHANNEL0]);
    }
}
