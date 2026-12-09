# NVRC - NVIDIA Runtime Container Init

[![OpenSSF Scorecard](https://api.scorecard.dev/projects/github.com/NVIDIA/nvrc/badge)](https://scorecard.dev/viewer/?uri=github.com/NVIDIA/nvrc)

A minimal init system (PID 1) for ephemeral NVIDIA GPU-enabled VMs running
under Kata Containers. NVRC sets up GPU drivers, configures hardware, spawns
NVIDIA management daemons, and hands off to kata-agent for container
orchestration.

## Design Philosophy

**Fail Fast, Fail Hard**: NVRC is designed for ephemeral confidential VMs where
any configuration failure should immediately terminate the VM. There are no
recovery mechanisms—if GPU initialization fails, the VM powers off. This
"panic-on-failure" approach ensures:

- **Security**: No undefined states in confidential computing environments
- **Simplicity**: No complex error recovery logic to audit
- **Clarity**: If it's running, it's configured correctly

## Architecture

```mermaid
flowchart TD
    Start([NVRC starts as PID 1]) --> PanicHook[Set panic hook<br/>power off VM on panic]
    PanicHook --> MountFS[Mount filesystems<br/>/proc /dev /sys /run /tmp]
    MountFS --> LoopbackUp[Bring up loopback interface]
    LoopbackUp --> InitKernlog[Initialize kernel logging]
    InitKernlog --> PollSyslogOnce[Poll syslog once]
    PollSyslogOnce --> ParseKernel[Parse kernel parameters<br/>/proc/cmdline]
    
    ParseKernel --> DetectMode[Detect mode]
    DetectMode --> ModeSelect{Mode?}
    
    ModeSelect -->|GPUs present| GPUMode[GPU Mode]
    ModeSelect -->|cpu| CPUMode[CPU Mode]
    ModeSelect -->|direct NVSwitch| NVL4Mode[ServiceVM<br/>Direct NVSwitch]
    ModeSelect -->|ConnectX management| NVL5Mode[ServiceVM<br/>ConnectX management]
    
    GPUMode --> GPUSteps[• Load nvidia.ko nvidia-uvm<br/>• Start nvidia-persistenced<br/>• nvidia-smi: lmc lgc pl srs<br/>• nv-hostengine dcgm-exporter<br/>• Generate CDI spec<br/>• Health checks]
    
    CPUMode --> CPUSteps[• Skip GPU initialization]
    
    NVL4Mode --> NVL4Steps["• Load nvidia.ko<br/>• Start fabric-mgr greedy<br/>• No rail policy on A100 (LR10)<br/>• Health checks"]
    
    NVL5Mode --> NVL5Steps[• Load mlx5_ib ib_umad rdma_ucm<br/>• Select management-port GUID<br/>• Start nvlsm<br/>• Start fabric-mgr symmetric<br/>• Health checks]
    
    GPUSteps --> Lockdown
    CPUSteps --> Lockdown
    NVL4Steps --> Lockdown
    NVL5Steps --> Lockdown
    
    Lockdown[Disable kernel module loading<br/>security lockdown]
    Lockdown --> ForkAgent[Fork kata-agent<br/>handoff control to guest agent]
    ForkAgent --> PollSyslog[Poll syslog forever<br/>keep PID 1 alive]
    
    style Start fill:#e1f5ff
    style PollSyslog fill:#e1f5ff
    style GPUMode fill:#c8e6c9
    style CPUMode fill:#fff9c4
    style NVL4Mode fill:#ffccbc
    style NVL5Mode fill:#ffccbc
```

## Hardware discovery

NVRC uses pcilibs-rs so guest startup and kata-device-provisioner share one PCI
classification. NVRC enables the `std` feature for Linux sysfs access.

Assigned device roles choose startup without assuming a full board's GPU or
management-PF count:

| Fabric interface | GPUs present | No GPUs |
| --- | --- | --- |
| None | GPU services | CPU mode |
| Direct NVSwitch | GPU services and FM | ServiceVM with FM |
| ConnectX management PFs | GPU services, NVLSM and FM | ServiceVM with NVLSM and FM |

`pcilibs_rs::platform::discover_topology` lists GPUs of every vendor,
NVSwitches and Mellanox management PFs by PCI class and VPD role; only NVIDIA
GPUs select GPU services. One scan at boot serves the NIC CDI spec and mode
selection, which carries the isolated-GPU decision into the driver load.
PCIe-only GPUs start GPU services without fabric services or an RDMA device
tree. Direct NVSwitch devices select the H100/H200-style FM path; ConnectX
management PFs select the Bx00/Rx00-style RDMA/NVLSM/FM path. GPU device and
subsystem IDs do not influence mode selection, and no SMBIOS or OEM model
mapping is used.

A single GPU with no fabric has no NVLink peer, so its driver loads with
`NVreg_NvLinkDisable=1`. Any other assignment keeps NVLink enabled.

PF visibility can change with firmware and VM assignment, so neither four PFs
nor a marker on every PF is required. `mlx5_ib`, `ib_umad` and `rdma_ucm` are
loaded only when the kernel does not already provide them: a kernel that
builds them in has no module tree for modprobe to resolve them from. Once the
RDMA drivers are up, NVRC reads the InfiniBand class and selects the SM-enabled
ports that belong to those management PFs. It uses the first port in
PCI-address/port order and passes its GUID to both NVLSM and FM.

Discovery is fail-fast. An unreadable PCI attribute, a mixed direct-NVSwitch and
ConnectX topology, or an unreadable or malformed VPD on any Mellanox PF stops
boot rather than silently selecting a mode. This includes ConnectX NICs that are
unrelated to the fabric; only a missing `vpd` attribute is tolerated.

Fabric Manager is started and then waited for on the line it logs when the
fabric is configured; nvidia-persistenced on `Local RPC services initialized`.
Every marker is a syslog line: the guest image sets `LOG_USE_SYSLOG=1` in
`fabricmanager.cfg`, nvidia-persistenced logs there with `--verbose`, and
NVRC's shim forwards `/dev/log` to kmsg. Fabric Manager is ready at
`FM starting NvLink Inband` on direct NVSwitches, where it drives the inband
path itself, and at
``fabric manager state is `3` (configured)`` on ConnectX management PFs, where
the subnet belongs to NVLSM and FM reports its state machine instead. NVLSM is
not waited for on its own: on these systems the subnet manager becomes master
only after Fabric Manager has connected to it and synced partitions, so FM
configured implies NVLSM master, and a wait for NVLSM before FM starts never
ends.

nvidia-imex is waited for on `GPU event successfully subscribed`. NVRC sets
`LOG_USE_SYSLOG=1` in the IMEX runtime config.

## Kernel Parameters

Hardware selects the operating mode. Kernel parameters configure logging and
GPU services; no userspace configuration file is needed for these settings.

### Core Parameters

| Parameter   | Values                                           | Default | Description                                                                                                                         |
| ----------- | ------------------------------------------------ | ------- | ----------------------------------------------------------------------------------------------------------------------------------- |
| `nvrc.log`  | `off`, `error`, `warn`, `info`, `debug`, `trace` | `off`   | Log verbosity level. Also enables `/proc/sys/kernel/printk_devkmsg`.                                                                |

### GPU Configuration

| Parameter        | Values                                  | Default | Description                                                                                        |
| ---------------- | --------------------------------------- | ------- | -------------------------------------------------------------------------------------------------- |
| `nvrc.smi.lgc`   | `<MHz>`                                 | -       | Lock GPU core clocks to fixed frequency. Eliminates thermal throttling for consistent performance. |
| `nvrc.smi.lmc`   | `<MHz>`                                 | -       | Lock memory clocks to fixed frequency. Used alongside lgc for fully deterministic GPU behavior.    |
| `nvrc.smi.pl`    | `<Watts>`                               | -       | Set GPU power limit. Lower values reduce heat/power; higher allows peak performance.               |
| `nvrc.smi.srs`   | `on/off`, `true/false`, `1/0`, `yes/no` | -       | Set the Confidential Computing GPU Ready State after attestation (`nvidia-smi conf-compute -srs`). |
| `nvrc.uvm.tools` | `on/off`, `true/false`, `1/0`, `yes/no` | `false` | Create `/dev/nvidia-uvm-tools` for debugging.                                                      |

`nvrc.uvm.tools=true` (or `1`, `on`, `yes`) creates the tools node after loading
`nvidia-uvm` and before generating the CDI spec. Like the other boolean parameters,
values are case-insensitive; `false`, `0`, `off` and `no` disable creation.
Creation is disabled by default. Bare parameters are ignored, and empty or
unrecognized values disable creation. If repeated, the last assigned value wins.
The node's major comes from the driver's entry in `/proc/devices`; the tools minor
is `1`. This setting is independent of UVM persistence mode and DCGM.

Creation failures, including an existing node, abort boot. When disabled, NVRC
skips setup.

### Daemon Control

| Parameter                   | Values                                  | Default  | Description                                                                                        |
| --------------------------- | --------------------------------------- | -------- | -------------------------------------------------------------------------------------------------- |
| `nvrc.uvm.persistence.mode` | `on/off`, `true/false`, `1/0`, `yes/no` | `true`   | UVM persistence mode keeps unified memory state across CUDA context teardowns.                     |
| `nvrc.dcgm`                 | `on/off`, `true/false`, `1/0`, `yes/no` | `false`  | Enable DCGM (Data Center GPU Manager) for telemetry and health monitoring.                         |
| `nvrc.imex`                 | `on/off`, `true/false`, `1/0`, `yes/no` | `false`  | Start nvidia-imex, needed for NVLink fabric memory on GBx00 and VRx00. Fails if config is missing. |

### CDI specs

Two specs under `/var/run/cdi` let kata-agent resolve the device names the
runtime annotates containers with. `nvidia-ctk cdi generate` writes
`nvidia.yaml` for the GPUs. NVRC writes `nvidia-nic.json` for the VM's ConnectX
functions, PF or VF, Ethernet or InfiniBand: one `nvidia.com/nic=<index>`
device per function in PCI order, the order kata runtime-rs indexes them in,
with the function's `uverbs`, `umad` and `issm` nodes and
`NVIDIA_NIC_<index>=<PCI address>` in the container's environment. `rdma_cm`,
which all functions share, is a spec-level edit, so a container that gets any
of the devices gets it once. The agent cannot create a container whose device
name has no spec, so NVRC writes the spec before it starts the agent. A VM
with a ConnectX function needs `mlx5_ib`, `ib_umad` and `rdma_ucm` built into
the kernel or loadable, whatever its mode: NVRC stops the boot otherwise. This
is temporary: once
`nvidia-ctk cdi generate` has a NIC mode
(NVIDIA/nvidia-container-toolkit#2197), NVRC runs that, as it does for the
GPUs.

### Example Configurations

Mode selection is automatic: assign GPUs for GPU services, or fabric management
devices without GPUs for a ServiceVM.

**GPU with locked clocks for benchmarking:**

```text
nvrc.smi.lgc=1500 nvrc.smi.lmc=5001 nvrc.smi.pl=300
```

**GPU with DCGM monitoring:**

```text
nvrc.dcgm=on nvrc.log=info
```

**Multi-GPU with NVLink:**

```text
nvrc.log=debug
```

**IMEX platforms (GBx00, VRx00):**

```text
nvrc.imex=on
```

`nvidia-ctk cdi generate --mode=imex` writes the IMEX channel spec to
`/var/run/cdi/nvidia-imex.yaml`. A container that uses fabric memory requests
`nvidia.com/imex-channel=0` in addition to its `nvidia.com/gpu` devices.

## Build

NVRC is compiled as a statically-linked musl binary for minimal dependencies.
The compiler version is pinned in `rust-toolchain.toml`; rustup installs it,
musl targets included, on first use. Requires `musl-gcc` (Debian/Ubuntu:
`musl-tools`).

```bash
# x86_64
cargo build --release --target x86_64-unknown-linux-musl

# aarch64
cargo build --release --target aarch64-unknown-linux-musl
```

Release artifacts are built with `./scripts/build-release.sh <target>`, which
additionally remaps machine-specific paths so the binary is byte-reproducible;
see [VERIFY.md](VERIFY.md) for reproducing and verifying a release.

Codegen policy (size optimization, LTO, `panic=abort`) lives in
`[profile.release]` in `Cargo.toml`; `.cargo/config.toml` holds the musl
linker and static-linking flags.

## Testing

```bash
# Unit tests (requires root for some tests)
cargo test

# Coverage (requires llvm-cov and root; CI enforces >=90% lines overall and
# per file, main.rs exempt)
cargo llvm-cov --all-features --workspace --ignore-filename-regex 'src/main\.rs$' --fail-under-lines 90 --fail-under-file-lines 90 -- --include-ignored --test-threads=1

# Fuzzing
cargo +nightly fuzz run kernel_params

# Static analysis
cargo clippy --all-features -- -D warnings
cargo audit
cargo deny check
```

## Security Model

NVRC operates with a defense-in-depth security model appropriate for
confidential computing:

1. **Minimal Attack Surface**: 9 direct dependencies, statically linked
2. **Fail-Fast**: Panic hook powers off VM on any panic (no undefined states)
3. **Read-Only Root**: Root image is read-only by construction, never remounted
4. **Module Lockdown**: Kernel module loading disabled after GPU setup
5. **OOM Protection**: kata-agent protected with OOM score adjustment (-997)
6. **Static Linking**: No dynamic library dependencies to compromise
7. **SLSA L3**: Build provenance and Sigstore artifact signing

### Why Panic Instead of Recover?

In traditional long-running systems, recovering from errors is valuable. In
ephemeral confidential VMs:

- **VM lifetime is seconds/minutes**: Restarting is faster than debugging
  partial failures
- **Confidential computing requires integrity**: Undefined states could leak
  secrets
- **Retries are decided above the VM**: NVRC only powers off the VM; whether
  the pod is started again is decided by the layers above it
- **Simpler audit surface**: No complex recovery logic to verify

## Troubleshooting

### VM powers off immediately

Check kernel logs for panic messages. Common causes:

- Missing NVIDIA drivers in container image
- Invalid kernel parameters (check `/proc/cmdline`)
- Daemon startup failures (check logs with `nvrc.log=debug`)

### GPU not available in container

- Check the detected mode with `nvrc.log=info`; `debug` adds the topology
- Check that GPU is passed through to VM
- Ensure nvidia kernel modules are present
- Verify CDI spec generation succeeded

### DCGM/Fabric Manager not starting

- Enable debug logging: `nvrc.log=debug`
- Check that binaries exist in container image
- Verify configuration files are present (`/etc/dcgm-exporter/`, `/usr/share/nvidia/nvswitch/`)

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for DCO sign-off requirements.

## Verification

See [VERIFY.md](VERIFY.md) for instructions on verifying release artifacts
with Sigstore.

## License

Apache-2.0 - Copyright (c) NVIDIA CORPORATION

## Extension services

Measured extensions may provide foreground services in
`etc/nvrc/services.d/*.conf`. NVRC starts them after GPU setup and before
kata-agent. The filename supplies the service ID; startup order is extension
name followed by filename. Executable paths resolve inside the owning extension.

```text
path=usr/local/bin/my-helper
arg=--socket
arg=/run/my-helper.sock
env.RUST_LOG=info
wait_socket=/run/my-helper.sock
timeout_secs=10
```

Values are literal text after the first `=`; there is no quoting, substitution,
or shell evaluation. Only `arg` may repeat. Empty lines and lines beginning with
`#` are ignored. Unknown or duplicate keys are errors. This format needs no
additional parser dependencies.

A readiness socket is optional. When supplied, it must be a fresh Unix socket
under `/run`, paired with a timeout from 1 to 300 seconds. A helper without a
socket is considered started once it is spawned. All helpers must remain in the
foreground: any startup failure or subsequent exit, including status zero,
requests VM power-off. Services are never restarted. The syslog child watches
Linux process descriptors after NVRC hands PID 1 to kata-agent; it does not
restart helpers. Existing GPU daemon configuration is independent of this path.
