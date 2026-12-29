//! Landlock LSM access control.
//!
//! Kernel-enforced restrictions as a complement to bubblewrap's namespace
//! isolation: the sandboxed process reads and executes everywhere it can
//! see, writes only the policy's declared write set, `/tmp`, and the
//! standard device nodes, connects to no TCP port the policy refuses, and
//! connects to no local socket made outside it but those the policy names.
//! Landlock rules only ever allow, so what the policy masks is hidden by the
//! mount layer, not here. Gracefully degrades on older kernels;
//! [`KernelRefusals`] says what the running one can refuse.
//!
//! This module runs inside the child process, early in agent startup — not
//! in the host. Applying restrictions here holds the write set even where
//! a bind mount makes a path writable.

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use swage_core::SandboxError;
use tracing::{debug, warn};

use crate::config::{LookOnly, SandboxConfig};

// ---------------------------------------------------------------------------
// Landlock access rights
//
// These constants come from <linux/landlock.h> and are not (yet) exported by
// the libc crate. We define them locally so the crate stays self-contained.
// ---------------------------------------------------------------------------

// ABI 1 (Linux 5.13+) — baseline filesystem access rights.
const ACCESS_FS_EXECUTE: u64 = 1 << 0;
const ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
const ACCESS_FS_READ_FILE: u64 = 1 << 2;
const ACCESS_FS_READ_DIR: u64 = 1 << 3;
const ACCESS_FS_REMOVE_DIR: u64 = 1 << 4;
const ACCESS_FS_REMOVE_FILE: u64 = 1 << 5;
const ACCESS_FS_MAKE_CHAR: u64 = 1 << 6;
const ACCESS_FS_MAKE_DIR: u64 = 1 << 7;
const ACCESS_FS_MAKE_REG: u64 = 1 << 8;
const ACCESS_FS_MAKE_SOCK: u64 = 1 << 9;
const ACCESS_FS_MAKE_FIFO: u64 = 1 << 10;
const ACCESS_FS_MAKE_BLOCK: u64 = 1 << 11;
const ACCESS_FS_MAKE_SYM: u64 = 1 << 12;

// ABI 2 (Linux 5.19+) — adds cross-directory rename support.
const ACCESS_FS_REFER: u64 = 1 << 13;

// ABI 3 (Linux 6.2+) — adds truncate support.
const ACCESS_FS_TRUNCATE: u64 = 1 << 14;

// ABI 5 (Linux 6.12+) — restricts device ioctls.
const ACCESS_FS_IOCTL_DEV: u64 = 1 << 15;

// ABI 9 — restricts connecting to a Unix socket by its path, where the
// socket was made outside this ruleset's domain.
const ACCESS_FS_RESOLVE_UNIX: u64 = 1 << 16;

// ABI 4 (Linux 6.7+) — restricts TCP connections by port.
const ACCESS_NET_CONNECT_TCP: u64 = 1 << 1;

// ABI 6 (Linux 6.12+) — keeps the domain from abstract Unix sockets made
// outside it, which have no path for a rule to name.
const SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1 << 0;

// ABI 6 — keeps the domain from signalling a process outside it.
const SCOPE_SIGNAL: u64 = 1 << 1;

const NET_ABI: i64 = 4;
const SCOPE_ABI: i64 = 6;
const RESOLVE_UNIX_ABI: i64 = 9;

/// All access flags defined in ABI 1 (Linux 5.13).
const ABI_V1_FLAGS: u64 = ACCESS_FS_EXECUTE
    | ACCESS_FS_WRITE_FILE
    | ACCESS_FS_READ_FILE
    | ACCESS_FS_READ_DIR
    | ACCESS_FS_REMOVE_DIR
    | ACCESS_FS_REMOVE_FILE
    | ACCESS_FS_MAKE_CHAR
    | ACCESS_FS_MAKE_DIR
    | ACCESS_FS_MAKE_REG
    | ACCESS_FS_MAKE_SYM
    | ACCESS_FS_MAKE_SOCK
    | ACCESS_FS_MAKE_FIFO
    | ACCESS_FS_MAKE_BLOCK;

/// All access flags defined in ABI 2 (Linux 5.19).
const ABI_V2_FLAGS: u64 = ABI_V1_FLAGS | ACCESS_FS_REFER;

/// All access flags defined in ABI 3 (Linux 6.2).
const ABI_V3_FLAGS: u64 = ABI_V2_FLAGS | ACCESS_FS_TRUNCATE;

/// All filesystem access flags defined in ABI 5 (Linux 6.12).
///
/// ABI 4 adds network rules but no filesystem flag, so its filesystem mask is
/// identical to ABI 3's.
const ABI_V5_FLAGS: u64 = ABI_V3_FLAGS | ACCESS_FS_IOCTL_DEV;

/// All filesystem access flags defined in ABI 9.
const ABI_V9_FLAGS: u64 = ABI_V5_FLAGS | ACCESS_FS_RESOLVE_UNIX;

/// The highest ABI version this implementation is aware of.
const MAX_KNOWN_ABI: i64 = RESOLVE_UNIX_ABI;

/// Flag for landlock_create_ruleset() to query the ABI version.
const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1 << 0;

/// Rule type identifier for path-beneath filesystem rules.
const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;

/// Rule type identifier for TCP port rules.
const LANDLOCK_RULE_NET_PORT: u32 = 2;

// Access rights granted to read-only paths.
const READ_ALLOWED: u64 = ACCESS_FS_READ_FILE | ACCESS_FS_READ_DIR | ACCESS_FS_EXECUTE;

// Access rights granted to read-write paths (ABI 1 baseline).
const WRITE_ALLOWED_BASE: u64 = READ_ALLOWED
    | ACCESS_FS_WRITE_FILE
    | ACCESS_FS_MAKE_REG
    | ACCESS_FS_MAKE_DIR
    | ACCESS_FS_MAKE_SYM
    // A server the command starts binds its socket where the command writes.
    // What a command may connect to is `ACCESS_FS_RESOLVE_UNIX`'s to say.
    | ACCESS_FS_MAKE_SOCK
    // A named pipe joins the programs that open it and reaches nothing the
    // command could not already write.
    | ACCESS_FS_MAKE_FIFO
    | ACCESS_FS_REMOVE_FILE
    | ACCESS_FS_REMOVE_DIR;

/// Access required for the device nodes supplied by bubblewrap's `--dev`.
///
/// Each rule names one standard node rather than granting the `/dev`
/// directory. The access bits mirror the node's ordinary role: entropy and
/// zero are read sources, full is a write sink, null is both, and tty supports
/// interactive read/write use when a child has a controlling terminal.
const SYSTEM_DEVICE_RULES: &[(&str, u64)] = &[
    ("/dev/full", ACCESS_FS_WRITE_FILE),
    ("/dev/null", ACCESS_FS_READ_FILE | ACCESS_FS_WRITE_FILE),
    ("/dev/random", ACCESS_FS_READ_FILE),
    ("/dev/tty", ACCESS_FS_READ_FILE | ACCESS_FS_WRITE_FILE),
    ("/dev/urandom", ACCESS_FS_READ_FILE),
    ("/dev/zero", ACCESS_FS_READ_FILE),
];

/// Access to the pseudo-terminals a command opens, for a policy whose sandbox
/// has a `/dev` of its own ([`SandboxConfig::own_devices`]). A terminal is
/// opened through `ptmx`, named in the directory beside it and sized by an
/// ioctl.
const OWN_TERMINALS_RULE: (&str, u64) = (
    "/dev/pts",
    ACCESS_FS_READ_FILE | ACCESS_FS_WRITE_FILE | ACCESS_FS_READ_DIR | ACCESS_FS_IOCTL_DEV,
);

/// The folders a machine keeps its programs in, with what they read as they
/// start: all a command that may only look sees beside its own places.
const PROGRAM_PLACES: &[&str] = &[
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib32",
    "/lib64",
    "/etc",
    "/opt",
    "/nix/store",
    "/run/current-system",
];

/// Where the broad read rule is rooted: the sandboxed process reads and
/// executes everything it can see. Private paths are hidden by the mount
/// layer before this rule applies.
const READ_EVERYWHERE: &str = "/";

// ---------------------------------------------------------------------------
// Kernel ABI structs
//
// Defined with #[repr(C)] to match the layout expected by the kernel.
// landlock_path_beneath_attr is `packed` in the kernel header; since the
// natural alignment already places fields at the correct offsets here, the
// practical effect is only on trailing padding.
// ---------------------------------------------------------------------------

/// A kernel older than a field accepts the struct while the field is zero.
#[repr(C)]
struct LandlockRulesetAttr {
    handled_access_fs: u64,
    handled_access_net: u64,
    scoped: u64,
}

#[repr(C)]
struct LandlockNetPortAttr {
    allowed_access: u64,
    port: u64,
}

#[repr(C, packed)]
struct LandlockPathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

// ---------------------------------------------------------------------------
// Status
// ---------------------------------------------------------------------------

/// Outcome of applying a Landlock ruleset.
#[derive(Debug, Clone, PartialEq)]
pub enum LandlockStatus {
    /// All requested restrictions were enforced at the highest known ABI.
    Applied,

    /// Restrictions were partially applied — the running kernel supports an
    /// older ABI and some features were unavailable.
    Partial {
        /// Names of features that could not be enforced.
        missing_features: Vec<String>,
    },

    /// The kernel does not support Landlock (< 5.13 or LSM disabled).
    Unavailable,
}

// ---------------------------------------------------------------------------
// What the running kernel can refuse
// ---------------------------------------------------------------------------

/// The connections to programs outside the sandbox that this machine's
/// kernel can refuse a sandboxed command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KernelRefusals {
    /// A TCP port, by every way a program can connect to it.
    pub tcp_ports: bool,
    /// A Unix socket that has no file.
    pub abstract_sockets: bool,
    /// A Unix socket at a path, whenever it was made. Where the kernel
    /// cannot, bubblewrap covers those found as a sandbox starts.
    pub socket_paths: bool,
}

impl KernelRefusals {
    /// Ask the running kernel.
    pub fn here() -> Self {
        Self::for_abi(detect_abi(), crate::socket_filter::available())
    }

    /// Whether this machine can hold a command to looking
    /// ([`crate::LookOnly`]).
    pub fn holds_to_looking() -> bool {
        detect_abi() > 0 && crate::socket_filter::available()
    }

    fn for_abi(abi: i64, filters_calls: bool) -> Self {
        Self {
            tcp_ports: abi >= NET_ABI && filters_calls,
            abstract_sockets: abi >= SCOPE_ABI,
            socket_paths: abi >= RESOLVE_UNIX_ABI,
        }
    }
}

// ---------------------------------------------------------------------------
// Ruleset
// ---------------------------------------------------------------------------

/// Kernel-enforced access control for a sandboxed agent.
///
/// Calling [`apply`][`LandlockRuleset::apply`] restricts the calling thread
/// (and any threads it creates) to only what the ruleset allows. This
/// is a one-way operation — once applied, restrictions cannot be loosened.
pub struct LandlockRuleset {
    /// Paths the agent is allowed to read (and execute from): the root.
    read_paths: Vec<PathBuf>,
    /// Paths the agent is allowed to read and write: the policy's write set
    /// and `/tmp`. The working directory is among them only when the policy
    /// says so.
    write_paths: Vec<PathBuf>,
    /// Explicit rules for bubblewrap's standard device nodes. No rule grants
    /// access to the `/dev` directory itself.
    device_rules: Vec<(PathBuf, u64)>,
    /// The sockets, and the directories of sockets, the agent may connect
    /// to beside its own.
    socket_paths: Vec<PathBuf>,
    /// The TCP ports the agent may not connect to.
    refused_ports: Vec<u16>,
    /// Folders whose names alone are read.
    listed_paths: Vec<PathBuf>,
    /// Whether signals stop at what the agent started.
    keeps_signals: bool,
}

impl LandlockRuleset {
    /// Builds a ruleset from a [`SandboxConfig`]: read everywhere, write the
    /// policy's write set and `/tmp`, connect to its reachable sockets and
    /// not to its refused ports.
    pub fn new(config: &SandboxConfig) -> Self {
        let read_paths = vec![PathBuf::from(READ_EVERYWHERE)];
        let mut write_paths = config.write_paths.clone();
        let tmp = PathBuf::from("/tmp");
        if !write_paths.contains(&tmp) {
            write_paths.push(tmp);
        }
        let device_rules = SYSTEM_DEVICE_RULES
            .iter()
            .chain(config.own_devices.then_some(&OWN_TERMINALS_RULE))
            .map(|(path, access)| (PathBuf::from(path), *access))
            .collect();
        Self {
            read_paths,
            write_paths,
            device_rules,
            socket_paths: crate::local_sockets::reachable(config),
            refused_ports: config.refused_ports.clone(),
            listed_paths: Vec::new(),
            keeps_signals: false,
        }
    }

    /// Builds the ruleset of a command that may only look: read what it is
    /// given and the machine's programs, and write nowhere.
    pub fn looking(look: &LookOnly) -> Result<Self, SandboxError> {
        let mut read_paths: Vec<PathBuf> = PROGRAM_PLACES
            .iter()
            .map(PathBuf::from)
            .filter(|place| place.exists())
            .collect();
        // The commands Swage adds are this binary under other names.
        read_paths.push(crate::resolve_agent_binary()?);
        let mut listed_paths = Vec::new();
        for place in look.places.iter().filter(|place| place.exists()) {
            open_all_but(place, &look.closed, &mut read_paths, &mut listed_paths);
        }
        listed_paths.extend(look.listed.iter().filter(|place| place.exists()).cloned());
        let device_rules = SYSTEM_DEVICE_RULES
            .iter()
            .filter(|(path, _)| *path != "/dev/tty")
            .map(|(path, access)| (PathBuf::from(path), *access))
            .collect();
        Ok(Self {
            read_paths,
            write_paths: Vec::new(),
            device_rules,
            socket_paths: Vec::new(),
            refused_ports: Vec::new(),
            listed_paths,
            keeps_signals: true,
        })
    }

    /// Applies the Landlock ruleset to the calling thread.
    ///
    /// Detects the kernel's Landlock ABI version, creates the ruleset, adds
    /// per-path rules, and calls `landlock_restrict_self`.
    ///
    /// Returns [`LandlockStatus::Unavailable`] when the kernel predates
    /// Linux 5.13, logging a warning so operators know restrictions are off.
    /// A restriction the kernel offers and does not then take is an error, so
    /// nothing runs without it.
    pub fn apply(&self) -> Result<LandlockStatus, SandboxError> {
        let abi = detect_abi();

        if abi <= 0 {
            warn!("Landlock not supported by this kernel — filesystem restrictions disabled");
            return Ok(LandlockStatus::Unavailable);
        }

        debug!("Landlock ABI version {abi} detected");

        let (handled_flags, missing) = flags_for_abi(abi);

        // Set no-new-privs — required by the kernel before landlock_restrict_self.
        // Safety: prctl() is safe to call with these arguments.
        let rc = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
        if rc != 0 {
            return Err(SandboxError::SpawnFailed {
                message: format!(
                    "prctl(PR_SET_NO_NEW_PRIVS) failed: {}",
                    std::io::Error::last_os_error()
                ),
            });
        }

        let refuses_ports = !self.refused_ports.is_empty() && abi >= NET_ABI;

        // Create the ruleset fd.
        let attr = LandlockRulesetAttr {
            handled_access_fs: handled_flags,
            handled_access_net: if refuses_ports {
                ACCESS_NET_CONNECT_TCP
            } else {
                0
            },
            scoped: match (abi >= SCOPE_ABI, self.keeps_signals) {
                (true, true) => SCOPE_ABSTRACT_UNIX_SOCKET | SCOPE_SIGNAL,
                (true, false) => SCOPE_ABSTRACT_UNIX_SOCKET,
                (false, _) => 0,
            },
        };
        let ruleset_fd = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                &raw const attr,
                std::mem::size_of::<LandlockRulesetAttr>(),
                0u32,
            )
        };
        if ruleset_fd < 0 {
            return Err(SandboxError::SpawnFailed {
                message: format!(
                    "landlock_create_ruleset failed: {}",
                    std::io::Error::last_os_error()
                ),
            });
        }
        let ruleset_fd = ruleset_fd as i32;

        // Add rules for each read path.
        for path in &self.read_paths {
            let access = if path.is_dir() {
                READ_ALLOWED
            } else {
                READ_ALLOWED & !ACCESS_FS_READ_DIR
            };
            add_path_rule(ruleset_fd, path, access & handled_flags);
        }

        for path in &self.listed_paths {
            add_path_rule(ruleset_fd, path, ACCESS_FS_READ_DIR & handled_flags);
        }

        // Add rules for each write path, capping to available ABI flags.
        // REFER is denied by default once handled (ABI 2), and a rename or
        // link across directories needs it on both; a writable tree where
        // `mv a/x b/x` fails is not a writable tree, so it is granted with the
        // write set wherever the kernel knows it.
        let write_flags = write_flags_for_abi(abi) & handled_flags;

        for path in &self.write_paths {
            add_path_rule(ruleset_fd, path, write_flags);
        }

        for (path, allowed_access) in &self.device_rules {
            add_path_rule(ruleset_fd, path, allowed_access & handled_flags);
        }

        if handled_flags & ACCESS_FS_RESOLVE_UNIX != 0 {
            // Most lookup services are absent from most machines.
            for path in self.socket_paths.iter().filter(|path| path.exists()) {
                add_path_rule(ruleset_fd, path, ACCESS_FS_RESOLVE_UNIX);
            }
        }

        if refuses_ports && let Err(error) = allow_other_ports(ruleset_fd, &self.refused_ports) {
            // Safety: close() is always safe when given a valid fd.
            unsafe { libc::close(ruleset_fd) };
            return Err(error);
        }

        // Apply the ruleset to this thread (and all future threads it spawns).
        let rc = unsafe { libc::syscall(libc::SYS_landlock_restrict_self, ruleset_fd, 0u32) };

        // Safety: close() is always safe when given a valid fd.
        unsafe { libc::close(ruleset_fd) };

        if rc != 0 {
            return Err(SandboxError::SpawnFailed {
                message: format!(
                    "landlock_restrict_self failed: {}",
                    std::io::Error::last_os_error()
                ),
            });
        }

        if missing.is_empty() {
            debug!("Landlock restrictions applied (full ABI {abi})");
            Ok(LandlockStatus::Applied)
        } else {
            warn!(
                "Landlock restrictions partially applied (ABI {abi} < {MAX_KNOWN_ABI}): missing {:?}",
                missing
            );
            Ok(LandlockStatus::Partial {
                missing_features: missing,
            })
        }
    }
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

/// Sorts `place` into what is read whole and, where it holds a closed place,
/// the folders on the way there, whose names alone are read. A rule reaches
/// everything below it, so what is beside a closed place is named instead.
fn open_all_but(
    place: &Path,
    closed: &[PathBuf],
    whole: &mut Vec<PathBuf>,
    listed: &mut Vec<PathBuf>,
) {
    let within: Vec<PathBuf> = closed
        .iter()
        .filter(|closed| closed.starts_with(place) && *closed != place)
        .cloned()
        .collect();
    if within.is_empty() {
        whole.push(place.to_owned());
        return;
    }
    listed.push(place.to_owned());
    for entry in std::fs::read_dir(place).into_iter().flatten().flatten() {
        let path = entry.path();
        // A rule for a link would open where it leads.
        if !within.contains(&path) && entry.file_type().is_ok_and(|kind| !kind.is_symlink()) {
            open_all_but(&path, &within, whole, listed);
        }
    }
}

/// Queries the kernel Landlock ABI version.
///
/// Returns the ABI version (>= 1 for Linux 5.13+), or <= 0 if unavailable.
fn detect_abi() -> i64 {
    // Passing NULL attr and size=0 with the VERSION flag returns the ABI version.
    unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<LandlockRulesetAttr>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    }
}

/// The rights a write path receives at `abi`: the baseline, cross-directory
/// rename and link from ABI 2, truncation from ABI 3.
fn write_flags_for_abi(abi: i64) -> u64 {
    let mut flags = WRITE_ALLOWED_BASE;
    if abi >= 2 {
        flags |= ACCESS_FS_REFER;
    }
    if abi >= 3 {
        flags |= ACCESS_FS_TRUNCATE;
    }
    flags
}

/// Returns (flags_to_use, missing_feature_names) for the given ABI version.
///
/// The flags represent all rights controlled by the ruleset. Features not
/// available in the detected ABI are reported as missing.
fn flags_for_abi(abi: i64) -> (u64, Vec<String>) {
    let mut missing = Vec::new();

    if abi < 2 {
        missing.push("ACCESS_FS_REFER (ABI 2, Linux 5.19)".into());
    }

    if abi < 3 {
        missing.push("ACCESS_FS_TRUNCATE (ABI 3, Linux 6.2)".into());
    }

    if abi < 5 {
        missing.push("ACCESS_FS_IOCTL_DEV (ABI 5, Linux 6.12)".into());
    }

    if abi < RESOLVE_UNIX_ABI {
        missing.push("ACCESS_FS_RESOLVE_UNIX (ABI 9)".into());
    }

    let flags = if abi >= RESOLVE_UNIX_ABI {
        ABI_V9_FLAGS
    } else if abi >= 5 {
        ABI_V5_FLAGS
    } else if abi >= 3 {
        ABI_V3_FLAGS
    } else if abi >= 2 {
        ABI_V2_FLAGS
    } else {
        ABI_V1_FLAGS
    };

    (flags, missing)
}

/// Allows a TCP connection to every port but `refused`. Landlock has no rule
/// that refuses, and none for a range of ports, so each other port has its
/// own.
fn allow_other_ports(ruleset_fd: i32, refused: &[u16]) -> Result<(), SandboxError> {
    for port in (0..=u16::MAX).filter(|port| !refused.contains(port)) {
        let attr = LandlockNetPortAttr {
            allowed_access: ACCESS_NET_CONNECT_TCP,
            port: u64::from(port),
        };
        // Safety: landlock_add_rule() is safe when the fd and attr are valid.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_landlock_add_rule,
                ruleset_fd,
                LANDLOCK_RULE_NET_PORT,
                &raw const attr,
                0u32,
            )
        };
        if rc != 0 {
            return Err(SandboxError::SpawnFailed {
                message: format!(
                    "the kernel took no rule for TCP port {port}: {}",
                    std::io::Error::last_os_error()
                ),
            });
        }
    }
    Ok(())
}

/// Opens `path` with `O_PATH | O_CLOEXEC` and adds a Landlock path-beneath
/// rule to the given `ruleset_fd` with the specified `allowed_access`.
///
/// Failures are logged as warnings rather than propagated — a missing or
/// inaccessible path should not abort the entire sandboxing setup.
fn add_path_rule(ruleset_fd: i32, path: &Path, allowed_access: u64) {
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        warn!("Landlock: skipping path with embedded NUL: {path:?}");
        return;
    };

    // Safety: open() with O_PATH is safe — it doesn't actually read file data.
    let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    if fd < 0 {
        warn!(
            "Landlock: skipping {path:?} — open(O_PATH) failed: {}",
            std::io::Error::last_os_error()
        );
        return;
    }

    let attr = LandlockPathBeneathAttr {
        allowed_access,
        parent_fd: fd,
    };

    // Safety: landlock_add_rule() is safe when the fd and attr are valid.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_landlock_add_rule,
            ruleset_fd,
            LANDLOCK_RULE_PATH_BENEATH,
            &raw const attr,
            0u32,
        )
    };

    // Always close the path fd regardless of rule-add outcome.
    unsafe { libc::close(fd) };

    if rc != 0 {
        warn!(
            "Landlock: failed to add rule for {path:?}: {}",
            std::io::Error::last_os_error()
        );
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SandboxConfig;

    // -----------------------------------------------------------------------
    // LandlockRuleset::new — the policy's shape
    // -----------------------------------------------------------------------

    #[test]
    fn new_reads_everywhere_and_nowhere_in_particular() {
        let config = SandboxConfig::builder()
            .working_directory("/tmp/agent")
            .masked_path("/home/u/.ssh")
            .build()
            .unwrap();

        let ruleset = LandlockRuleset::new(&config);

        assert_eq!(ruleset.read_paths, vec![PathBuf::from("/")]);
    }

    #[test]
    fn new_writes_only_the_declared_set_and_tmp() {
        let config = SandboxConfig::builder()
            .working_directory("/tmp/agent")
            .write_path("/tmp/agent")
            .write_path("/home/u/.cache")
            .build()
            .unwrap();

        let ruleset = LandlockRuleset::new(&config);

        assert_eq!(
            ruleset.write_paths,
            vec![
                PathBuf::from("/tmp/agent"),
                PathBuf::from("/home/u/.cache"),
                PathBuf::from("/tmp"),
            ]
        );
    }

    #[test]
    fn a_working_directory_outside_the_write_set_is_not_writable() {
        let config = SandboxConfig::builder()
            .working_directory("/srv/read-only-checkout")
            .build()
            .unwrap();

        let ruleset = LandlockRuleset::new(&config);

        assert_eq!(ruleset.write_paths, vec![PathBuf::from("/tmp")]);
    }

    #[test]
    fn new_grants_only_standard_device_nodes_with_needed_access() {
        let config = SandboxConfig::builder()
            .working_directory("/tmp/agent")
            .build()
            .unwrap();

        let ruleset = LandlockRuleset::new(&config);

        assert_eq!(
            ruleset.device_rules,
            vec![
                (PathBuf::from("/dev/full"), ACCESS_FS_WRITE_FILE),
                (
                    PathBuf::from("/dev/null"),
                    ACCESS_FS_READ_FILE | ACCESS_FS_WRITE_FILE,
                ),
                (PathBuf::from("/dev/random"), ACCESS_FS_READ_FILE),
                (
                    PathBuf::from("/dev/tty"),
                    ACCESS_FS_READ_FILE | ACCESS_FS_WRITE_FILE,
                ),
                (PathBuf::from("/dev/urandom"), ACCESS_FS_READ_FILE),
                (PathBuf::from("/dev/zero"), ACCESS_FS_READ_FILE),
            ],
            "device grants must remain restricted to each standard node's required file access"
        );
        assert!(
            ruleset
                .device_rules
                .iter()
                .all(|(path, _)| path != &PathBuf::from("/dev"))
        );
    }

    /// The host's own terminals are the person's, so a policy without a
    /// `/dev` of its own names none.
    #[test]
    fn terminals_are_granted_only_where_the_sandbox_has_its_own() {
        let mut config = SandboxConfig::builder()
            .working_directory("/tmp/agent")
            .build()
            .unwrap();
        let terminals = |config: &SandboxConfig| {
            LandlockRuleset::new(config)
                .device_rules
                .into_iter()
                .find(|(path, _)| path == &PathBuf::from("/dev/pts"))
                .map(|(_, access)| access)
        };
        assert_eq!(terminals(&config), None);
        config.own_devices = true;
        assert_eq!(
            terminals(&config),
            Some(
                ACCESS_FS_READ_FILE
                    | ACCESS_FS_WRITE_FILE
                    | ACCESS_FS_READ_DIR
                    | ACCESS_FS_IOCTL_DEV
            )
        );
    }

    #[test]
    fn a_write_path_may_hold_a_socket_and_a_named_pipe_and_no_device() {
        for abi in [1, 5, RESOLVE_UNIX_ABI] {
            let flags = write_flags_for_abi(abi);
            assert_ne!(flags & ACCESS_FS_MAKE_SOCK, 0);
            assert_ne!(flags & ACCESS_FS_MAKE_FIFO, 0);
            assert_eq!(flags & (ACCESS_FS_MAKE_CHAR | ACCESS_FS_MAKE_BLOCK), 0);
            assert_eq!(flags & ACCESS_FS_RESOLVE_UNIX, 0);
        }
    }

    // -----------------------------------------------------------------------
    // flags_for_abi
    // -----------------------------------------------------------------------

    #[test]
    fn a_write_path_may_rename_across_directories_from_abi_2_and_truncate_from_abi_3() {
        assert_eq!(write_flags_for_abi(1) & ACCESS_FS_REFER, 0);
        assert_ne!(write_flags_for_abi(2) & ACCESS_FS_REFER, 0);
        assert_eq!(write_flags_for_abi(2) & ACCESS_FS_TRUNCATE, 0);
        assert_ne!(write_flags_for_abi(3) & ACCESS_FS_TRUNCATE, 0);
        assert_ne!(write_flags_for_abi(5) & ACCESS_FS_REFER, 0);
    }

    #[test]
    fn abi_1_flags_exclude_refer_and_truncate() {
        let (flags, missing) = flags_for_abi(1);
        assert_eq!(flags, ABI_V1_FLAGS);
        assert!(missing.iter().any(|m| m.contains("REFER")));
        assert!(missing.iter().any(|m| m.contains("TRUNCATE")));
    }

    #[test]
    fn abi_2_flags_include_refer_but_not_truncate() {
        let (flags, missing) = flags_for_abi(2);
        assert_eq!(flags, ABI_V2_FLAGS);
        assert!(flags & ACCESS_FS_REFER != 0);
        assert_eq!(flags & ACCESS_FS_TRUNCATE, 0);
        assert!(!missing.iter().any(|m| m.contains("REFER")));
        assert!(missing.iter().any(|m| m.contains("TRUNCATE")));
    }

    #[test]
    fn abi_3_flags_are_complete() {
        let (flags, missing) = flags_for_abi(3);
        assert_eq!(flags, ABI_V3_FLAGS);
        assert!(flags & ACCESS_FS_REFER != 0);
        assert!(flags & ACCESS_FS_TRUNCATE != 0);
        assert!(missing.iter().any(|m| m.contains("IOCTL_DEV")));
    }

    #[test]
    fn abi_5_flags_include_device_ioctl_restrictions() {
        let (flags, missing) = flags_for_abi(5);
        assert_eq!(flags, ABI_V5_FLAGS);
        assert!(flags & ACCESS_FS_IOCTL_DEV != 0);
        assert_eq!(missing.len(), 1);
        assert!(missing[0].contains("RESOLVE_UNIX"));
    }

    #[test]
    fn future_abi_uses_max_known_flags() {
        // We don't know the flags of an ABI past the last one named here.
        for abi in [RESOLVE_UNIX_ABI, 99] {
            let (flags, missing) = flags_for_abi(abi);
            assert_eq!(flags, ABI_V9_FLAGS);
            assert!(missing.is_empty());
        }
    }

    #[test]
    fn what_a_kernel_can_refuse_follows_its_abi_and_a_port_needs_the_call_filter_too() {
        let refusals = |abi, filter| {
            let here = KernelRefusals::for_abi(abi, filter);
            (here.tcp_ports, here.abstract_sockets, here.socket_paths)
        };
        assert_eq!(refusals(-1, true), (false, false, false));
        assert_eq!(refusals(3, true), (false, false, false));
        assert_eq!(refusals(4, true), (true, false, false));
        assert_eq!(refusals(4, false), (false, false, false));
        assert_eq!(refusals(6, true), (true, true, false));
        assert_eq!(refusals(9, true), (true, true, true));
    }

    // -----------------------------------------------------------------------
    // LandlockStatus
    // -----------------------------------------------------------------------

    #[test]
    fn status_applied_is_not_unavailable() {
        assert_ne!(LandlockStatus::Applied, LandlockStatus::Unavailable);
    }

    #[test]
    fn status_partial_holds_missing_features() {
        let status = LandlockStatus::Partial {
            missing_features: vec!["ACCESS_FS_TRUNCATE".into()],
        };
        match status {
            LandlockStatus::Partial { missing_features } => {
                assert_eq!(missing_features.len(), 1);
                assert!(missing_features[0].contains("TRUNCATE"));
            }
            _ => panic!("expected Partial"),
        }
    }

    #[test]
    fn status_debug_includes_variant_name() {
        let debug = format!("{:?}", LandlockStatus::Applied);
        assert!(debug.contains("Applied"));

        let debug = format!("{:?}", LandlockStatus::Unavailable);
        assert!(debug.contains("Unavailable"));
    }

    // -----------------------------------------------------------------------
    // Access flag values — sanity checks
    // -----------------------------------------------------------------------

    #[test]
    fn access_flags_are_distinct_powers_of_two() {
        let flags = [
            ACCESS_FS_EXECUTE,
            ACCESS_FS_WRITE_FILE,
            ACCESS_FS_READ_FILE,
            ACCESS_FS_READ_DIR,
            ACCESS_FS_REMOVE_DIR,
            ACCESS_FS_REMOVE_FILE,
            ACCESS_FS_MAKE_CHAR,
            ACCESS_FS_MAKE_DIR,
            ACCESS_FS_MAKE_REG,
            ACCESS_FS_MAKE_SYM,
            ACCESS_FS_MAKE_SOCK,
            ACCESS_FS_MAKE_FIFO,
            ACCESS_FS_MAKE_BLOCK,
            ACCESS_FS_REFER,
            ACCESS_FS_TRUNCATE,
            ACCESS_FS_IOCTL_DEV,
            ACCESS_FS_RESOLVE_UNIX,
        ];

        // Each must be a power of two.
        for f in flags {
            assert_eq!(f.count_ones(), 1, "flag {f:#x} is not a single bit");
        }

        // Each must be unique.
        let union_all: u64 = flags.iter().fold(0, |acc, &f| acc | f);
        assert_eq!(union_all.count_ones(), flags.len() as u32, "flags overlap");
    }

    #[test]
    fn abi_v1_flags_matches_expected_bitmask() {
        // 13 flags set in bits 0..=12.
        assert_eq!(ABI_V1_FLAGS, 0x1FFF);
    }

    #[test]
    fn abi_v2_flags_adds_one_bit() {
        assert_eq!(ABI_V2_FLAGS, ABI_V1_FLAGS | (1 << 13));
    }

    #[test]
    fn abi_v3_flags_adds_one_more_bit() {
        assert_eq!(ABI_V3_FLAGS, ABI_V2_FLAGS | (1 << 14));
    }

    #[test]
    fn abi_v5_flags_adds_device_ioctl_bit() {
        assert_eq!(ABI_V5_FLAGS, ABI_V3_FLAGS | (1 << 15));
    }
}
