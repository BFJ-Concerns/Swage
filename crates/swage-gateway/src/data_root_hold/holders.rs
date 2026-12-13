//! Which of this account's processes hold a data root, read from what the
//! kernel shows of each process's open files.
//!
//! A lock that is refused says only that some process has it. Whether that
//! process is this account's decides what the refusal means: a gateway of
//! this account's is to be stopped first, and another account's lock on the
//! directory is not this account's to wait for. A process's open files, and
//! the locks taken through each, are readable to the account that runs it
//! (`/proc/<pid>/fd` and `/proc/<pid>/fdinfo`), so the processes of this
//! account that hold a lock can be listed. The kernel lock table also
//! identifies a directory lock whose owner's descriptors are unreadable.
//!
//! A process the kernel does not show here is not listed: one in another
//! process namespace, such as a container given the same directory.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;

use super::account_lock::Range;
use super::opened_root::same_file;

/// The processes of this account that hold the root whose open directory
/// is `directory`, lowest id first: those with the directory's own lock,
/// and, where the root's lock file `account` is given, those with its hold
/// locked. This process is among them where it holds either.
///
/// Fails where the processes cannot be listed at all. A process that ends
/// while it is read is skipped.
pub(super) fn of(directory: &File, account: Option<&File>) -> io::Result<Vec<u32>> {
    let device = lock_device(directory)?;
    let directory = directory.metadata()?;
    let locks = std::fs::read_to_string("/proc/locks")?;
    let mut candidates: Vec<_> = directory_lock_owners(&locks, device, directory.ino()).collect();
    let account = account.map(File::metadata).transpose()?;
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    let this_account = unsafe { libc::geteuid() };
    let mut holders = Vec::new();
    for process in std::fs::read_dir("/proc")? {
        let process = process?;
        let Some(pid) = process
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        // A process is listed under the account that runs it, and a process
        // of another account's is never read: one this account may read all
        // the same, such as a process in a user namespace it made, holds
        // another account's lock.
        if !process
            .metadata()
            .is_ok_and(|listed| listed.uid() == this_account)
        {
            continue;
        }
        if let Some(held) = holds(pid, &directory, account.as_ref()) {
            // A readable descriptor distinguishes equal inode numbers in
            // different Btrfs subvolumes. The lock table cannot.
            candidates.retain(|owner| *owner != pid);
            if held {
                holders.push(pid);
            }
        }
    }
    // A process can make its descriptors private even from its own account.
    // FLOCK reports the owning PID in the kernel lock table. OFD locks do
    // not, and still require their open descriptors to identify the holder.
    for pid in candidates {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status"));
        if status.as_deref().ok().and_then(|status| {
            status.lines().find_map(|line| {
                line.strip_prefix("Uid:")?
                    .split_whitespace()
                    .nth(1)?
                    .parse::<u32>()
                    .ok()
            })
        }) == Some(this_account)
        {
            holders.push(pid);
        }
    }
    holders.sort_unstable();
    holders.dedup();
    Ok(holders)
}

/// Linux reports the superblock device in /proc/locks and mountinfo.
/// On Btrfs, stat reports the subvolume device instead. Follow the open
/// descriptor's mount ID so a rename cannot redirect the lookup.
fn lock_device(directory: &File) -> io::Result<libc::dev_t> {
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", directory.as_raw_fd()))?;
    let mounts = std::fs::read("/proc/self/mountinfo")?;
    // Mount paths can contain arbitrary bytes. Only the numeric fields matter.
    mount_device(&info, &String::from_utf8_lossy(&mounts)).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "cannot identify the data root's mount",
        )
    })
}

/// The first three mountinfo fields are mount ID, parent ID and decimal device.
fn mount_device(info: &str, mounts: &str) -> Option<libc::dev_t> {
    let id = info
        .lines()
        .find_map(|line| line.strip_prefix("mnt_id:"))?
        .trim();
    mounts.lines().find_map(|line| {
        let mut fields = line.split_ascii_whitespace();
        if fields.next()? != id {
            return None;
        }
        let (major, minor) = fields.nth(1)?.split_once(':')?;
        Some(libc::makedev(major.parse().ok()?, minor.parse().ok()?))
    })
}

/// The kernel prints the device major and minor in hexadecimal and the
/// inode in decimal. A blocked request starts with an arrow after its ID.
fn directory_lock_owners(
    locks: &str,
    dev: libc::dev_t,
    inode: u64,
) -> impl Iterator<Item = u32> + '_ {
    locks.lines().filter_map(move |line| {
        let mut fields = line.split_ascii_whitespace().skip(1);
        if fields.next()? != "FLOCK" {
            return None;
        }
        let pid = fields.nth(2)?.parse().ok()?;
        let mut file = fields.next()?.split(':');
        let major = u32::from_str_radix(file.next()?, 16).ok()?;
        let minor = u32::from_str_radix(file.next()?, 16).ok()?;
        let ino = file.next()?.parse::<u64>().ok()?;
        (libc::makedev(major, minor) == dev && ino == inode).then_some(pid)
    })
}

/// Whether the process has either lock through an open file. Private
/// descriptors leave this unknown. Files closed during the scan are skipped.
fn holds(
    pid: u32,
    directory: &std::fs::Metadata,
    account: Option<&std::fs::Metadata>,
) -> Option<bool> {
    let open_files = std::fs::read_dir(format!("/proc/{pid}/fd")).ok()?;
    let mut readable = true;
    for open_file in open_files.flatten() {
        let file = match std::fs::metadata(open_file.path()) {
            Ok(file) => file,
            Err(error) => {
                readable &= error.kind() != io::ErrorKind::PermissionDenied;
                continue;
            }
        };
        let wanted: fn(&str) -> bool = if same_file(&file, directory) {
            is_directory_lock
        } else if account.is_some_and(|account| same_file(&file, account)) {
            is_hold
        } else {
            continue;
        };
        let name = open_file.file_name();
        match std::fs::read_to_string(format!("/proc/{pid}/fdinfo/{}", name.to_string_lossy())) {
            Ok(shown) if shown.lines().filter_map(lock_line).any(wanted) => return Some(true),
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => readable = false,
            _ => {}
        }
    }
    readable.then_some(false)
}

/// The lock a line of a process's `fdinfo` shows, where it shows one: what
/// follows `lock:`, as in `1: FLOCK  ADVISORY  WRITE 4242 00:37:1234 0 EOF`
/// for a lock on a whole file and `1: OFDLCK ADVISORY  WRITE -1 00:37:1234
/// 0 0` for one on a range of it, whose first and last bytes end the line.
fn lock_line(line: &str) -> Option<&str> {
    line.strip_prefix("lock:")
}

fn is_directory_lock(lock: &str) -> bool {
    lock.split_ascii_whitespace().nth(1) == Some("FLOCK")
}

/// A write lock on a range that begins with the hold's byte: the hold
/// alone, or the hold with the reservation beside it, which the kernel
/// shows as one range.
fn is_hold(lock: &str) -> bool {
    let mut fields = lock.split_ascii_whitespace().skip(1);
    fields.next() == Some("OFDLCK")
        && fields.nth(1) == Some("WRITE")
        && fields.nth(2).and_then(|first| first.parse().ok()) == Some(Range::Held.start())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_kernel_table_identifies_the_process_holding_a_directory_lock() {
        let root = tempfile::tempdir().unwrap();
        let directory = File::open(root.path()).unwrap();
        directory.try_lock().unwrap();
        let locks = std::fs::read_to_string("/proc/locks").unwrap();
        assert!(
            directory_lock_owners(
                &locks,
                lock_device(&directory).unwrap(),
                directory.metadata().unwrap().ino()
            )
            .any(|owner| owner == std::process::id())
        );
    }

    #[test]
    fn the_directory_mount_selects_the_device_in_the_lock_table() {
        let info = "pos:\t0\nmnt_id:\t59\nino:\t1234\n";
        let mounts =
            "12 59 0:59 / /other rw - btrfs /dev/a rw\n59 42 0:52 / /data rw - btrfs /dev/b rw";
        let device = mount_device(info, mounts).unwrap();
        let locks = "1: FLOCK ADVISORY WRITE 41 00:3b:1234 0 EOF\n\
                     2: FLOCK ADVISORY WRITE 42 00:34:1234 0 EOF\n\
                     3: -> FLOCK ADVISORY WRITE 43 00:34:1234 0 EOF\n\
                     4: FLOCK ADVISORY WRITE 44 00:34:1235 0 EOF";
        assert_eq!(
            directory_lock_owners(locks, device, 1234).collect::<Vec<_>>(),
            [42]
        );
        assert_eq!(mount_device("mnt_id: 1", mounts), None);
    }

    #[test]
    fn a_lock_is_read_from_the_line_the_kernel_shows_for_it() {
        let whole_file =
            lock_line("lock:\t1: FLOCK  ADVISORY  WRITE 4242 00:37:1234 0 EOF").unwrap();
        let hold = lock_line("lock:\t1: OFDLCK ADVISORY  WRITE -1 00:37:1234 0 0").unwrap();
        let hold_and_reservation =
            lock_line("lock:\t1: OFDLCK ADVISORY  WRITE -1 00:37:1234 0 1").unwrap();
        let reservation = lock_line("lock:\t1: OFDLCK ADVISORY  WRITE -1 00:37:1234 1 1").unwrap();

        assert!(is_directory_lock(whole_file));
        assert!(!is_directory_lock(hold));
        assert!(is_hold(hold) && is_hold(hold_and_reservation));
        assert!(!is_hold(reservation) && !is_hold(whole_file));
        assert_eq!(lock_line("flags:\t02100002"), None);
    }
}
