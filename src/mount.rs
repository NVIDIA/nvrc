// SPDX-License-Identifier: Apache-2.0
// Copyright (c) NVIDIA CORPORATION

//! Filesystem setup for the minimal init environment.

use crate::macros::ResultExt;
use nix::mount::MsFlags;
use std::fs;
use std::path::Path;

/// Mount a filesystem. Errors if mount fails.
pub(crate) fn mount(source: &str, target: &str, fstype: &str, flags: MsFlags, data: Option<&str>) {
    nix::mount::mount(Some(source), target, Some(fstype), flags, data)
        .or_panic(format_args!("mount {source} on {target}"));
}

/// Check if a filesystem type is available in the kernel.
pub fn fs_available(filesystems: &str, fstype: &str) -> bool {
    // /proc/filesystems lines: optional "nodev\t" prefix then the fs name.
    // Match the last token exactly so "mp" does not accidentally match "tmpfs".
    !fstype.is_empty()
        && filesystems
            .lines()
            .any(|line| line.split_whitespace().last() == Some(fstype))
}

/// Mount optional filesystem if the fstype is available AND the target exists.
/// Used for securityfs and efivarfs that may not be present on all kernels.
fn mount_optional(filesystems: &str, source: &str, target: &str, fstype: &str, flags: MsFlags) {
    if fs_available(filesystems, fstype) && Path::new(target).exists() {
        mount(source, target, fstype, flags, None);
    }
}

/// Set up the minimal filesystem hierarchy required for GPU initialization.
/// Creates /proc, /sys, /run, /tmp mounts.
/// The kernel mounts devtmpfs on /dev before init runs; symlinks
/// (/dev/stdin, /dev/stdout, /dev/stderr, /dev/fd, /dev/core) are
/// created later by kata-agent.
pub fn setup() {
    setup_at("")
}

/// Internal: setup with configurable root path (for testing with temp directories).
fn setup_at(root: &str) {
    let common = MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC | MsFlags::MS_NODEV | MsFlags::MS_RELATIME;

    mount("proc", &format!("{root}/proc"), "proc", common, None);
    mount("sysfs", &format!("{root}/sys"), "sysfs", common, None);
    mount(
        "run",
        &format!("{root}/run"),
        "tmpfs",
        common,
        Some("mode=0755"),
    );

    let tmp_flags = MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_RELATIME;
    mount("tmpfs", &format!("{root}/tmp"), "tmpfs", tmp_flags, None);

    // Read once for all optional mounts
    let filesystems = fs::read_to_string("/proc/filesystems").unwrap_or_default();

    mount_optional(
        &filesystems,
        "securityfs",
        &format!("{root}/sys/kernel/security"),
        "securityfs",
        common,
    );
    mount_optional(
        &filesystems,
        "configfs",
        &format!("{root}/sys/kernel/config"),
        "configfs",
        common,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::require_root;

    /// Check if a path is an active mountpoint by parsing /proc/self/mountinfo.
    fn is_mountpoint(path: &str) -> bool {
        let mountinfo = fs::read_to_string("/proc/self/mountinfo").unwrap();
        let canonical = fs::canonicalize(path).unwrap();
        let canonical = canonical.to_str().unwrap();
        mountinfo.lines().any(|line| {
            // mountinfo format: fields[4] is the mount point
            let fields: Vec<&str> = line.split_whitespace().collect();
            fields.len() > 4 && fields[4] == canonical
        })
    }

    // === fs_available tests ===

    #[test]
    fn test_fs_available() {
        let filesystems = fs::read_to_string("/proc/filesystems").unwrap();
        assert!(fs_available(&filesystems, "proc"));
        assert!(fs_available(&filesystems, "sysfs"));
        assert!(fs_available(&filesystems, "tmpfs"));
        assert!(!fs_available(&filesystems, "nonexistent_fs"));
    }

    #[test]
    fn test_fs_available_empty() {
        assert!(!fs_available("", "proc"));
        assert!(!fs_available("", "tmpfs"));
    }

    // === mount_optional tests ===

    #[test]
    #[cfg_attr(miri, ignore = "mount/mknod are foreign syscalls miri cannot emulate")]
    fn test_mount_optional_target_not_exists() {
        // When target path doesn't exist, should be no-op
        let filesystems = "nodev tmpfs\n";
        mount_optional(
            filesystems,
            "tmpfs",
            "/nonexistent/path",
            "tmpfs",
            MsFlags::empty(),
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "mount/mknod are foreign syscalls miri cannot emulate")]
    fn test_mount_optional_fs_not_available() {
        use tempfile::TempDir;

        let tmpdir = TempDir::new().unwrap();
        let target = tmpdir.path().join("mount_point");
        fs::create_dir_all(&target).unwrap();

        // Simulate configfs not being in /proc/filesystems
        let filesystems = "nodev tmpfs\nnodev proc\n";
        mount_optional(
            filesystems,
            "configfs",
            target.to_str().unwrap(),
            "configfs",
            MsFlags::empty(),
        );
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "root-gated: require_root re-execs the test binary via sudo, which miri cannot emulate"
    )]
    fn test_mount_optional_success() {
        use nix::mount::umount;
        use tempfile::TempDir;

        require_root();

        let tmpdir = TempDir::new().unwrap();
        let target = tmpdir.path().join("tmpfs_mount");
        fs::create_dir_all(&target).unwrap();

        // Use tmpfs since it's guaranteed to be available on all Linux systems
        let filesystems = fs::read_to_string("/proc/filesystems").unwrap();
        mount_optional(
            &filesystems,
            "tmpfs",
            target.to_str().unwrap(),
            "tmpfs",
            MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
        );

        assert!(is_mountpoint(target.to_str().unwrap()));

        let _ = umount(target.to_str().unwrap());
    }

    // === Error path tests ===

    #[test]
    #[cfg_attr(miri, ignore = "mount/mknod are foreign syscalls miri cannot emulate")]
    fn test_mount_fails_nonexistent_target() {
        use std::panic;

        let result = panic::catch_unwind(|| {
            mount(
                "tmpfs",
                "/nonexistent/mount/point",
                "tmpfs",
                MsFlags::empty(),
                None,
            );
        });
        assert!(result.is_err());
    }

    // === setup_at() tests with temp directory ===

    #[test]
    #[cfg_attr(
        miri,
        ignore = "root-gated: require_root re-execs the test binary via sudo, which miri cannot emulate"
    )]
    fn test_setup_at_with_temp_root() {
        use nix::mount::umount;
        use tempfile::TempDir;

        require_root();

        let tmpdir = TempDir::new().unwrap();
        let root = tmpdir.path().to_str().unwrap();

        for dir in [
            "proc",
            "dev",
            "sys",
            "run",
            "tmp",
            "sys/kernel/security",
            "sys/kernel/config",
        ] {
            fs::create_dir_all(format!("{root}/{dir}")).unwrap();
        }

        // Kernel mounts devtmpfs on /dev before init runs; simulate that here
        mount(
            "devtmpfs",
            &format!("{root}/dev"),
            "devtmpfs",
            MsFlags::MS_NOSUID | MsFlags::MS_RELATIME,
            None,
        );

        setup_at(root);

        // devtmpfs auto-creates device nodes
        assert!(Path::new(&format!("{root}/dev/null")).exists());
        assert!(Path::new(&format!("{root}/dev/zero")).exists());
        assert!(Path::new(&format!("{root}/dev/random")).exists());
        assert!(Path::new(&format!("{root}/dev/urandom")).exists());

        // Optional mounts only succeed if kernel supports them
        let filesystems = fs::read_to_string("/proc/filesystems").unwrap();
        if fs_available(&filesystems, "configfs") {
            let configfs_path = format!("{root}/sys/kernel/config");
            assert!(is_mountpoint(&configfs_path));
        }
        if fs_available(&filesystems, "securityfs") {
            let securityfs_path = format!("{root}/sys/kernel/security");
            assert!(is_mountpoint(&securityfs_path));
        }

        // Unmount nested mounts first to avoid EBUSY
        for dir in [
            "sys/kernel/config",
            "sys/kernel/security",
            "tmp",
            "run",
            "sys",
            "dev",
            "proc",
        ] {
            let _ = umount(format!("{root}/{dir}").as_str());
        }
    }
}
