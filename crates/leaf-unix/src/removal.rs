//! Linux backend of rf_win::removal: "safely remove".
//!
//! Windows asks the app to let go of a drive before it is ejected ([`start`]); nothing on Linux asks (a busy mount refuses to go and
//! says so), so [`start`] has nobody to call back. What the user needs here is the other half, [`unmount`]: the volume is
//! unmounted through `udisksctl` (a block device) or `gio mount -u` (a network or gvfs mount), whichever is installed, and with
//! `eject` a removable disk is powered off afterwards. It is never forced: when something still uses the volume the tool's own words
//! come back as the error, to be shown as they are.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::Sender;

/// Nothing asks the app to release a volume on Linux, so `on_query_remove` is never called.
pub fn start(_on_query_remove: impl Fn(char, Sender<()>) + Send + 'static) {}

/// Devices plugged in or taken away: nothing tells here (and `shellfolder::devices` has nothing to list).
pub fn device_changes() -> u64 {
    0
}

fn which(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(name)).find(|p| p.is_file())
}

/// The device a mount point is made from (`/dev/sdb1`), from the text of `/proc/self/mountinfo`; the last mount at that point wins.
fn device_of(mountinfo: &str, mount_point: &Path) -> Option<String> {
    mountinfo
        .lines()
        .filter_map(crate::drives::parse_mount_line)
        .filter(|(m, _, _)| Path::new(m) == mount_point)
        .map(|(_, _, source)| source)
        .next_back()
}

/// The whole disk behind a block device (`/dev/sdb1` -> `/dev/sdb`, `/dev/nvme0n1p2` -> `/dev/nvme0n1`, a disk without
/// partitions is its own) when it can be taken away: marked removable, or on USB (many USB disks do not say they are removable).
/// None for anything else: a fixed disk is never powered off.
pub(crate) fn removable_disk(dev: &str) -> Option<String> {
    let real = std::fs::canonicalize(dev).ok()?;
    let part = std::fs::canonicalize(Path::new("/sys/class/block").join(real.file_name()?)).ok()?;
    let sys = if part.join("partition").exists() { part.parent()?.to_path_buf() } else { part };
    let removable = std::fs::read_to_string(sys.join("removable")).is_ok_and(|t| t.trim() == "1");
    let usb = sys.components().any(|c| c.as_os_str().to_string_lossy().starts_with("usb"));
    (removable || usb).then(|| format!("/dev/{}", sys.file_name().unwrap_or_default().to_string_lossy()))
}

/// Whether another partition of `disk` is still mounted: then the disk is not powered off under it.
fn still_in_use(mountinfo: &str, disk: &str) -> bool {
    mountinfo.lines().filter_map(crate::drives::parse_mount_line).any(|(_, _, source)| {
        source.strip_prefix(disk).is_some_and(|rest| rest.strip_prefix('p').unwrap_or(rest).chars().all(|c| c.is_ascii_digit()))
    })
}

fn run(mut c: Command) -> Result<(), String> {
    // (a flush of written data can take a while: five minutes at most)
    let out = leaf_proc::output_helper(&mut c, Some(std::time::Duration::from_secs(300))).map_err(|e| e.to_string())?;
    if out.status.success() {
        return Ok(());
    }
    let text = String::from_utf8_lossy(if out.stderr.is_empty() { &out.stdout } else { &out.stderr }).trim().to_string();
    Err(if text.is_empty() { format!("{} failed ({})", c.get_program().to_string_lossy(), out.status) } else { text })
}

/// Unmounts the volume mounted at `mount_point`; with `eject` a removable disk is powered off after that. Blocking (a flush of
/// written data can take a while): call from a worker thread. Never forced.
pub fn unmount(mount_point: &Path, eject: bool) -> Result<(), String> {
    let info = std::fs::read_to_string("/proc/self/mountinfo").map_err(|e| e.to_string())?;
    let dev = device_of(&info, mount_point).ok_or_else(|| format!("{} is not a mount point", mount_point.display()))?;
    if dev.starts_with("/dev/")
        && let Some(ud) = which("udisksctl")
    {
        let mut c = Command::new(&ud);
        c.args(["unmount", "-b", &dev]);
        run(c)?;
        // (an optical drive is not powered off: `drives::release` ejects its disc)
        if eject
            && let Some(disk) = removable_disk(&dev)
            && !disk.starts_with("/dev/sr")
            && !still_in_use(&std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default(), &disk)
        {
            let mut c = Command::new(&ud);
            c.args(["power-off", "-b", &disk]);
            run(c)?;
        }
        return Ok(());
    }
    if let Some(gio) = which("gio") {
        let mut c = Command::new(gio);
        c.args(["mount", if eject { "-e" } else { "-u" }]).arg(mount_point);
        return run(c);
    }
    Err("neither udisksctl nor gio is installed: unmount it from a terminal".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_disk_with_another_mounted_partition_is_still_in_use() {
        let t = "36 25 8:18 / /run/media/me/B rw - vfat /dev/sdb2 rw\n";
        assert!(still_in_use(t, "/dev/sdb"));
        assert!(!still_in_use(t, "/dev/sd"));
        assert!(!still_in_use(t, "/dev/sdc"));
    }

    #[test]
    fn the_device_of_a_mount_point_is_read_from_mountinfo() {
        let t = "36 25 8:17 / /run/media/neo/My\\040Stick rw,nosuid shared:1 - vfat /dev/sdb1 rw\n\
                 40 25 0:40 / /mnt/nas rw - cifs //nas/share rw\n";
        assert_eq!(device_of(t, Path::new("/run/media/neo/My Stick")).as_deref(), Some("/dev/sdb1"));
        assert_eq!(device_of(t, Path::new("/mnt/nas")).as_deref(), Some("//nas/share"));
        assert_eq!(device_of(t, Path::new("/mnt/none")), None);
    }
}
