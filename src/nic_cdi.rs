// SPDX-License-Identifier: Apache-2.0
// Copyright (c) NVIDIA CORPORATION

//! Writes the CDI spec for the VM's ConnectX functions.
//!
//! kata runtime-rs annotates each ConnectX function it passes through as
//! `nvidia.com/nic=<index>`, numbered in guest PCI order. kata-agent needs a
//! spec under `/var/run/cdi` that defines those names before it creates the
//! container, and nothing else writes one. This module is temporary: when
//! `nvidia-ctk cdi generate` has a NIC mode
//! (NVIDIA/nvidia-container-toolkit#2197), NVRC runs that command instead, as
//! it does for the GPU spec. The index counts all ConnectX functions of the
//! VM. The runtime counts per container, so the two match only when one
//! container holds all of them.

use std::fs;
use std::path::Path;

use log::info;
use pcilibs_rs::platform::{vendor::MELLANOX, Topology};
use pcilibs_rs::{Sysfs, INFINIBAND_DEV_DIR, SYSFS};

use crate::macros::ResultExt;
use crate::modprobe;

const DIR: &str = "/var/run/cdi";
const FILE: &str = "nvidia-nic.json";
const KIND: &str = "nvidia.com/nic";
/// The version tested with kata-agent. Device names that start with a digit
/// need CDI 0.5.0 and nothing else in the spec needs a newer version, so a
/// newer agent reads it unchanged.
const CDI_VERSION: &str = "0.6.0";

/// One device of the spec: a PCI function and the names of its RDMA character
/// devices under [`INFINIBAND_DEV_DIR`].
struct Function {
    bdf: String,
    nodes: Vec<String>,
}

/// Writes the spec if the VM has ConnectX functions, and does nothing
/// otherwise. It creates `/var/run/cdi`, so it must run before `nvidia-ctk`
/// writes the GPU spec there.
pub fn write_spec(topology: &Topology) {
    let load_rdma = || modprobe::load_rdma(Path::new(SYSFS));
    write(&Sysfs::default(), topology, Path::new(DIR), load_rdma);
}

/// Writes `<dir>/nvidia-nic.json`. `load_rdma` is a parameter so that tests
/// can create the nodes in the fake sysfs. It runs before the nodes are read,
/// because loading the drivers creates them. `dir` must not exist yet: on a
/// fresh boot nothing has written there.
fn write(sysfs: &Sysfs, topology: &Topology, dir: &Path, load_rdma: impl FnOnce()) {
    let bdfs = connectx_functions(topology);
    if bdfs.is_empty() {
        return;
    }
    load_rdma();
    let functions: Vec<Function> = bdfs
        .into_iter()
        .map(|bdf| Function {
            nodes: rdma_nodes(sysfs, &bdf),
            bdf,
        })
        .collect();
    let spec = nic_spec(&functions);
    let path = dir.join(FILE);
    fs::create_dir(dir).or_panic(format_args!("create {}", dir.display()));
    fs::write(&path, spec).or_panic(format_args!("write {}", path.display()));
    let devices = functions.len();
    info!("cdi: {devices} {KIND} device(s) in {}", path.display());
}

/// The PCI addresses of the VM's ConnectX functions in PCI order, which is
/// also the order runtime-rs numbers them in. pcilibs-rs defines a network
/// function as PCI base class 0x02: Ethernet or InfiniBand, PF or VF.
fn connectx_functions(topology: &Topology) -> Vec<String> {
    topology
        .network_functions
        .iter()
        .filter(|function| function.vendor == MELLANOX)
        .map(|function| function.bdf.clone())
        .collect()
}

/// The spec text: one device per function, named by the function's index.
/// Every device sets its PCI address in the environment, because CDI rejects
/// a device without edits and a function with RDMA off has no nodes. The
/// address also tells the container which function the device is. `rdma_cm`
/// is shared by all functions, so it is a spec-level edit.
fn nic_spec(functions: &[Function]) -> String {
    let node = |name: &str| format!("{{\"path\": \"{INFINIBAND_DEV_DIR}/{name}\"}}");
    let devices: Vec<String> = functions
        .iter()
        .enumerate()
        .map(|(index, function)| {
            let mut edits = vec![format!(
                "\"env\": [\"NVIDIA_NIC_{index}={}\"]",
                function.bdf
            )];
            if !function.nodes.is_empty() {
                let nodes: Vec<String> = function.nodes.iter().map(|name| node(name)).collect();
                edits.push(format!("\"deviceNodes\": [{}]", nodes.join(", ")));
            }
            format!(
                "    {{\"name\": \"{index}\", \"containerEdits\": {{{}}}}}",
                edits.join(", ")
            )
        })
        .collect();
    format!(
        "{{\n  \"cdiVersion\": \"{CDI_VERSION}\",\n  \"kind\": \"{KIND}\",\n  \"containerEdits\": {{\"deviceNodes\": [{}]}},\n  \"devices\": [\n{}\n  ]\n}}\n",
        node("rdma_cm"),
        devices.join(",\n")
    )
}

/// The sorted names of the function's `uverbs<N>`, `umad<N>` and `issm<N>`
/// devices. Empty when the function has no InfiniBand device, for example an
/// Ethernet function with RDMA off. Class entries without `ibdev`, such as
/// `abi_version`, are skipped.
fn rdma_nodes(sysfs: &Sysfs, bdf: &str) -> Vec<String> {
    let ibdevs = names(&sysfs.infiniband(), |path| {
        fs::read_link(path.join("device"))
            .ok()
            .and_then(|target| target.file_name().map(|name| name == bdf))
            .unwrap_or(false)
    });
    let mut nodes: Vec<String> = [sysfs.infiniband_verbs(), sysfs.infiniband_mad()]
        .iter()
        .flat_map(|class| {
            names(class, |path| {
                fs::read_to_string(path.join("ibdev"))
                    .map(|text| ibdevs.iter().any(|ibdev| ibdev == text.trim()))
                    .unwrap_or(false)
            })
        })
        .collect();
    nodes.sort();
    nodes
}

/// The names of the entries in a sysfs class directory for which `keep`
/// returns true.
fn names(class: &Path, keep: impl Fn(&Path) -> bool) -> Vec<String> {
    fs::read_dir(class)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| keep(path))
        .filter_map(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pcilibs_rs::platform::discover_topology;
    use pcilibs_rs::testfs::{fake, Fake};
    use serde_json::{json, Value};

    const IB_PF: &str = "0000:01:00.0";
    const ETH_VF: &str = "0000:05:00.0";

    fn add_mellanox(f: &Fake, bdf: &str, class: u32) {
        f.add_pci_device(bdf, MELLANOX as u16, 0x1021, class, None);
    }

    fn topology(f: &Fake) -> Topology {
        discover_topology(&f.sysfs).unwrap()
    }

    fn nic(bdf: &str, nodes: &[&str]) -> Function {
        Function {
            bdf: bdf.to_owned(),
            nodes: nodes.iter().map(|node| (*node).to_owned()).collect(),
        }
    }

    fn parsed(spec: &str) -> Value {
        serde_json::from_str(spec).unwrap()
    }

    #[test]
    fn connectx_functions_are_mellanox_network_functions_in_pci_order() {
        let f = fake();
        add_mellanox(&f, ETH_VF, 0x020000);
        add_mellanox(&f, IB_PF, 0x020700);
        f.add_pci_device("0000:03:00.0", 0x8086, 0x1572, 0x020000, None); // another vendor's NIC
        add_mellanox(&f, "0000:04:00.0", 0x060400); // a Mellanox bridge
        assert_eq!(
            connectx_functions(&topology(&f)),
            vec![IB_PF.to_owned(), ETH_VF.to_owned()]
        );
    }

    #[test]
    fn rdma_nodes_belong_to_the_function() {
        let f = fake();
        f.add_infiniband("mlx5_0", IB_PF, "1: CA", "");
        f.add_infiniband_verbs("uverbs0", "mlx5_0", "231:192");
        f.add_infiniband_mad("umad0", "mlx5_0");
        f.add_infiniband_mad("issm0", "mlx5_0");
        f.add_infiniband("mlx5_1", ETH_VF, "1: CA", "");
        f.add_infiniband_verbs("uverbs1", "mlx5_1", "231:193");
        fs::write(f.sysfs.infiniband_verbs().join("abi_version"), "6\n").unwrap();
        assert_eq!(
            rdma_nodes(&f.sysfs, IB_PF),
            vec!["issm0".to_owned(), "umad0".to_owned(), "uverbs0".to_owned()]
        );
        assert_eq!(rdma_nodes(&f.sysfs, ETH_VF), vec!["uverbs1".to_owned()]);
        assert!(rdma_nodes(&f.sysfs, "0000:07:00.0").is_empty());
    }

    #[test]
    fn empty_topology_writes_nothing() {
        write_spec(&Topology::default());
    }

    #[test]
    fn without_connectx_no_spec_and_no_driver_load() {
        let f = fake();
        f.add_pci_device("0000:03:00.0", 0x8086, 0x1572, 0x020000, None);
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("cdi");
        write(&f.sysfs, &topology(&f), &dir, || {
            panic!("loaded the RDMA drivers")
        });
        assert!(!dir.exists());
    }

    #[test]
    fn spec_lists_nodes_registered_by_the_driver_load() {
        let f = fake();
        add_mellanox(&f, IB_PF, 0x020700);
        add_mellanox(&f, ETH_VF, 0x020000);
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("cdi");
        // Loading the drivers creates the function's nodes.
        let load_rdma = || {
            f.add_infiniband("mlx5_0", IB_PF, "1: CA", "");
            f.add_infiniband_verbs("uverbs0", "mlx5_0", "231:192");
        };
        write(&f.sysfs, &topology(&f), &dir, load_rdma);
        assert_eq!(
            fs::read_to_string(dir.join("nvidia-nic.json")).unwrap(),
            nic_spec(&[nic(IB_PF, &["uverbs0"]), nic(ETH_VF, &[])])
        );
    }

    #[test]
    #[should_panic(expected = "create")]
    fn existing_directory_panics() {
        let f = fake();
        add_mellanox(&f, IB_PF, 0x020700);
        let tmp = tempfile::tempdir().unwrap();
        write(&f.sysfs, &topology(&f), tmp.path(), || ());
    }

    #[test]
    fn spec_is_json_with_rdma_cm_once_and_one_device_per_function() {
        let functions = [
            nic(IB_PF, &["issm0", "umad0", "uverbs0"]),
            nic(ETH_VF, &["uverbs1"]),
        ];
        assert_eq!(
            parsed(&nic_spec(&functions)),
            json!({
                "cdiVersion": "0.6.0",
                "kind": "nvidia.com/nic",
                "containerEdits": {"deviceNodes": [{"path": "/dev/infiniband/rdma_cm"}]},
                "devices": [
                    {"name": "0", "containerEdits": {
                        "env": ["NVIDIA_NIC_0=0000:01:00.0"],
                        "deviceNodes": [
                            {"path": "/dev/infiniband/issm0"},
                            {"path": "/dev/infiniband/umad0"},
                            {"path": "/dev/infiniband/uverbs0"},
                        ],
                    }},
                    {"name": "1", "containerEdits": {
                        "env": ["NVIDIA_NIC_1=0000:05:00.0"],
                        "deviceNodes": [{"path": "/dev/infiniband/uverbs1"}],
                    }},
                ],
            })
        );
    }

    #[test]
    fn function_without_rdma_still_gets_a_device() {
        let spec = parsed(&nic_spec(&[nic("0000:02:00.0", &[])]));
        assert_eq!(
            spec["devices"],
            json!([{"name": "0", "containerEdits": {"env": ["NVIDIA_NIC_0=0000:02:00.0"]}}])
        );
    }
}
