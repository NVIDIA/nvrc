// SPDX-License-Identifier: Apache-2.0
// Copyright (c) NVIDIA CORPORATION

use crate::config::update_config_file;
use crate::gpu_extension;
use crate::macros::ResultExt;
use crate::nvrc::NVRC;
use pcilibs_rs::platform::NvSwitchGeneration;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::OnceLock;

/// UVM persistence mode keeps unified memory mappings alive between kernel launches,
/// avoiding expensive page migrations. Enabled by default for ML workloads.
fn persistenced_args(uvm_enabled: bool) -> Vec<&'static str> {
    if uvm_enabled {
        vec!["--verbose", "--uvm-persistence-mode"]
    } else {
        vec!["--verbose"]
    }
}

/// Hostengine needs a service account to avoid running as root, and /tmp as home
/// because the rootfs is read-only after init completes.
fn hostengine_args() -> &'static [&'static str] {
    &["--service-account", "nvidia-dcgm", "--home-dir", "/tmp"]
}

/// Kubernetes mode disables standalone HTTP server (we're behind kata-agent).
/// The collectors file ships with the exporter, so it follows the gpu extension.
fn dcgm_exporter_args() -> &'static [&'static str] {
    static COUNTERS: OnceLock<String> = OnceLock::new();
    static ARGS: OnceLock<Vec<&'static str>> = OnceLock::new();
    ARGS.get_or_init(|| {
        let counters = COUNTERS.get_or_init(|| gpu_extension::path(DCGM_EXPORTER_COUNTERS));
        vec!["-k", "-f", counters.as_str()]
    })
}

const FM_CONFIG: &str = "/usr/share/nvidia/nvswitch/fabricmanager.cfg";
const FM_RUNTIME_CONFIG: &str = "/run/fabricmanager.cfg";
const NVLSM_CONFIG: &str = "/usr/share/nvidia/nvlsm/nvlsm.conf";
const DCGM_EXPORTER_COUNTERS: &str = "/etc/dcgm-exporter/default-counters.csv";
const IMEX_CONFIG: &str = "/etc/nvidia-imex/config.cfg";
const IMEX_NODES_CONFIG: &str = "/etc/nvidia-imex/nodes_config.cfg";
const IMEX_RUNTIME_CONFIG: &str = "/run/nvidia-imex.cfg";
/// nvidia-imex logs this line once the local daemon is ready.
const IMEX_READY: &str = "GPU event successfully subscribed";

/// FABRIC_MODE=0: full GPU passthrough, FM manages NVSwitches directly.
pub const FABRIC_MODE_FULL: u8 = 0;
/// FABRIC_MODE=1: shared NVSwitch virtualization, GPUs in tenant VMs.
pub const FABRIC_MODE_SHARED: u8 = 1;

/// Direct NVSwitches: FM runs the NVLink inband path itself and logs this line.
const FM_READY_NVL4: &str = "FM starting NvLink Inband";
/// ConnectX management PFs: NVLSM runs the subnet, so FM never logs the inband
/// line. It logs its state instead. The state number is part of the text
/// because FM also logs a "global fabric manager state" line with the same
/// words.
const FM_READY_NVL5: &str = "fabric manager state is `3` (configured)";

/// The fabric type Fabric Manager is started for. Direct NVSwitches carry
/// their generation. A ConnectX fabric has a management port GUID, passed to
/// FM and NVLSM with `-g`. Direct NVSwitches have none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FmFabric<'a> {
    DirectNvSwitch(NvSwitchGeneration),
    ConnectX { port_guid: &'a str },
}

impl FmFabric<'_> {
    /// PARTITION_RAIL_POLICY: greedy on third-generation direct NVSwitches
    /// (LS10, NVL4); symmetric on ConnectX management PFs (NVL5), where CC on
    /// Blackwell requires it. None on second-generation direct NVSwitches
    /// (LR10, HGX A100): Fabric Manager exits with status 255 when the key is
    /// set.
    fn rail_policy(&self) -> Option<&'static str> {
        match self {
            FmFabric::DirectNvSwitch(NvSwitchGeneration::Lr10) => None,
            FmFabric::DirectNvSwitch(NvSwitchGeneration::Ls10) => Some("greedy"),
            FmFabric::ConnectX { .. } => Some("symmetric"),
        }
    }

    /// The log line that shows FM has configured the fabric. FM writes it to
    /// syslog only with LOG_USE_SYSLOG=1 in fabricmanager.cfg, which the guest
    /// image sets. NVRC forwards syslog to kmsg.
    fn ready_marker(&self) -> &'static str {
        match self {
            FmFabric::DirectNvSwitch(_) => FM_READY_NVL4,
            FmFabric::ConnectX { .. } => FM_READY_NVL5,
        }
    }
}

fn fabricmanager_args<'a>(fabric: &FmFabric<'a>) -> Vec<&'a str> {
    match fabric {
        FmFabric::DirectNvSwitch(_) => vec!["-c", FM_RUNTIME_CONFIG],
        FmFabric::ConnectX { port_guid } => vec!["-c", FM_RUNTIME_CONFIG, "-g", port_guid],
    }
}

fn nvlsm_args<'a>(config: &'a str, port_guid: &'a str) -> [&'a str; 6] {
    ["-F", config, "-g", port_guid, "-f", "stdout"]
}

/// Configurable path parameters allow testing with /bin/true instead of real
/// NVIDIA binaries that don't exist in the test environment.
impl NVRC {
    /// nvidia-persistenced keeps GPU state warm between container invocations,
    /// reducing cold-start latency. UVM persistence mode enables unified memory
    /// optimizations. Enabled by default since most workloads benefit from it.
    pub fn nvidia_persistenced(&mut self) {
        self.spawn_persistenced(
            "/var/run/nvidia-persistenced",
            &gpu_extension::path("/bin/nvidia-persistenced"),
        );
        self.wait_for_marker("Local RPC services initialized", 600);
    }

    fn spawn_persistenced(&mut self, run_dir: &str, bin: &str) {
        fs::create_dir_all(run_dir).or_panic(format_args!("create_dir_all {run_dir}"));
        gpu_extension::expose_persistenced_run_dir(run_dir);
        let args = persistenced_args(self.uvm_persistence_mode.unwrap_or(true));
        self.spawn_daemon("nvidia-persistenced", bin, &args);
    }

    /// nv-hostengine is the DCGM backend daemon. Only started when DCGM monitoring
    /// is explicitly requested - not needed for basic GPU workloads.
    pub fn nv_hostengine(&mut self) {
        self.spawn_hostengine(&gpu_extension::path("/bin/nv-hostengine"))
    }

    fn spawn_hostengine(&mut self, bin: &str) {
        self.spawn_if_dcgm("nv-hostengine", bin, hostengine_args());
    }

    /// dcgm-exporter exposes GPU metrics for Prometheus. Only started when DCGM
    /// is enabled - adds overhead so disabled by default.
    pub fn dcgm_exporter(&mut self) {
        self.spawn_dcgm_exporter(&gpu_extension::path("/bin/dcgm-exporter"))
    }

    fn spawn_dcgm_exporter(&mut self, bin: &str) {
        self.spawn_if_dcgm("dcgm-exporter", bin, dcgm_exporter_args());
    }

    fn spawn_if_dcgm(&mut self, name: &str, bin: &str, args: &[&str]) {
        if self.dcgm_enabled.unwrap_or(false) {
            self.spawn_daemon(name, bin, args);
        }
    }

    /// Starts nvidia-imex when nvrc.imex is set. CUDA fabric memory on GBx00
    /// and VRx00 platforms requires the IMEX daemon. The config and node list
    /// come from the gpu extension when one is present. The editable runtime
    /// copy of the config stays on the writable /run tmpfs.
    pub fn nv_imex(&mut self) {
        if !self.imex_enabled {
            return;
        }
        let imex_config = gpu_extension::path(IMEX_CONFIG);
        fs::copy(&imex_config, IMEX_RUNTIME_CONFIG)
            .or_panic(format_args!("copy {imex_config} to {IMEX_RUNTIME_CONFIG}"));
        let nodes_config = gpu_extension::path(IMEX_NODES_CONFIG);
        fs::metadata(&nodes_config).or_panic(format_args!("stat {nodes_config}"));
        self.configure_imex(IMEX_RUNTIME_CONFIG, &nodes_config);
        fs::set_permissions(IMEX_RUNTIME_CONFIG, fs::Permissions::from_mode(0o400))
            .or_panic(format_args!("set permissions {IMEX_RUNTIME_CONFIG}"));
        self.start_imex(&gpu_extension::path("/bin/nvidia-imex"));
    }

    fn start_imex(&mut self, bin: &str) {
        self.spawn_daemon("nvidia-imex", bin, &["-c", IMEX_RUNTIME_CONFIG]);
        self.wait_for_marker(IMEX_READY, 120);
    }

    /// DAEMONIZE=0 keeps nvidia-imex in the foreground. The health check then
    /// tracks the process NVRC started. IMEX_NODE_CONFIG_FILE points at the
    /// node list next to the config. LOG_USE_SYSLOG=1 sends the IMEX log to
    /// syslog. NVRC forwards syslog to kmsg, where the readiness wait reads it.
    fn configure_imex(&self, cfg_path: &str, nodes_config: &str) {
        update_config_file(
            cfg_path,
            &[
                ("DAEMONIZE", "0"),
                ("IMEX_NODE_CONFIG_FILE", nodes_config),
                ("LOG_USE_SYSLOG", "1"),
            ],
        );
    }

    /// NVSwitch fabric manager is only needed for multi-GPU NVLink topologies.
    /// Disabled by default since most VMs have single GPUs.
    pub fn nv_fabricmanager(&mut self, fabric: FmFabric, fabric_mode: u8) {
        // The stock config ships in the gpu extension; the editable runtime copy
        // stays on the writable /run tmpfs.
        let fm_config = gpu_extension::path(FM_CONFIG);
        fs::copy(&fm_config, FM_RUNTIME_CONFIG)
            .or_panic(format_args!("copy {fm_config} to {FM_RUNTIME_CONFIG}"));
        self.configure_fabricmanager(FM_RUNTIME_CONFIG, fabric_mode, &fabric);
        fs::set_permissions(FM_RUNTIME_CONFIG, fs::Permissions::from_mode(0o400))
            .or_panic(format_args!("set permissions {FM_RUNTIME_CONFIG}"));
        self.spawn_fabricmanager(&gpu_extension::path("/bin/nv-fabricmanager"), &fabric);
        self.wait_for_marker(fabric.ready_marker(), 120);
    }

    fn spawn_fabricmanager(&mut self, bin: &str, fabric: &FmFabric) {
        self.spawn_daemon("nv-fabricmanager", bin, &fabricmanager_args(fabric));
    }

    /// NVLSM brings up the NVLink subnet on ConnectX management PFs and must
    /// run before FM. NVRC does not wait for it: NVLSM becomes master only
    /// after FM has connected, so the FM ready line covers both.
    pub fn nv_nvlsm(&mut self, port_guid: &str) {
        self.spawn_nvlsm(&gpu_extension::path("/sbin/nvlsm"), port_guid)
    }

    fn spawn_nvlsm(&mut self, bin: &str, port_guid: &str) {
        let nvlsm_config = gpu_extension::path(NVLSM_CONFIG);
        self.spawn_daemon("nvlsm", bin, &nvlsm_args(&nvlsm_config, port_guid));
    }

    /// Write FABRIC_MODE to fabricmanager.cfg, and PARTITION_RAIL_POLICY for a
    /// fabric with a rail policy.
    /// FABRIC_MODE: 0 = bare metal (GPUs local), 1 = service VM (GPUs in tenant VMs)
    fn configure_fabricmanager(&self, cfg_path: &str, fabric_mode: u8, fabric: &FmFabric) {
        let fm = &fabric_mode.to_string();
        let mut updates = vec![("FABRIC_MODE", fm.as_str())];
        if let Some(policy) = fabric.rail_policy() {
            updates.push(("PARTITION_RAIL_POLICY", policy));
        }
        update_config_file(cfg_path, &updates);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::require_root;
    use rstest::rstest;
    use serial_test::serial;
    use tempfile::TempDir;

    const CONNECTX: FmFabric = FmFabric::ConnectX {
        port_guid: "0xdeadbeef",
    };
    const LR10: FmFabric = FmFabric::DirectNvSwitch(NvSwitchGeneration::Lr10);
    const LS10: FmFabric = FmFabric::DirectNvSwitch(NvSwitchGeneration::Ls10);

    // === Args builder tests ===

    #[test]
    fn test_persistenced_args_with_uvm() {
        let args = persistenced_args(true);
        assert_eq!(args, vec!["--verbose", "--uvm-persistence-mode"]);
    }

    #[test]
    fn test_persistenced_args_without_uvm() {
        let args = persistenced_args(false);
        assert_eq!(args, vec!["--verbose"]);
    }

    #[test]
    fn test_hostengine_args() {
        let args = hostengine_args();
        assert_eq!(
            args,
            &["--service-account", "nvidia-dcgm", "--home-dir", "/tmp"]
        );
    }

    #[test]
    fn test_dcgm_exporter_args() {
        let counters = gpu_extension::path(DCGM_EXPORTER_COUNTERS);
        assert_eq!(dcgm_exporter_args(), &["-k", "-f", counters.as_str()]);
    }

    // === Skip path tests ===

    #[test]
    fn test_nv_hostengine_skipped_by_default() {
        // DCGM disabled by default - should be a no-op, no daemon spawned
        let mut nvrc = NVRC::default();
        nvrc.nv_hostengine();
        nvrc.health_checks();
    }

    #[test]
    fn test_nv_imex_skipped_by_default() {
        let mut nvrc = NVRC::default();
        nvrc.nv_imex();
        nvrc.health_checks();
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "root-gated: require_root re-execs the test binary via sudo, which miri cannot emulate"
    )]
    #[cfg_attr(not(miri), serial)]
    fn test_start_imex_waits_for_the_ready_line() {
        use std::io::Write;

        require_root();
        let _ = fs::remove_file(crate::syslog::SYSLOG_FILE_PATH);
        let mut syslog = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(crate::syslog::SYSLOG_FILE_PATH)
            .unwrap();
        writeln!(syslog, "nvidia-imex: [INFO] [tid 1] {IMEX_READY}").unwrap();

        let mut nvrc = NVRC::default();
        nvrc.start_imex("/bin/true");
        nvrc.health_checks();
    }

    #[test]
    #[cfg_attr(miri, ignore = "miri cannot emulate process spawn")]
    fn test_start_imex_fails_when_requested_but_missing() {
        let result = std::panic::catch_unwind(|| {
            NVRC::default().start_imex("/nonexistent/nvidia-imex");
        });
        assert!(result.is_err());
    }

    #[test]
    #[cfg_attr(miri, ignore = "miri does not implement the copy syscalls")]
    fn nv_imex_panics_without_the_stock_config() {
        if std::path::Path::new(&gpu_extension::path(IMEX_CONFIG)).exists() {
            return;
        }
        let err = std::panic::catch_unwind(|| {
            let mut nvrc = NVRC::default();
            nvrc.imex_enabled = true;
            nvrc.nv_imex();
        })
        .unwrap_err();
        assert!(err
            .downcast_ref::<String>()
            .unwrap()
            .contains(IMEX_RUNTIME_CONFIG));
    }

    #[test]
    fn test_configure_imex_runs_in_the_foreground_with_the_node_list() {
        use tempfile::NamedTempFile;

        let tmpfile = NamedTempFile::new().unwrap();
        let path = tmpfile.path().to_str().unwrap();
        fs::write(
            path,
            "DAEMONIZE=1\nSERVER_PORT=50000\nLOG_USE_SYSLOG=0\nIMEX_NODE_CONFIG_FILE=/etc/nvidia-imex/nodes_config.cfg\n",
        )
        .unwrap();

        let nodes = "/run/kata-extensions/gpu/etc/nvidia-imex/nodes_config.cfg";
        NVRC::default().configure_imex(path, nodes);

        let content = fs::read_to_string(path).unwrap();
        assert!(content.contains("DAEMONIZE=0"));
        assert!(content.contains(&format!("IMEX_NODE_CONFIG_FILE={nodes}")));
        assert!(content.contains("LOG_USE_SYSLOG=1"));
        assert!(content.contains("SERVER_PORT=50000"));
        assert!(!content.contains("DAEMONIZE=1"));
        assert!(!content.contains("LOG_USE_SYSLOG=0"));
    }

    #[test]
    fn test_dcgm_exporter_skipped_by_default() {
        let mut nvrc = NVRC::default();
        nvrc.dcgm_exporter();
    }

    #[test]
    #[cfg_attr(miri, ignore = "miri cannot emulate process spawn")]
    fn test_nv_fabricmanager_gpu_mode() {
        use tempfile::NamedTempFile;

        let tmpfile = NamedTempFile::new().unwrap();
        let cfg = tmpfile.path().to_str().unwrap();
        fs::write(cfg, "FABRIC_MODE=0\n").unwrap();

        let mut nvrc = NVRC::default();
        nvrc.configure_fabricmanager(cfg, FABRIC_MODE_FULL, &LS10);
        nvrc.spawn_fabricmanager("/bin/true", &LS10);

        let content = fs::read_to_string(cfg).unwrap();
        assert!(content.contains("FABRIC_MODE=0"));
        nvrc.health_checks();
    }

    #[test]
    #[cfg_attr(miri, ignore = "miri cannot emulate process spawn")]
    fn test_spawn_persistenced_success() {
        let tmpdir = TempDir::new().unwrap();
        let run_dir = tmpdir.path().join("nvidia-persistenced");

        let mut nvrc = NVRC::default();
        nvrc.spawn_persistenced(run_dir.to_str().unwrap(), "/bin/true");

        // Directory should be created
        assert!(run_dir.exists());

        // Daemon should be tracked and exit cleanly
        nvrc.health_checks();
    }

    #[test]
    #[cfg_attr(miri, ignore = "miri cannot emulate process spawn")]
    fn test_spawn_persistenced_uvm_disabled() {
        let tmpdir = TempDir::new().unwrap();
        let run_dir = tmpdir.path().join("nvidia-persistenced");

        let mut nvrc = NVRC::default();
        nvrc.uvm_persistence_mode = Some(false); // Tests the else branch for args
        nvrc.spawn_persistenced(run_dir.to_str().unwrap(), "/bin/true");
    }

    #[test]
    #[cfg_attr(miri, ignore = "miri cannot emulate process spawn")]
    fn test_spawn_hostengine_success() {
        let mut nvrc = NVRC::default();
        nvrc.dcgm_enabled = Some(true);
        nvrc.spawn_hostengine("/bin/true");
        nvrc.health_checks();
    }

    #[test]
    #[cfg_attr(miri, ignore = "miri cannot emulate process spawn")]
    fn test_spawn_dcgm_exporter_success() {
        let mut nvrc = NVRC::default();
        nvrc.dcgm_enabled = Some(true);
        nvrc.spawn_dcgm_exporter("/bin/true");
    }

    #[test]
    #[cfg_attr(miri, ignore = "miri cannot emulate process spawn")]
    fn test_spawn_fabricmanager_success() {
        let mut nvrc = NVRC::default();
        nvrc.spawn_fabricmanager("/bin/true", &LS10);
    }

    #[test]
    #[cfg_attr(miri, ignore = "miri cannot emulate process spawn")]
    fn test_spawn_fabricmanager_with_port_guid() {
        let mut nvrc = NVRC::default();
        nvrc.spawn_fabricmanager("/bin/true", &CONNECTX);
        nvrc.health_checks();
    }

    #[test]
    #[cfg_attr(miri, ignore = "miri cannot emulate process spawn")]
    fn test_spawn_nvlsm_success() {
        let mut nvrc = NVRC::default();
        nvrc.spawn_nvlsm("/bin/true", "0xdeadbeef");
        nvrc.health_checks();
    }

    #[test]
    fn fm_and_nvlsm_get_the_port_guid_with_g() {
        assert_eq!(fabricmanager_args(&LS10), ["-c", FM_RUNTIME_CONFIG]);
        assert_eq!(
            fabricmanager_args(&CONNECTX),
            ["-c", FM_RUNTIME_CONFIG, "-g", "0xdeadbeef"]
        );
        assert_eq!(
            nvlsm_args("/nvlsm.conf", "0xdeadbeef"),
            ["-F", "/nvlsm.conf", "-g", "0xdeadbeef", "-f", "stdout"]
        );
    }

    /// Log lines captured from kmsg on a DGX in Service VM mode, FM 615.71.09.
    const FM_CONFIGURED_LINE: &str = "[   32.323834] NVRC::syslog[1]: Nov  1 02:00:31 nv-fabricmanager: [Nov 01 2026 02:00:31] [INFO] [tid 280] fabric management state monitor detected fabric manager state update; fabric manager state is `3` (configured)\n";
    const FM_OPERATIONAL_LINE: &str = "[   29.1] NVRC::syslog[1]: Nov  1 02:00:28 nv-fabricmanager: [Nov 01 2026 02:00:28] [INFO] [tid 280] global fabric manager state monitor detected global fabric manager state update; global fabric manager state is `1` (operational)\n";
    const SM_MASTER_SEEN_BY_FM_LINE: &str = "[   29.2] NVRC::syslog[1]: Nov  1 02:00:28 nv-fabricmanager: [Nov 01 2026 02:00:28] [INFO] [tid 279] subnet manager state monitor received subnet manager get state response with ok status; subnet manager state is `4` (master)\n";

    // FM on ConnectX management PFs never logs the inband line. NVRC waited
    // for it and timed out after 120 s.
    #[test]
    fn connectx_fabric_waits_for_the_configured_line() {
        let captured = [
            FM_OPERATIONAL_LINE,
            SM_MASTER_SEEN_BY_FM_LINE,
            FM_CONFIGURED_LINE,
        ];
        let inband = LS10.ready_marker();
        assert!(captured.iter().all(|line| !line.contains(inband)));
        let configured = CONNECTX.ready_marker();
        let ready: Vec<&str> = captured
            .into_iter()
            .filter(|line| line.contains(configured))
            .collect();
        assert_eq!(ready, [FM_CONFIGURED_LINE]);
    }

    // The next two tests call the real binary paths. They return early on a
    // host with the gpu extension installed, where they would start a daemon.

    #[test]
    #[cfg_attr(miri, ignore = "miri cannot emulate process spawn")]
    fn nv_nvlsm_panics_without_the_binary() {
        let bin = gpu_extension::path("/sbin/nvlsm");
        if std::path::Path::new(&bin).exists() {
            return;
        }
        let err = std::panic::catch_unwind(|| NVRC::default().nv_nvlsm("0xdeadbeef")).unwrap_err();
        let message = err.downcast_ref::<String>().unwrap();
        assert!(message.starts_with(&format!("start {bin}")), "{message}");
    }

    #[test]
    #[cfg_attr(miri, ignore = "miri does not implement the copy syscalls")]
    fn nv_fabricmanager_panics_without_the_stock_config() {
        if std::path::Path::new(&gpu_extension::path(FM_CONFIG)).exists() {
            return;
        }
        let err =
            std::panic::catch_unwind(|| NVRC::default().nv_fabricmanager(LS10, FABRIC_MODE_SHARED))
                .unwrap_err();
        assert!(err
            .downcast_ref::<String>()
            .unwrap()
            .contains(FM_RUNTIME_CONFIG));
    }

    #[test]
    #[cfg_attr(miri, ignore = "miri cannot emulate process spawn")]
    fn test_spawn_persistenced_binary_not_found() {
        use std::panic;

        let tmpdir = TempDir::new().unwrap();
        let run_dir = tmpdir.path().join("nvidia-persistenced");

        let result = panic::catch_unwind(|| {
            let mut nvrc = NVRC::default();
            nvrc.spawn_persistenced(run_dir.to_str().unwrap(), "/nonexistent/binary");
        });
        assert!(result.is_err());
    }

    #[test]
    fn test_health_checks_empty() {
        let mut nvrc = NVRC::default();
        nvrc.health_checks();
    }

    // === Fabricmanager configuration tests ===

    /// Run configure_fabricmanager over a config seeded with `initial`.
    fn configured(initial: &str, fabric_mode: u8, fabric: FmFabric) -> String {
        use tempfile::NamedTempFile;

        let tmpfile = NamedTempFile::new().unwrap();
        let path = tmpfile.path().to_str().unwrap();
        fs::write(path, initial).unwrap();

        NVRC::default().configure_fabricmanager(path, fabric_mode, &fabric);

        fs::read_to_string(path).unwrap()
    }

    #[rstest]
    #[case::bare_metal_nvl4(FABRIC_MODE_FULL, LS10, "greedy")]
    #[case::bare_metal_nvl5(FABRIC_MODE_FULL, CONNECTX, "symmetric")]
    #[case::servicevm_nvl4(FABRIC_MODE_SHARED, LS10, "greedy")]
    #[case::servicevm_nvl5(FABRIC_MODE_SHARED, CONNECTX, "symmetric")]
    fn test_configure_fabricmanager_writes_mode_and_rail_policy(
        #[case] fabric_mode: u8,
        #[case] fabric: FmFabric,
        #[case] rail_policy: &str,
    ) {
        let content = configured("", fabric_mode, fabric);

        assert!(content.contains(&format!("FABRIC_MODE={fabric_mode}")));
        assert!(content.contains(&format!("PARTITION_RAIL_POLICY={rail_policy}")));
    }

    #[rstest]
    #[case::bare_metal_nvl3(FABRIC_MODE_FULL)]
    #[case::servicevm_nvl3(FABRIC_MODE_SHARED)]
    fn test_configure_fabricmanager_lr10_omits_rail_policy(#[case] fabric_mode: u8) {
        let content = configured("", fabric_mode, LR10);

        assert!(content.contains(&format!("FABRIC_MODE={fabric_mode}")));
        assert!(!content.contains("PARTITION_RAIL_POLICY"));
    }

    #[test]
    fn test_configure_fabricmanager_updates_existing() {
        let content = configured("FABRIC_MODE=0\n", FABRIC_MODE_SHARED, LS10);

        assert!(content.contains("FABRIC_MODE=1"));
        assert_eq!(
            content
                .lines()
                .filter(|l| l.starts_with("FABRIC_MODE="))
                .count(),
            1
        );
    }

    #[test]
    fn test_configure_fabricmanager_preserves_other_config() {
        let content = configured(
            "# Comment\nOTHER_SETTING=value\nFABRIC_MODE=0\n",
            FABRIC_MODE_SHARED,
            LS10,
        );

        assert!(content.contains("# Comment"));
        assert!(content.contains("OTHER_SETTING=value"));
        assert!(content.contains("FABRIC_MODE=1"));
    }
}
