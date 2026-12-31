//! Workspace path validation and tool-output handling.
//!
//! File and shell tools receive their working directory and permitted paths
//! from attached workspaces or managed turn scratch roots. This module keeps
//! path operations within those runtime-provided boundaries.

use crate::service::WorkspacePlace;
use serde_json::{Value, json};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use swage_core::ToolError;
use swage_protocol::client::question::LocationAccess;
use swage_protocol::device::DeviceWriteLimit;
use swage_tool::context::{TOOL_OUTPUT_ROOT, ToolContext};

/// The text classification sample size, before completing a split character.
const BINARY_SAMPLE_BYTES: usize = 8192;

/// Shared wording for how file tools interpret relative, absolute, `~/` and
/// `./~/` paths.
pub(super) const FILE_PATH_FORMS: &str = "relative to the session's working directory, absolute, \
    or in the home folder where the path starts with `~/`. A listing or search made in the \
    working directory can show a file in a folder named `~` there as `~/…`: give that file as \
    `./~/…`.";

/// Shared wording for write tools (`file_write`, `file_edit`) on paired devices.
pub(super) const FILE_WRITE_DEVICE_HOME: &str = "A call that runs on another device refuses a \
    path starting `~/`: give the absolute path instead.";

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedToolPath {
    pub root: PathBuf,
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutputArtifactPath {
    pub absolute: PathBuf,
    pub reported: String,
}

/// Builds a runtime path for a full tool-output artefact.
///
/// The path includes the turn id, the tool-call id and, where the call has
/// one, its record, so repeated calls do not overwrite each other — two calls
/// of one turn that share a call id among them — while remaining readable by
/// `file_read`.
pub fn tool_output_artifact_path(ctx: &dyn ToolContext, filename: &str) -> ToolOutputArtifactPath {
    let turn_id = ctx
        .turn_id()
        .map(|id| id.to_string())
        .unwrap_or_else(|| "adhoc".to_string());
    let call_id = ctx
        .call_id()
        .map(sanitise_path_segment)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let artifact = match ctx.tool_call_record_id() {
        Some(record_id) => format!("{turn_id}/{call_id}/{record_id}/{filename}"),
        None => format!("{turn_id}/{call_id}/{filename}"),
    };
    let absolute = tool_output_root(ctx).join(&artifact);
    let reported = if ctx.tool_output_directory().is_some() {
        absolute.to_string_lossy().into_owned()
    } else {
        format!("{TOOL_OUTPUT_ROOT}/{artifact}")
    };

    ToolOutputArtifactPath { absolute, reported }
}

/// Creates an artefact at `<tool-output root>/<turn>/<call>/<file>`.
///
/// Output directories and files are opened relative to held directory handles:
/// sandboxed commands can edit this tree, so none of its links confer authority.
pub async fn create_tool_output_artifact(
    ctx: &dyn ToolContext,
    path: &Path,
) -> io::Result<tokio::fs::File> {
    let (file, pending) = create_pending_tool_output_artifact(ctx, path).await?;
    pending.commit();
    Ok(file)
}

/// Creates an artefact that is removed if its write is abandoned.
pub(super) fn create_pending_tool_output_artifact(
    ctx: &dyn ToolContext,
    path: &Path,
) -> impl Future<Output = io::Result<(tokio::fs::File, PendingToolOutput)>> + use<> {
    let base = ctx
        .tool_output_directory()
        .unwrap_or_else(|| ctx.working_directory())
        .to_owned();
    let root = tool_output_root(ctx);
    let relative = path
        .strip_prefix(&root)
        .map(Path::to_owned)
        .map_err(io::Error::other);
    async move {
        let relative = relative?;
        tokio::task::spawn_blocking(move || create_output_file(&base, &relative))
            .await
            .map_err(io::Error::other)?
            .map(|(file, pending)| (tokio::fs::File::from_std(file), pending))
    }
}

fn tool_output_root(ctx: &dyn ToolContext) -> PathBuf {
    ctx.tool_output_directory()
        .unwrap_or_else(|| ctx.working_directory())
        .join(TOOL_OUTPUT_ROOT)
}

pub(super) struct PendingToolOutput {
    #[cfg(unix)]
    entry: Option<(std::fs::File, std::ffi::CString)>,
}

impl PendingToolOutput {
    #[cfg(unix)]
    pub(super) fn commit(mut self) {
        self.entry = None;
    }

    #[cfg(not(unix))]
    pub(super) fn commit(self) {}
}

#[cfg(unix)]
impl Drop for PendingToolOutput {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;

        if let Some((parent, filename)) = &self.entry {
            // SAFETY: the held parent descriptor and filename remain valid.
            if unsafe { libc::unlinkat(parent.as_raw_fd(), filename.as_ptr(), 0) } < 0 {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::NotFound {
                    tracing::warn!(%error, "Failed to remove unfinished tool output");
                }
            }
        }
    }
}

#[cfg(unix)]
fn create_output_file(
    base: &Path,
    relative: &Path,
) -> io::Result<(std::fs::File, PendingToolOutput)> {
    use std::ffi::CString;
    use std::io::Write;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::{ffi::OsStrExt, fs::OpenOptionsExt};

    fn name(component: &std::ffi::OsStr) -> io::Result<CString> {
        CString::new(component.as_bytes()).map_err(io::Error::other)
    }
    fn open_at(
        dir: &std::fs::File,
        name: &std::ffi::CStr,
        flags: i32,
    ) -> io::Result<std::fs::File> {
        // SAFETY: the directory descriptor and NUL-terminated name remain valid
        // throughout the call. A successful open returns a newly owned descriptor.
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                0o600,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fd is a successful openat result, owned exclusively here.
        Ok(unsafe { std::fs::File::from_raw_fd(fd) })
    }
    fn directory_at(dir: &std::fs::File, path: &Path) -> io::Result<std::fs::File> {
        let mut dir = dir.try_clone()?;
        for component in path.components() {
            let Component::Normal(component) = component else {
                return Err(io::Error::other("Invalid tool-output path component"));
            };
            let component = name(component)?;
            // SAFETY: the descriptor and name are valid for this call.
            if unsafe { libc::mkdirat(dir.as_raw_fd(), component.as_ptr(), 0o700) } < 0 {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::AlreadyExists {
                    return Err(error);
                }
            }
            dir = open_at(&dir, &component, libc::O_RDONLY | libc::O_DIRECTORY)?;
        }
        Ok(dir)
    }

    let base = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(base)?;
    let root = directory_at(&base, Path::new(TOOL_OUTPUT_ROOT))?;
    let temporary =
        CString::new(format!(".gitignore-{}", uuid::Uuid::new_v4())).expect("UUID has no NUL");
    let mut ignore = open_at(
        &root,
        &temporary,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
    )?;
    let installed = (|| {
        ignore.write_all(b"*\n")?;
        // SAFETY: both names and the held directory descriptor are valid. Rename
        // replaces the directory entry itself, never following its destination.
        if unsafe {
            libc::renameat(
                root.as_raw_fd(),
                temporary.as_ptr(),
                root.as_raw_fd(),
                c".gitignore".as_ptr(),
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })();
    if installed.is_err() {
        // SAFETY: removes only this temporary entry relative to the held root.
        unsafe {
            libc::unlinkat(root.as_raw_fd(), temporary.as_ptr(), 0);
        }
    }
    installed?;
    let parent = directory_at(
        &root,
        relative
            .parent()
            .ok_or_else(|| io::Error::other("Missing tool-output parent"))?,
    )?;
    let filename = relative
        .file_name()
        .ok_or_else(|| io::Error::other("Missing tool-output filename"))?;
    // Exclusive creation also refuses hard links, special files and existing
    // artefacts without ever opening their targets for writing.
    let filename = name(filename)?;
    let file = open_at(
        &parent,
        &filename,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
    )?;
    let pending = PendingToolOutput {
        entry: Some((parent, filename)),
    };
    Ok((file, pending))
}

#[cfg(not(unix))]
fn create_output_file(
    _base: &Path,
    _relative: &Path,
) -> io::Result<(std::fs::File, PendingToolOutput)> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Tool-output storage requires directory-relative file creation",
    ))
}

/// A place the file tools open only through a grant at or beneath it,
/// never through a broader one that contains it — as the sandbox masks it
/// from a command (`turn::masked_paths`): the gateway's own data root, and
/// the stores of keys, credentials and session sockets in the operator's
/// home. A folder the person has wait for their yes by name is one too.
pub(crate) struct PrivatePlace {
    path: PathBuf,
    is_data_root: bool,
    /// Whether it is kept apart only because the person listed it: what is in
    /// it is theirs to know.
    is_listed: bool,
}

/// The private places of the gateway's own host, plus any folders `listed`
/// that wait for the person's yes by name.
pub(crate) fn private_places_of(
    state: &crate::state::AppState,
    listed: Vec<PathBuf>,
) -> Vec<PrivatePlace> {
    // As the sandbox places it (`PolicyRoots::from_environment`).
    let data_root = state
        .config_root
        .canonicalize()
        .unwrap_or_else(|_| state.config_root.clone());
    // Without a home the operator's stores cannot be placed; the data root
    // still can.
    let masked = crate::turn::PolicyRoots::from_environment(&state.config_root)
        .map(|roots| crate::turn::masked_paths(&roots))
        .unwrap_or_else(|_| vec![data_root.clone()]);
    masked
        .into_iter()
        .map(|path| PrivatePlace {
            is_data_root: path == data_root,
            is_listed: false,
            path,
        })
        .chain(listed.into_iter().map(|path| PrivatePlace {
            is_data_root: false,
            is_listed: true,
            path,
        }))
        .collect()
}

/// The private places of the turn and the gateway a tool runs in. A context with no
/// gateway behind it — a device's receiver, a nested tool's — has none:
/// its own host enforces its roots.
pub(crate) fn private_places(ctx: &dyn ToolContext) -> Vec<PrivatePlace> {
    let Some(gateway) = ctx
        .as_any()
        .downcast_ref::<crate::tool_executor::GatewayToolContext>()
    else {
        return Vec::new();
    };
    let Some(state) = gateway.app_state() else {
        return Vec::new();
    };
    let listed = gateway
        .access()
        .map(|access| access.listed_folders())
        .unwrap_or_default();
    private_places_of(state, listed)
}

/// Whether `path`, reached through `root`, is in a private place that root
/// does not open.
pub(crate) fn hidden_from(root: &Path, path: &Path, private: &[PrivatePlace]) -> bool {
    private
        .iter()
        .any(|place| path.starts_with(&place.path) && !root.starts_with(&place.path))
}

/// The places a command that may only look has under `ctx`: those the file
/// tools read, private places left out as they are from them. One that sees
/// names alone still reads what the session's own calls returned.
pub(crate) fn places_to_look(
    ctx: &dyn ToolContext,
    sees: super::looking_shell::Sees,
) -> Result<swage_sandbox::LookOnly, String> {
    use super::looking_shell::Sees;
    let folders = context_roots(ctx, LocationAccess::Read)?;
    let (places, listed) = match sees {
        Sees::Contents => (folders, Vec::new()),
        Sees::Names => (tool_output_read_root(ctx).into_iter().collect(), folders),
    };
    let closed = private_places(ctx).into_iter().flat_map(|place| {
        let leads_to = place.path.canonicalize().ok();
        std::iter::once(place.path).chain(leads_to)
    });
    Ok(swage_sandbox::LookOnly {
        places,
        listed,
        closed: closed.collect(),
    })
}

/// What a person is told a location holds before they allow it, where it
/// is, holds or lies in private places: the data root, then every other
/// private place it reaches, each named once by its outermost path.
fn private_place_note(path: &Path, private: &[PrivatePlace]) -> Option<String> {
    let reached: Vec<&PrivatePlace> = private
        .iter()
        .filter(|place| !place.is_listed)
        .filter(|place| path.starts_with(&place.path) || place.path.starts_with(path))
        .collect();
    let relation = |place: &Path| {
        if path == place {
            "This is"
        } else if path.starts_with(place) {
            "This is inside"
        } else {
            "This contains"
        }
    };
    let mut sentences = Vec::new();
    if let Some(data_root) = reached.iter().find(|place| place.is_data_root) {
        let relation = relation(&data_root.path);
        sentences.push(if relation == "This is" {
            "This is Swage's own data root, which holds its database, its memory pages and its secret store.".to_owned()
        } else {
            format!(
                "{relation} Swage's own data root ({}), which holds its database, its memory pages and its secret store.",
                data_root.path.display()
            )
        });
    }
    let others: Vec<&Path> = reached
        .iter()
        .filter(|place| !place.is_data_root)
        .map(|place| place.path.as_path())
        .collect();
    let outermost: Vec<&Path> = others
        .iter()
        .copied()
        .filter(|place| {
            !others
                .iter()
                .any(|other| other != place && place.starts_with(other))
        })
        .collect();
    const KEPT: &str =
        "keys, credentials or session sockets that commands in the sandbox are never shown";
    match outermost.as_slice() {
        [] => {}
        [place] if path == *place => {
            sentences.push(format!("This is a private place, which holds {KEPT}."))
        }
        [place] => sentences.push(format!(
            "{} a private place ({}), which holds {KEPT}.",
            relation(place),
            place.display()
        )),
        places => sentences.push(format!(
            "This contains private places ({}), which hold {KEPT}.",
            places
                .iter()
                .map(|place| place.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
    (!sentences.is_empty()).then(|| sentences.join(" "))
}

/// What a person is told that `path` holds before they open it
/// ([`private_place_note`]), read from the gateway state directly so callers
/// whose tool context does not carry `GatewayToolContext` (such as an installed
/// program's action) still warn about private places inside `path`.
pub(crate) fn what_it_holds_in(state: &crate::state::AppState, path: &Path) -> Option<String> {
    private_place_note(path, &private_places_of(state, Vec::new()))
}

/// The question whether a turn may use a location, as the person reads it:
/// what it holds that they should know is said beneath.
pub(crate) fn location_question_in(
    state: &crate::state::AppState,
    path: &Path,
    access: LocationAccess,
) -> String {
    let question = format!("Approval required to {access} location: {}", path.display());
    match what_it_holds_in(state, path) {
        Some(holds) => format!("{question}\n\n{holds}"),
        None => question,
    }
}

pub fn location_approval_error(
    tool_name: &str,
    ctx: &dyn ToolContext,
    requested: &str,
    access: LocationAccess,
    directory_target: bool,
) -> ToolError {
    let target = match resolve_request(ctx, requested) {
        Ok(target) => target,
        Err(message) => {
            return ToolError::ExecutionFailed {
                name: tool_name.to_owned(),
                message,
            }
            .before_execution();
        }
    };
    let private = private_places(ctx);
    let root = approval_root_for_request(&target, directory_target);
    // A private place the directory asked about would not open — a masked
    // file such as `~/.netrc` beside it — is asked about itself, so that
    // allowing the question opens what was asked for.
    let path = closed_place_holding(&target, root, &private).unwrap_or_else(|| root.to_owned());
    let holds = private_place_note(&path, &private);
    let within_private = private
        .iter()
        .filter(|place| path.starts_with(&place.path))
        .max_by_key(|place| place.path.components().count())
        .map(|place| place.path.to_string_lossy().into_owned());
    let Some(path) = path.to_str() else {
        return ToolError::ExecutionFailed {
            name: tool_name.to_string(),
            message: format!(
                "Cannot request location approval for a non-UTF-8 path: {}",
                path.display()
            ),
        };
    };
    ToolError::from(swage_core::LocationRequest {
        name: tool_name.to_string(),
        path: path.to_owned(),
        access,
        holds,
        within_private,
        timeout_secs: None,
        timeout_policy: None,
    })
}

/// Resolves a tool path against the current turn's workspace roots.
///
/// Relative paths are interpreted from `ctx.working_directory()`. Absolute
/// paths are accepted only when they remain inside the working directory, one
/// of `ctx.allowed_paths()`, or the `.swage/tool-output` subtree of the
/// output directory or a skill directory. Built-in file tools use
/// this resolver as their runtime permission boundary so location approvals can
/// take effect without rebuilding a sandbox mount set mid-turn. Output and
/// skill grants permit reads only.
pub fn resolve_context_path(
    ctx: &dyn ToolContext,
    requested: &str,
) -> Result<ResolvedToolPath, String> {
    resolve_existing_path(ctx, requested, LocationAccess::Read)
}

/// As [`resolve_context_path`], for a file about to be changed: a folder the
/// run took for reading alone does not reach it.
pub(crate) fn resolve_context_path_to_change(
    ctx: &dyn ToolContext,
    requested: &str,
) -> Result<ResolvedToolPath, String> {
    resolve_existing_path(ctx, requested, LocationAccess::Write)
}

fn resolve_existing_path(
    ctx: &dyn ToolContext,
    requested: &str,
    access: LocationAccess,
) -> Result<ResolvedToolPath, String> {
    let working_directory = granted_root(ctx, ctx.working_directory())?;
    let allowed_roots = context_roots(ctx, access)?;

    let candidate = named_path(&working_directory, requested)?;
    let private = private_places(ctx);
    let mut last_error = None;
    for root in allowed_roots {
        match validate_path(&root, &candidate) {
            Ok(path)
                if !hidden_from(&root, &path, &private)
                    && !beyond_programs_files(ctx, &root, &path, access) =>
            {
                return Ok(ResolvedToolPath { root, path });
            }
            Ok(path) => {
                last_error = Some(format!("Path is in a private place: {}", path.display()));
            }
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| format!("Path is outside the workspace: {requested}")))
}

/// Resolves a not-yet-created tool path against the same permitted roots as
/// `resolve_context_path`; mutations also require a separate write check.
pub fn resolve_new_context_path(
    ctx: &dyn ToolContext,
    requested: &str,
) -> Result<ResolvedToolPath, String> {
    let access = LocationAccess::Write;
    let working_directory = granted_root(ctx, ctx.working_directory())?;
    let allowed_roots = context_roots(ctx, access)?;

    let candidate = named_path(&working_directory, requested)?;
    let private = private_places(ctx);
    let mut last_error = None;
    for root in allowed_roots {
        match validate_new_path(&root, &candidate) {
            Ok(path)
                if !hidden_from(&root, &path, &private)
                    && !beyond_programs_files(ctx, &root, &path, access) =>
            {
                return Ok(ResolvedToolPath { root, path });
            }
            Ok(path) => {
                last_error = Some(format!("Path is in a private place: {}", path.display()));
            }
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| format!("Path is outside the workspace: {requested}")))
}

/// Refuses native file mutations covered by an attachment without write access.
///
/// The gateway checks its attachments before local execution or remote dispatch.
/// Paired machines also apply the limits to the path they actually open.
/// Local sandbox calls have already been checked on this file system.
///
/// A refusal here comes before anything is written, and says so
/// ([`ToolError::before_execution`]): the call is recorded and shown as one
/// that did not run, never as one that may have.
pub async fn require_workspace_write_access(
    ctx: &dyn ToolContext,
    path: &Path,
    tool_name: &str,
) -> Result<(), ToolError> {
    workspace_write_access(ctx, path, tool_name)
        .await
        .map_err(ToolError::before_execution)
}

async fn workspace_write_access(
    ctx: &dyn ToolContext,
    path: &Path,
    tool_name: &str,
) -> Result<(), ToolError> {
    require_runtime_read_only(ctx, path, tool_name)?;
    if let Some(wire) = ctx
        .as_any()
        .downcast_ref::<swage_tool::context::SerializableToolContext>()
    {
        // The device receiver refuses a file change without these limits.
        // A local sandbox uses the same context after gateway preflight.
        if let Some(limits) = &wire.write_limits {
            require_device_write_access(limits, path, tool_name)?;
        }
        return Ok(());
    }
    let attachments = workspace_attachment_access(ctx, tool_name).await?;
    require_placement_write_access(ctx, &attachments, path, tool_name)?;
    require_attachment_write_access(&attachments, path, tool_name)
}

/// Refuse a write by a placed worker into the directory it may only read,
/// save in a folder attached inside it, which has a grant of its own.
fn require_placement_write_access(
    ctx: &dyn ToolContext,
    attachments: &[crate::turn::WorkspaceAttachmentAccess],
    path: &Path,
    tool_name: &str,
) -> Result<(), ToolError> {
    let Some(placement) = ctx
        .as_any()
        .downcast_ref::<crate::tool_executor::GatewayToolContext>()
        .and_then(|gateway| gateway.folders.read_only_placement.as_ref())
        .and_then(|placement| {
            if path.starts_with(placement) {
                Some(placement.clone())
            } else {
                placement
                    .canonicalize()
                    .ok()
                    .filter(|root| path.starts_with(root))
            }
        })
    else {
        return Ok(());
    };
    let granted_inside = attachments.iter().any(|access| {
        access.grant.is_trusted
            && access.grant.can_write
            && access.grant.path != placement
            && access.grant.path.starts_with(&placement)
            && path.starts_with(&access.grant.path)
    });
    if granted_inside {
        return Ok(());
    }
    Err(ToolError::ExecutionFailed {
        name: tool_name.to_owned(),
        message: format!(
            "Permission denied: this session may only read {}: {}",
            placement.display(),
            path.display()
        ),
    })
}

async fn workspace_attachment_access(
    ctx: &dyn ToolContext,
    tool_name: &str,
) -> Result<Vec<crate::turn::WorkspaceAttachmentAccess>, ToolError> {
    let Some(gateway) = ctx
        .as_any()
        .downcast_ref::<crate::tool_executor::GatewayToolContext>()
    else {
        return Err(ToolError::ExecutionFailed {
            name: tool_name.to_owned(),
            message: "Permission denied: cannot establish workspace write access without gateway attachment permissions".into(),
        });
    };
    let failure = |message: String| ToolError::ExecutionFailed {
        name: tool_name.to_owned(),
        message,
    };
    let session_id = uuid::Uuid::parse_str(ctx.session_id())
        .map_err(|error| failure(format!("Cannot check workspace write access: {error}")))?;
    let session = gateway
        .storage()
        .get_session(session_id)
        .await
        .map_err(|error| failure(format!("Cannot check workspace write access: {error}")))?
        .ok_or_else(|| failure("Cannot check workspace write access: session is missing".into()))?;
    let attachments =
        crate::turn::load_workspace_attachment_access(gateway.storage(), session.topic_id)
            .await
            .map_err(|error| failure(format!("Cannot check workspace write access: {error}")))?;
    Ok(attachments)
}

/// A narrower attachment overrides its parent. Read-only wins a tie.
fn write_priority(root: &Path, can_write: bool) -> (usize, bool) {
    (root.components().count(), !can_write)
}

/// Compare the destination the file tool will open with the folders as
/// they are on this machine. A link can carry a restriction, never a grant.
fn require_device_write_access(
    limits: &[DeviceWriteLimit],
    path: &Path,
    tool_name: &str,
) -> Result<(), ToolError> {
    let failure = |message| ToolError::ExecutionFailed {
        name: tool_name.to_owned(),
        message,
    };
    let mut matching = Vec::new();
    for limit in limits {
        let root = resolve_existing_prefix(&limit.path, &limit.path.to_string_lossy())
            .map_err(|error| failure(format!("Cannot check workspace write access: {error}")))?;
        if path.starts_with(&root) && (!limit.can_write || root == limit.path) {
            matching.push((root, limit.can_write));
        }
    }
    let Some((root, can_write)) = matching
        .into_iter()
        .max_by_key(|(root, can_write)| write_priority(root, *can_write))
    else {
        return Ok(());
    };
    if !root.is_dir() {
        return Err(failure(format!(
            "Nothing was written. The attached folder {} is missing on this device.",
            root.display()
        )));
    }
    if !can_write {
        return Err(failure(format!(
            "Nothing was written. The workspace at {} has read-only access on this device.",
            root.display()
        )));
    }
    Ok(())
}

fn require_attachment_write_access(
    attachments: &[crate::turn::WorkspaceAttachmentAccess],
    path: &Path,
    tool_name: &str,
) -> Result<(), ToolError> {
    let failure = |message| ToolError::ExecutionFailed {
        name: tool_name.to_owned(),
        message,
    };
    let effective = attachments
        .iter()
        // A folder whose trust was taken away grants no write, but one that is
        // missing is still not to be made again.
        .filter(|access| access.grant.is_trusted || !access.grant.can_write || !access.is_present())
        .filter_map(|access| {
            let root = match &access.place {
                WorkspacePlace::Here => access.grant.path.clone(),
                // A folder above it may be a link by now, which the path of
                // the write was resolved through.
                WorkspacePlace::Gone => {
                    resolve_existing_prefix(&access.grant.path, &access.attachment.path)
                        .unwrap_or_else(|_| access.grant.path.clone())
                }
                // Its limit holds where the link leads. Its grant does not: a
                // write there is another grant's to allow.
                WorkspacePlace::LeadsTo(place) if !access.grant.can_write => place.clone(),
                WorkspacePlace::LeadsTo(_) => return None,
            };
            path.starts_with(&root).then_some((root, access))
        })
        .max_by_key(|(root, access)| write_priority(root, access.grant.can_write));
    if let Some((_, access)) = &effective
        && access.place == WorkspacePlace::Gone
    {
        return Err(failure(format!(
            "Nothing was written: workspace '{}' is no longer at {}, and a write there would start an empty folder in its place",
            access.attachment.label,
            access.grant.path.display()
        )));
    }
    if let Some((_, access)) = effective
        && !access.grant.can_write
    {
        let led = match &access.place {
            WorkspacePlace::LeadsTo(place) => format!(
                " (its path {} now leads to {})",
                access.grant.path.display(),
                place.display()
            ),
            WorkspacePlace::Here | WorkspacePlace::Gone => String::new(),
        };
        return Err(failure(format!(
            "Permission denied: workspace '{}' has read-only access{led}: {}",
            access.attachment.label,
            path.display()
        )));
    }
    Ok(())
}

/// The paths a native file tool's call would write to, as it names them.
fn native_write_paths<'a>(tool_name: &str, params: &'a Value) -> Result<Vec<&'a str>, ToolError> {
    match tool_name {
        "file_write" => Ok(params["path"].as_str().into_iter().collect()),
        "file_edit" => params["changes"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|change| super::file_edit::parse_change_path(change, tool_name))
            .collect(),
        _ => Ok(Vec::new()),
    }
}

/// Refuses a native file mutation in a folder `held`, the account of a run
/// whose work came with limits, does not have for writing, as one outside
/// every folder the call may work in is refused: by asking for it. `opened`
/// are the folders opened to this call since the run began.
pub(crate) fn require_open_for_writing(
    held: &swage_tool::run_access::RunAccess,
    opened: &[PathBuf],
    tool_name: &str,
    params: &Value,
    ctx: &dyn ToolContext,
) -> Result<(), ToolError> {
    for requested in native_write_paths(tool_name, params)? {
        if !is_open_for_writing(held, opened, requested, ctx) {
            return Err(location_approval_error(
                tool_name,
                ctx,
                requested,
                LocationAccess::Write,
                false,
            ));
        }
    }
    Ok(())
}

fn is_open_for_writing(
    held: &swage_tool::run_access::RunAccess,
    opened: &[PathBuf],
    requested: &str,
    ctx: &dyn ToolContext,
) -> bool {
    use swage_protocol::client::resource::{Resource, Standing};
    let Ok(path) = resolve_request(ctx, requested) else {
        // The tool says itself what is wrong with the path.
        return true;
    };
    opened.iter().any(|folder| path.starts_with(folder))
        || path.to_str().is_some_and(|path| {
            held.standing(&Resource::folder(path, LocationAccess::Write)) == Standing::Has
        })
}

/// Whether `tool_name` is a file tool, which finds a place shut to it as it
/// runs and asks for it then.
pub(crate) fn asks_for_its_places(tool_name: &str) -> bool {
    matches!(tool_name, "file_write" | "file_edit" | "file_read")
}

/// The places that such a call would find shut under `ctx`, the context it
/// would run in, as it would then ask for them. `held` and `opened` are as for
/// [`require_open_for_writing`].
pub(crate) fn places_shut_to(
    tool_name: &str,
    params: &Value,
    held: Option<&swage_tool::run_access::RunAccess>,
    opened: &[PathBuf],
    ctx: &dyn ToolContext,
) -> Vec<swage_protocol::client::resource::Resource> {
    use LocationAccess::{Read, Write};
    let writes = native_write_paths(tool_name, params).unwrap_or_default();
    let shut_to_writes = writes.into_iter().filter_map(|path| {
        let found = if tool_name == "file_edit" {
            resolve_context_path_to_change(ctx, path)
        } else {
            resolve_new_context_path(ctx, path)
        };
        let open =
            found.is_ok() && held.is_none_or(|held| is_open_for_writing(held, opened, path, ctx));
        (!open).then_some((path, Write))
    });
    let read = params["path"].as_str().filter(|_| tool_name == "file_read");
    let shut_to_reads = read
        .filter(|path| resolve_context_path(ctx, path).is_err())
        .map(|path| (path, Read));
    shut_to_writes
        .chain(shut_to_reads)
        .filter_map(|(path, access)| {
            match location_approval_error(tool_name, ctx, path, access, false) {
                ToolError::RequiresLocationApproval { request } => Some(
                    swage_protocol::client::resource::Resource::folder(request.path, access),
                ),
                _ => None,
            }
        })
        .collect()
}

/// Check the gateway's limits and return the same call's folder permissions
/// for the device to enforce. No list is sent for other tools.
/// A refusal says that the call did not run, as
/// [`require_workspace_write_access`]'s does.
pub(crate) async fn require_native_file_write_access(
    tool_name: &str,
    params: &Value,
    ctx: &dyn ToolContext,
    device_owned: bool,
) -> Result<Option<Vec<DeviceWriteLimit>>, ToolError> {
    native_file_write_access(tool_name, params, ctx, device_owned)
        .await
        .map_err(ToolError::before_execution)
}

async fn native_file_write_access(
    tool_name: &str,
    params: &Value,
    ctx: &dyn ToolContext,
    device_owned: bool,
) -> Result<Option<Vec<DeviceWriteLimit>>, ToolError> {
    let paths = native_write_paths(tool_name, params)?;
    if paths.is_empty() {
        return Ok(None);
    }
    let attachments = workspace_attachment_access(ctx, tool_name).await?;
    for requested in paths {
        // The home folder there is the device's to know, and so whether a
        // read-only workspace holds the file would be a guess here.
        if device_owned && requested.starts_with("~/") {
            return Err(ToolError::ExecutionFailed {
                name: tool_name.to_owned(),
                message: format!(
                    "Nothing was written: give the whole path of {requested}, from `/`, or \
                     `./{requested}` for a file in a folder named `~` in the working directory. \
                     `~/` is not read for a file on another device"
                ),
            });
        }
        let raw = named_path(ctx.working_directory(), requested).map_err(|message| {
            ToolError::ExecutionFailed {
                name: tool_name.to_owned(),
                message,
            }
        })?;
        if device_owned {
            let normalised = normalise_path(&raw);
            if !attachments.iter().any(|access| {
                normalised.starts_with(&access.grant.path)
                    || normalised.starts_with(Path::new(&access.attachment.path))
            }) {
                // A worktree can be outside every attachment. Its placement
                // still limits writes, even though only the paired machine
                // can resolve the requested path.
                require_placement_write_access(ctx, &attachments, &normalised, tool_name)?;
                continue;
            }
        }
        let path = resolve_existing_prefix(&raw, requested).map_err(|message| {
            ToolError::ExecutionFailed {
                name: tool_name.to_owned(),
                message,
            }
        })?;
        require_runtime_read_only(ctx, &path, tool_name)?;
        require_placement_write_access(ctx, &attachments, &path, tool_name)?;
        require_attachment_write_access(&attachments, &path, tool_name)?;
    }
    if !device_owned {
        return Ok(None);
    }

    // Send the declared paths, never the gateway's reading of a link in
    // them. A writable attachment can lift a parent limit only if it still
    // grants access. Taking trust away does not lift a read-only limit.
    let mut limits: Vec<_> = attachments
        .into_iter()
        .filter(|access| !access.grant.can_write || access.grant.is_trusted || !access.is_present())
        .map(|access| DeviceWriteLimit {
            can_write: access.grant.can_write && access.grant.is_trusted && access.is_present(),
            path: access.grant.path,
        })
        .collect();
    if let Some(placement) = ctx
        .as_any()
        .downcast_ref::<crate::tool_executor::GatewayToolContext>()
        .and_then(|gateway| gateway.folders.read_only_placement.as_ref())
    {
        limits.push(DeviceWriteLimit {
            path: placement.clone(),
            can_write: false,
        });
    }
    Ok(Some(limits))
}

#[cfg(test)]
pub(crate) fn writable_test_context(
    working_directory: &Path,
    allowed_paths: Vec<PathBuf>,
) -> crate::tool_executor::GatewayToolContext {
    use std::sync::Arc;
    use swage_storage::{NewSession, SessionOrigin, SessionStore, SqliteStorage, TopicStore};
    let storage = Arc::new(SqliteStorage::in_memory().expect("test storage"));
    let session = futures::executor::block_on(async {
        let topic = storage.general_scope().await.expect("general scope");
        storage
            .create_session(NewSession {
                topic_id: topic.id,
                agent_id: "agent-test".into(),
                origin: SessionOrigin::Direct,
                metadata: None,
                active_workspace_attachment_id: None,
            })
            .await
            .expect("session")
    });
    let mut base = swage_tool::context::MockToolContext::new("agent-test", session.id.to_string());
    base.working_directory = working_directory.to_path_buf();
    base.allowed_paths = allowed_paths;
    let (tx, _) = tokio::sync::mpsc::unbounded_channel();
    crate::tool_executor::GatewayToolContext::new(&base, tx, storage)
}

/// Validates that `requested` resolves to a path inside `workspace_root`.
///
/// Returns the resolved absolute path on success, or an error message if
/// the path escapes the workspace (via `..`, absolute paths, or symlinks).
///
/// Works with both existing and not-yet-existing paths, following symlinks
/// before resolving `..` components so paths match the operating system's
/// resolution. Symlink targets are checked even when their final path does
/// not exist yet.
pub fn validate_path(
    workspace_root: &Path,
    requested: impl AsRef<Path>,
) -> Result<PathBuf, String> {
    let requested = requested.as_ref();
    let display = requested.display();
    // The workspace root itself must be canonical so starts_with is reliable.
    let canonical_root = workspace_root
        .canonicalize()
        .unwrap_or_else(|_| workspace_root.to_path_buf());
    // Absolute paths are only accepted if they fall inside the workspace root.
    let raw = if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        canonical_root.join(requested)
    };

    let resolved = resolve_existing_prefix(&raw, &display.to_string())?;
    if !resolved.starts_with(&canonical_root) {
        return Err(format!("Path is outside the workspace: {display}"));
    }

    Ok(resolved)
}

/// Validates a not-yet-created path without allowing symlink ancestors to
/// redirect the final write outside the workspace.
pub fn validate_new_path(
    workspace_root: &Path,
    requested: impl AsRef<Path>,
) -> Result<PathBuf, String> {
    let requested = requested.as_ref();
    let resolved = validate_path(workspace_root, requested)?;
    if resolved.file_name().is_none() {
        return Err(format!("Path has no file name: {}", requested.display()));
    }
    Ok(resolved)
}

/// A file as the file tools see it: text content, or a binary file recognised
/// from its leading sample.
pub enum FileContent {
    Text(Vec<u8>),
    Binary { len: Option<u64> },
}

/// File tools operate on finite files. Opening a FIFO normally would wait
/// for a peer before the caller could even inspect the descriptor.
pub(crate) fn open_for_read(path: &Path) -> io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    regular_file(options.open(path)?)
}

fn regular_file(file: std::fs::File) -> io::Result<std::fs::File> {
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("expected a regular file"));
    }
    Ok(file)
}

/// Reads a file for a file tool. Text is read whole; a binary file is never
/// read past its classification sample, so a multi-gigabyte model or archive
/// costs a few kilobytes rather than its size in memory.
pub async fn read_file_content(path: &Path) -> io::Result<FileContent> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut file = open_for_read(&path)?;
        match read_text_sample(&mut file)? {
            Some(mut bytes) => {
                file.read_to_end(&mut bytes)?;
                Ok(FileContent::Text(bytes))
            }
            None => Ok(FileContent::Binary {
                len: match file.metadata()?.len() {
                    0 => None,
                    len => Some(len),
                },
            }),
        }
    })
    .await
    .map_err(io::Error::other)?
}

/// A binary classification implies non-empty content. Zero metadata length
/// on virtual files therefore means that the byte length is unknown.
pub fn binary_size_description(len: Option<u64>) -> String {
    len.map(|len| format!("{len} bytes"))
        .unwrap_or_else(|| "unknown byte length".into())
}

/// Track the same prefix file_read inspects, including enough bytes to
/// complete a split UTF-8 character. A NUL anywhere makes a saved stream
/// unsuitable for a text follow-up, even outside the initial sample.
#[derive(Default)]
pub(super) struct OutputSample {
    prefix: Vec<u8>,
    has_nul: bool,
}

impl OutputSample {
    pub(super) fn record(&mut self, bytes: &[u8]) {
        self.has_nul |= bytes.contains(&0);
        let space = BINARY_SAMPLE_BYTES + 3 - self.prefix.len();
        self.prefix
            .extend_from_slice(&bytes[..bytes.len().min(space)]);
    }

    pub(super) fn is_text(&self) -> bool {
        !self.has_nul
            && read_text_sample(&mut self.prefix.as_slice())
                .expect("reading a byte slice cannot fail")
                .is_some()
    }
}

/// Reads the classification sample from the start of `source`, returning it
/// for text and `None` for binary content. A NUL in the sample marks binary
/// content. Valid UTF-8 is text. For malformed UTF-8, the rounded-down
/// percentage of non-ASCII bytes must be 30 or less for the sample to be text.
pub fn read_text_sample(source: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
    let mut sample = Vec::with_capacity(BINARY_SAMPLE_BYTES);
    source
        .by_ref()
        .take(BINARY_SAMPLE_BYTES as u64)
        .read_to_end(&mut sample)?;
    if sample.contains(&0) {
        return Ok(None);
    }
    let sample_len = sample.len();
    let error = match std::str::from_utf8(&sample) {
        Ok(_) => return Ok(Some(sample)),
        Err(error) => error,
    };
    if error.error_len().is_none() && sample_len == BINARY_SAMPLE_BYTES {
        // The sample ends inside a character. Read just enough to finish it.
        let incomplete = &sample[error.valid_up_to()..];
        let remaining = incomplete[0].leading_ones() as usize - incomplete.len();
        source.take(remaining as u64).read_to_end(&mut sample)?;
        if std::str::from_utf8(&sample[error.valid_up_to()..]).is_ok() {
            return Ok(Some(sample));
        }
    }

    let non_ascii = sample[..sample_len]
        .iter()
        .filter(|b| !b.is_ascii())
        .count();
    Ok((non_ascii * 100 / sample_len <= 30).then_some(sample))
}

/// Truncates `content` to at most `max_bytes` bytes at a valid UTF-8 boundary.
///
/// Returns `(truncated_content, was_truncated, total_bytes)`. When truncation
/// occurs the returned string ends on a character boundary so it is always
/// valid UTF-8.
pub fn truncate_output(content: &str, max_bytes: usize) -> (String, bool, usize) {
    let total = content.len();

    if total <= max_bytes {
        return (content.to_string(), false, total);
    }

    // Find the largest byte index ≤ max_bytes that is a char boundary.
    let mut cut = max_bytes;
    while cut > 0 && !content.is_char_boundary(cut) {
        cut -= 1;
    }

    (content[..cut].to_string(), true, total)
}

/// Builds the standard JSON result for tools that may shorten textual output.
///
/// `output` is always capped before it is returned. Truncation metadata is only
/// included when bytes were actually omitted, preserving the long-standing shape
/// for ordinary small results while making shortened responses explicit.
pub fn truncated_output_value(content: &str, max_bytes: usize) -> Value {
    let (output, truncated, total_bytes) = truncate_output(content, max_bytes);
    if truncated {
        let mut result = json!({
            "output": output,
            "truncated": true,
            "total_bytes": total_bytes,
        });
        super::cut_edges::note_cut(
            &mut result,
            super::cut_edges::TextCut::Leading {
                replacement_widths: Vec::new(),
            },
        );
        result
    } else {
        json!({ "output": output })
    }
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

/// Normalises a path lexically without touching the host filesystem, used
/// only for remote device-owned paths that lie outside gateway attachments.
fn normalise_path(path: &Path) -> PathBuf {
    let mut stack: Vec<Component> = Vec::new();

    for component in path.components() {
        match component {
            // Skip `.` — it contributes nothing.
            Component::CurDir => {}
            // `..` pops the last component unless we're at the root.
            Component::ParentDir => {
                // Only pop non-root, non-prefix components.
                match stack.last() {
                    Some(Component::RootDir) | Some(Component::Prefix(_)) | None => {
                        // Cannot go above root or prefix — keep the `..` to
                        // preserve semantics (the starts_with check will catch it).
                        stack.push(component);
                    }
                    Some(Component::ParentDir) => {
                        // Already accumulated `..` — stack another.
                        stack.push(component);
                    }
                    _ => {
                        stack.pop();
                    }
                }
            }
            c => stack.push(c),
        }
    }

    stack.iter().collect()
}

/// What the turn took or was allowed since it began, where the context is a
/// gateway's.
fn taken_places(ctx: &dyn ToolContext) -> &[(PathBuf, LocationAccess)] {
    ctx.as_any()
        .downcast_ref::<crate::tool_executor::GatewayToolContext>()
        .map_or(&[], |gateway| gateway.taken_places.as_slice())
}

/// Whether `path` is one of the person's own files, and `root` the home
/// folder the run was given: that opens what programs keep there
/// (`run_access::programs_keep`), a file directly in it among them. The home
/// folder is an allowed path, which is open whole, only where the person
/// attached it.
fn beyond_programs_files(
    ctx: &dyn ToolContext,
    root: &Path,
    path: &Path,
    access: LocationAccess,
) -> bool {
    access == LocationAccess::Write
        && !ctx.allowed_paths().iter().any(|allowed| allowed == root)
        && ctx.working_directory() != root
        && crate::turn::home_folder().is_some_and(|home| {
            root == home
                && path.parent() != Some(root)
                && !swage_tool::run_access::programs_keep(&home, path)
        })
}

/// The path `path` comes to where the end of it does not exist yet.
pub(crate) fn resolve_missing(path: &Path) -> Option<PathBuf> {
    resolve_existing_prefix(path, &path.to_string_lossy()).ok()
}

fn context_roots(ctx: &dyn ToolContext, access: LocationAccess) -> Result<Vec<PathBuf>, String> {
    let folders = ctx
        .as_any()
        .downcast_ref::<crate::tool_executor::GatewayToolContext>()
        .map(|gateway| &gateway.folders);
    let mut roots = Vec::new();
    if !folders.is_some_and(|folders| folders.working_folder_withdrawn) {
        roots.push(granted_root(ctx, ctx.working_directory())?);
    }
    let taken = taken_places(ctx)
        .iter()
        .filter(|(_, taken)| taken.includes(access))
        .map(|(path, _)| path);
    for path in ctx.allowed_paths().iter().chain(taken) {
        if let Some(root) = root_at(ctx, path)?
            && !roots.contains(&root)
        {
            roots.push(root);
        }
    }
    // An attached folder that cannot be looked at opens nothing, and closes
    // none of the others.
    for path in folders.into_iter().flat_map(|folders| &folders.roots) {
        if let Ok(Some(root)) = root_at(ctx, path)
            && !roots.contains(&root)
        {
            roots.push(root);
        }
    }
    if let Some(root) = tool_output_read_root(ctx)
        && !roots.contains(&root)
    {
        roots.push(root);
    }
    if let Some(root) = shipped_skill_read_root(ctx)
        && !roots.contains(&root)
    {
        roots.push(root);
    }
    roots.extend(active_skill_read_roots(ctx));
    Ok(roots)
}

/// The place a granted `path` opens, or `None` where it now leads to one the
/// grant was not for.
fn root_at(ctx: &dyn ToolContext, path: &Path) -> Result<Option<PathBuf>, String> {
    if leads_away(ctx, path).is_some() {
        return Ok(None);
    }
    if !path.exists() {
        return resolve_existing_prefix(path, &path.to_string_lossy()).map(Some);
    }
    if path.is_file() {
        // A single file allowed on its own, such as a masked one the person
        // was asked about.
        return path
            .canonicalize()
            .map(Some)
            .map_err(|error| format!("Granted file is unavailable: {}: {error}", path.display()));
    }
    canonical_existing_root(path).map(Some)
}

fn active_skill_read_roots(ctx: &dyn ToolContext) -> Vec<PathBuf> {
    let Some(gateway) = ctx
        .as_any()
        .downcast_ref::<crate::tool_executor::GatewayToolContext>()
    else {
        return Vec::new();
    };
    gateway.app_state().map_or_else(Vec::new, |state| {
        gateway.skill_files.read_roots(&state.config_root)
    })
}

fn shipped_skill_read_root(ctx: &dyn ToolContext) -> Option<PathBuf> {
    let gateway = ctx
        .as_any()
        .downcast_ref::<crate::tool_executor::GatewayToolContext>()?;
    let data_root = canonical_existing_root(&gateway.app_state()?.config_root).ok()?;
    let expected = crate::shipped_skill_projection::root(&data_root);
    let resolved = validate_path(&data_root, expected.to_str()?).ok()?;
    // A linked generated directory or projection must not confer authority on
    // another location, even one beneath the data root.
    (resolved == expected && resolved.is_dir()).then_some(resolved)
}

/// The file that places what stands around provider calls
/// (`swage_config::ProviderCallPlacement`), at its path under the resolved
/// data root, whether or not it exists. No grant opens it to a write, the
/// data root's included, so a file tool can neither place a wrapper nor take
/// one off, which the settings save does under its own approval: a write target is compared once resolved, so the path is refused by
/// any name that resolves to it, and a target that is the same file under
/// another name is refused by [`is_provider_call_placement`].
fn provider_call_placement_file(ctx: &dyn ToolContext) -> Option<PathBuf> {
    let gateway = ctx
        .as_any()
        .downcast_ref::<crate::tool_executor::GatewayToolContext>()?;
    let state = gateway.app_state()?;
    if let Some(held) = &state.provider_call_placement_file {
        return Some(held.path().to_path_buf());
    }
    let data_root = canonical_existing_root(&state.config_root).ok()?;
    Some(swage_config::ProviderCallPlacement::path(&data_root))
}

/// Whether `path` is the placement file: its path, or the same file under
/// another name (a hard link).
fn is_provider_call_placement(placement: &Path, path: &Path) -> bool {
    if path == placement {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if let (Ok(placed), Ok(target)) = (
            std::fs::symlink_metadata(placement),
            std::fs::metadata(path),
        ) {
            return placed.dev() == target.dev() && placed.ino() == target.ino();
        }
    }
    false
}

/// How [`open_beneath_for_write`] opens the file a native tool changes.
#[derive(Debug, Clone, Copy)]
pub(crate) enum WriteOpening {
    /// An existing file, as it is.
    Existing,
    /// The file and any directory missing above it are made where absent.
    Create,
    /// As `Create`, with every write going to the file's end.
    CreateAppending,
}

/// Open `path`, which lies beneath the permitted `root` it was resolved
/// against, or is that place itself, for writing. Each directory below the
/// nearest existing directory at or above `root` is opened from the one
/// above it and never through a link, as the file itself is, so a
/// directory replaced by a link after the path's write access was checked
/// cannot carry the write outside `root`.
#[cfg(unix)]
pub(crate) fn open_beneath_for_write(
    root: &Path,
    path: &Path,
    opening: WriteOpening,
) -> io::Result<std::fs::File> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::{ffi::OsStrExt, fs::OpenOptionsExt};

    let at = |dir: &std::fs::File, name: &CString, flags: i32| -> io::Result<std::fs::File> {
        // SAFETY: the directory descriptor and NUL-terminated name remain
        // valid throughout the call; a successful open returns a newly owned
        // descriptor.
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                0o666,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fd is a successful openat result, owned exclusively here.
        Ok(unsafe { std::fs::File::from_raw_fd(fd) })
    };
    let outside = || {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the path is not beneath the place it was permitted in",
        )
    };
    // A place permitted as a single file, or one not made yet, is reached
    // from the nearest directory above it that exists.
    let mut anchor = root;
    while !anchor.is_dir() {
        anchor = anchor.parent().ok_or_else(outside)?;
    }
    if !path.starts_with(root) {
        return Err(outside());
    }
    let relative = path.strip_prefix(anchor).map_err(|_| outside())?;
    let mut names = Vec::new();
    for component in relative.components() {
        let Component::Normal(component) = component else {
            return Err(outside());
        };
        names.push(CString::new(component.as_bytes()).map_err(io::Error::other)?);
    }
    let file_name = names.pop().ok_or_else(outside)?;
    let create = !matches!(opening, WriteOpening::Existing);
    let mut dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(anchor)?;
    for name in &names {
        // SAFETY: the descriptor and name are valid for this call.
        if create && unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o777) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error);
            }
        }
        dir = at(&dir, name, libc::O_RDONLY | libc::O_DIRECTORY)?;
    }
    let flags = libc::O_WRONLY
        | libc::O_NONBLOCK
        | libc::O_NOCTTY
        | match opening {
            WriteOpening::Existing => 0,
            WriteOpening::Create => libc::O_CREAT,
            WriteOpening::CreateAppending => libc::O_CREAT | libc::O_APPEND,
        };
    regular_file(at(&dir, &file_name, flags)?)
}

#[cfg(not(unix))]
pub(crate) fn open_beneath_for_write(
    root: &Path,
    path: &Path,
    opening: WriteOpening,
) -> io::Result<std::fs::File> {
    let _ = root;
    let mut options = std::fs::OpenOptions::new();
    options.write(true);
    if !matches!(opening, WriteOpening::Existing) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        options.create(true);
    }
    options.append(matches!(opening, WriteOpening::CreateAppending));
    options.open(path)
}

/// One open file's new contents for [`write_whole`].
pub(crate) struct WholeWrite {
    pub(crate) file: std::fs::File,
    pub(crate) contents: Vec<u8>,
    /// Whether the contents replace what the file holds, rather than
    /// following it.
    pub(crate) replace: bool,
}

/// Write each file's new contents in turn, stopping at the first that
/// fails, whose index is given with its error. The writes run on a thread
/// of their own: once begun they finish even where the tool's caller stops
/// waiting for them, so a Stop never leaves a file emptied or half written.
pub(crate) async fn write_whole(writes: Vec<WholeWrite>) -> Result<(), (usize, io::Error)> {
    tokio::task::spawn_blocking(move || {
        for (index, mut write) in writes.into_iter().enumerate() {
            use std::io::Write as _;
            (|| {
                if write.replace {
                    write.file.set_len(0)?;
                }
                write.file.write_all(&write.contents)?;
                write.file.flush()
            })()
            .map_err(|error| (index, error))?;
        }
        Ok(())
    })
    .await
    .unwrap_or_else(|error| Err((0, io::Error::other(error))))
}

/// Check the descriptor that will be changed. A path can name a different
/// file by the time the tool opens it.
#[cfg(unix)]
pub(super) fn require_open_file_not_placement(
    ctx: &dyn ToolContext,
    metadata: &std::fs::Metadata,
) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt as _;

    let same_file = |placed: std::fs::Metadata| {
        placed.dev() == metadata.dev() && placed.ino() == metadata.ino()
    };
    let held = ctx
        .as_any()
        .downcast_ref::<crate::tool_executor::GatewayToolContext>()
        .and_then(|ctx| ctx.app_state())
        .and_then(|state| state.provider_call_placement_file.as_ref())
        .map(|held| held.file().metadata())
        .transpose()?;
    let at_path = provider_call_placement_file(ctx).and_then(|path| std::fs::metadata(path).ok());
    if held.is_some_and(same_file) || at_path.is_some_and(same_file) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "what stands around provider calls is changed in Settings, not through its file",
        ));
    }
    Ok(())
}

/// Only the artefact subtree confers read authority. A linked output directory
/// cannot turn a different scratch subtree into an implicit file-tool grant.
fn tool_output_read_root(ctx: &dyn ToolContext) -> Option<PathBuf> {
    let base = ctx
        .tool_output_directory()
        .unwrap_or_else(|| ctx.working_directory());
    let expected = canonical_existing_root(base).ok()?.join(TOOL_OUTPUT_ROOT);
    let resolved = validate_path(base, TOOL_OUTPUT_ROOT).ok()?;
    (resolved == expected).then_some(resolved)
}

fn require_runtime_read_only(
    ctx: &dyn ToolContext,
    path: &Path,
    tool_name: &str,
) -> Result<(), ToolError> {
    if shipped_skill_read_root(ctx).is_some_and(|root| path.starts_with(root)) {
        return Err(ToolError::ExecutionFailed {
            name: tool_name.to_owned(),
            message: format!(
                "Permission denied: shipped skills have read-only access: {}",
                path.display()
            ),
        });
    }
    if active_skill_read_roots(ctx)
        .iter()
        .any(|root| path.starts_with(root))
    {
        return Err(ToolError::ExecutionFailed {
            name: tool_name.to_owned(),
            message: format!(
                "Permission denied: active skills have read-only access: {}",
                path.display()
            ),
        });
    }
    if provider_call_placement_file(ctx).is_some_and(|file| is_provider_call_placement(&file, path))
    {
        return Err(ToolError::ExecutionFailed {
            name: tool_name.to_owned(),
            message: format!(
                "Permission denied: what stands around provider calls is changed in Settings, under Providers, not by writing {}",
                path.display()
            ),
        });
    }
    if tool_output_read_root(ctx).is_some_and(|root| path.starts_with(root)) {
        return Err(ToolError::ExecutionFailed {
            name: tool_name.to_owned(),
            message: format!(
                "Permission denied: tool-output artefacts have read-only access: {}",
                path.display()
            ),
        });
    }
    Ok(())
}

/// Where `path`, a path access was granted at, leads by now if a link put into
/// it since takes it somewhere else; `None` while it names the place it did,
/// whether or not anything is there. A grant is of the place and not of
/// wherever its path is made to point, and its path is recorded with every
/// link in it resolved, so any it holds now is a later one.
pub(crate) fn led_elsewhere(path: &Path) -> Option<PathBuf> {
    resolve_existing_prefix(path, &path.to_string_lossy())
        .ok()
        .filter(|place| place != path)
}

/// [`led_elsewhere`] for a path that may be a folder Swage made for a session
/// or a worker. Its path hangs off the data root as that is configured, so a
/// link at the data root, or at one of Swage's own folders beneath it, is the
/// operator's: they keep those on another disk. Links are judged from the
/// folder Swage made downwards, and any other path under the data root is the
/// gateway's own.
pub(crate) fn led_elsewhere_under(data_root: &Path, path: &Path) -> Option<PathBuf> {
    led_elsewhere(&place_given(data_root, path)?)
}

/// The place `path` still names, with the operator's own links resolved, or
/// `None` where a link put into it since leads elsewhere. What is compared is
/// what is returned: a caller that resolved the path again could follow a
/// link put there between the two.
pub(crate) fn place_still_named(data_root: &Path, path: &Path) -> Option<PathBuf> {
    match place_given(data_root, path) {
        Some(place) => led_elsewhere(&place).is_none().then_some(place),
        None => path.canonicalize().ok(),
    }
}

/// The place `path` named when it was recorded, by the links that are the
/// operator's, or `None` for a path of the gateway's own under the data root.
fn place_given(data_root: &Path, path: &Path) -> Option<PathBuf> {
    if !path.starts_with(data_root) {
        return Some(path.to_path_buf());
    }
    let holder = holder_of_a_made_folder(data_root, path)?;
    let below = path.strip_prefix(&holder).ok()?;
    Some(holder.canonicalize().ok()?.join(below))
}

/// The folder under `data_root` in which Swage made the one that `path` is or
/// is in: a scope's session folders, or one owner's worktrees.
fn holder_of_a_made_folder(data_root: &Path, path: &Path) -> Option<PathBuf> {
    let worktrees = data_root.join(crate::worktree::WORKTREES_DIR);
    if let Ok(below) = path.strip_prefix(&worktrees) {
        return Some(worktrees.join(below.components().next()?));
    }
    let scratch = data_root.join("scratch");
    path.ancestors()
        .skip(1)
        .filter(|folder| folder.starts_with(&scratch))
        .filter(|folder| folder.ends_with(crate::turn::SESSION_FOLDERS_DIR))
        .last()
        .map(Path::to_path_buf)
}

/// [`led_elsewhere_under`] for a root of the turn `ctx` serves. The turn's
/// folders are looked at as it starts; this holds one replaced while it runs.
/// A context with no gateway behind it leaves the check to its host.
fn leads_away(ctx: &dyn ToolContext, path: &Path) -> Option<PathBuf> {
    let state = ctx
        .as_any()
        .downcast_ref::<crate::tool_executor::GatewayToolContext>()?
        .app_state()?;
    led_elsewhere_under(&state.config_root, path)
}

/// The turn's working folder `path`, or why it is not to be worked in.
fn granted_root(ctx: &dyn ToolContext, path: &Path) -> Result<PathBuf, String> {
    match leads_away(ctx, path) {
        Some(place) => Err(format!(
            "{} now leads to {}, which this session was not given",
            path.display(),
            place.display()
        )),
        None => canonical_existing_root(path),
    }
}

fn canonical_existing_root(path: &Path) -> Result<PathBuf, String> {
    let root = path
        .canonicalize()
        .map_err(|error| format!("Workspace root is unavailable: {}: {error}", path.display()))?;
    if !root.is_dir() {
        return Err(format!(
            "Workspace root is not a directory: {}",
            path.display()
        ));
    }
    Ok(root)
}

fn sanitise_path_segment(value: &str) -> String {
    let segment = value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.') {
                character
            } else {
                '_'
            }
        })
        .collect::<String>();
    if segment.is_empty() {
        uuid::Uuid::new_v4().to_string()
    } else {
        segment
    }
}

/// The path `requested` names, before links are followed: as it stands where
/// it is absolute, in the person's own folder where it starts with `~/`, as a
/// folder named in `needs` is, and otherwise beneath `working_directory`.
///
/// Refuses `~/` when the home folder is unknown (rather than falling back to
/// a literal `~` folder) and when `working_directory` also holds a folder
/// named `~` (naming both paths so the caller can choose `./~/…` or the
/// absolute home path unambiguously).
fn named_path(working_directory: &Path, requested: &str) -> Result<PathBuf, String> {
    named_path_with_home(
        working_directory,
        requested,
        std::env::var_os("HOME").as_deref(),
    )
}

fn named_path_with_home(
    working_directory: &Path,
    requested: &str,
    home: Option<&std::ffi::OsStr>,
) -> Result<PathBuf, String> {
    let Some(rest) = requested.strip_prefix("~/") else {
        // Joining an absolute path gives that path.
        return Ok(working_directory.join(requested));
    };
    let Some(home) = home.filter(|value| !value.is_empty()) else {
        return Err(format!(
            "The home folder is not known here, so `{requested}` cannot be resolved. Give the \
             path from `/`, or `./{requested}` for a folder named `~` in the working directory."
        ));
    };
    let home_target = PathBuf::from(home).join(rest.trim_start_matches('/'));
    if working_directory.join("~").is_dir() {
        let local = working_directory.join(requested);
        return Err(format!(
            "Ambiguous path `{requested}`: the working directory contains a folder named `~` \
             ({}) while `~/` also names the home folder ({}). Give `./{requested}` for the file \
             in the working directory, or `{}` for the home folder.",
            local.display(),
            home_target.display(),
            home_target.display(),
        ));
    }
    Ok(home_target)
}

/// The path a tool asked for, absolute and with every link followed.
fn resolve_request(ctx: &dyn ToolContext, requested: &str) -> Result<PathBuf, String> {
    let raw = named_path(
        &canonical_existing_root(ctx.working_directory())?,
        requested,
    )?;
    resolve_existing_prefix(&raw, requested)
}

/// The private place holding `target` that a grant of `root` would not
/// open, if there is one.
fn closed_place_holding(target: &Path, root: &Path, private: &[PrivatePlace]) -> Option<PathBuf> {
    private
        .iter()
        .find(|place| target.starts_with(&place.path) && !root.starts_with(&place.path))
        .map(|place| place.path.clone())
}

fn approval_root_for_request(resolved: &Path, directory_target: bool) -> &Path {
    // Missing parents are part of the requested location, not a reason to
    // grant access to a broader existing ancestor.
    if resolved.is_dir() || (directory_target && !resolved.exists()) {
        resolved
    } else {
        resolved.parent().unwrap_or(resolved)
    }
}

/// Follows every symlink before applying `..` or appending missing path
/// components, including links whose targets do not exist yet. Relative link
/// targets start at the link's parent, and a traversal bound refuses cycles.
fn resolve_existing_prefix(path: &Path, requested: &str) -> Result<PathBuf, String> {
    let mut pending: std::collections::VecDeque<_> = path
        .components()
        .map(|component| component.as_os_str().to_os_string())
        .collect();
    let mut resolved = PathBuf::new();
    let mut followed_links = 0;
    while let Some(component) = pending.pop_front() {
        match Path::new(&component).components().next() {
            Some(Component::CurDir) => continue,
            Some(Component::ParentDir) => {
                if let Ok(metadata) = std::fs::symlink_metadata(&resolved)
                    && !metadata.is_dir()
                {
                    return Err(format!("Cannot resolve path {requested}: not a directory"));
                }
                match resolved.components().next_back() {
                    Some(Component::Normal(_)) => {
                        resolved.pop();
                    }
                    Some(Component::RootDir | Component::Prefix(_)) => {}
                    None | Some(Component::ParentDir | Component::CurDir) => {
                        resolved.push(&component);
                    }
                }
                continue;
            }
            _ => resolved.push(&component),
        }
        match std::fs::symlink_metadata(&resolved) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                followed_links += 1;
                if followed_links > 40 {
                    return Err(format!("Too many symlinks in path: {requested}"));
                }
                let target = std::fs::read_link(&resolved).map_err(|error| error.to_string())?;
                resolved.pop();
                if target.is_absolute() {
                    resolved.clear();
                }
                for component in target.components().rev() {
                    pending.push_front(component.as_os_str().to_os_string());
                }
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("Cannot resolve path {requested}: {error}")),
        }
    }
    Ok(resolved)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory replaced by a link after a path's write access was
    /// checked does not carry the write outside the permitted place; the
    /// file is opened, and missing directories made, beneath it.
    #[cfg(unix)]
    #[test]
    fn a_write_is_opened_beneath_its_place_and_never_through_a_swapped_directory() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("workspace");
        let outside = directory.path().join("outside");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("target.txt"), "outside").unwrap();
        let root = root.canonicalize().unwrap();

        let made = open_beneath_for_write(
            &root,
            &root.join("new/deeper/file.txt"),
            WriteOpening::Create,
        );
        assert!(made.is_ok(), "{made:?}");
        assert!(root.join("new/deeper/file.txt").is_file());

        // The checked directory is swapped for a link to somewhere else.
        std::fs::remove_dir(root.join("sub")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("sub")).unwrap();
        for opening in [
            WriteOpening::Existing,
            WriteOpening::Create,
            WriteOpening::CreateAppending,
        ] {
            assert!(
                open_beneath_for_write(&root, &root.join("sub/target.txt"), opening).is_err(),
                "{opening:?}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(outside.join("target.txt")).unwrap(),
            "outside"
        );
        assert!(
            open_beneath_for_write(&root, &outside.join("target.txt"), WriteOpening::Existing)
                .is_err()
        );
    }

    /// A whole write its caller stops waiting for still finishes: the file
    /// is never left emptied or half written.
    #[tokio::test]
    async fn a_whole_write_finishes_after_its_caller_stops_waiting() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("notes.md");
        std::fs::write(&path, "the old contents").unwrap();
        let contents = vec![b'x'; 16 << 20];
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        let mut writing = Box::pin(write_whole(vec![WholeWrite {
            file,
            contents: contents.clone(),
            replace: true,
        }]));
        // Begun, then let go, as a Stop lets go of a tool's dispatch.
        let _ = futures::poll!(&mut writing);
        drop(writing);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::fs::metadata(&path).unwrap().len() != contents.len() as u64 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the write did not finish"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(std::fs::read(&path).unwrap(), contents);
    }

    fn tmp_workspace() -> tempfile::TempDir {
        tempfile::TempDir::new().expect("create temp dir")
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn regression_output_writes_do_not_follow_planted_links() {
        use std::os::unix::fs::symlink;
        use tokio::io::AsyncWriteExt;

        for site in [".gitignore", "stdout.txt", "call-directory", "output-root"] {
            let dir = tmp_workspace();
            let outside = tmp_workspace();
            let victim = outside.path().join("victim.txt");
            std::fs::write(&victim, b"keep me").unwrap();
            let ctx = swage_tool::context::MockToolContext::new("agent", "session");
            let mut ctx = ctx;
            ctx.working_directory = dir.path().into();
            let artifact = tool_output_artifact_path(&ctx, "stdout.txt");
            let root = tool_output_root(&ctx);
            std::fs::create_dir_all(artifact.absolute.parent().unwrap()).unwrap();
            match site {
                ".gitignore" => symlink(&victim, root.join(".gitignore")).unwrap(),
                "stdout.txt" => symlink(&victim, &artifact.absolute).unwrap(),
                "call-directory" => {
                    let parent = artifact.absolute.parent().unwrap();
                    std::fs::remove_dir(parent).unwrap();
                    symlink(outside.path(), parent).unwrap();
                }
                "output-root" => {
                    std::fs::remove_dir_all(&root).unwrap();
                    symlink(outside.path(), &root).unwrap();
                }
                _ => unreachable!(),
            }
            if let Ok(mut file) = create_tool_output_artifact(&ctx, &artifact.absolute).await {
                file.write_all(b"output").await.unwrap();
                file.flush().await.unwrap();
            }
            assert_eq!(
                std::fs::read(&victim).unwrap(),
                b"keep me",
                "{site} redirected a gateway write"
            );
            assert_eq!(
                std::fs::read_dir(outside.path()).unwrap().count(),
                1,
                "{site} created output outside its root"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn abandoned_tool_output_is_removed_and_can_be_retried() {
        use tokio::io::AsyncWriteExt;

        let dir = tmp_workspace();
        let ctx = swage_tool::context::MockToolContext {
            working_directory: dir.path().to_path_buf(),
            ..swage_tool::context::MockToolContext::new("test-agent", "test-session")
        };
        let artifact = tool_output_artifact_path(&ctx, "raw-body.txt");
        let (mut file, pending) = create_pending_tool_output_artifact(&ctx, &artifact.absolute)
            .await
            .unwrap();
        file.write_all(b"partial").await.unwrap();
        file.flush().await.unwrap();
        drop(pending);
        assert!(!artifact.absolute.exists());

        let (mut file, pending) = create_pending_tool_output_artifact(&ctx, &artifact.absolute)
            .await
            .unwrap();
        file.write_all(b"complete").await.unwrap();
        file.flush().await.unwrap();
        pending.commit();
        assert_eq!(std::fs::read(&artifact.absolute).unwrap(), b"complete");
    }

    /// Two calls of one turn that share a call id keep their output apart.
    #[test]
    fn calls_sharing_an_id_keep_their_output_apart() {
        let dir = tmp_workspace();
        let call = || swage_tool::context::SerializableToolContext {
            file_reader: None,
            write_limits: None,
            agent_id: "test-agent".into(),
            session_id: "test-session".into(),
            working_directory: dir.path().to_path_buf(),
            allowed_paths: vec![],
            tool_output_directory: None,
            user_info: None,
            call_id: Some("fetch-1".into()),
            tool_call_record_id: Some(uuid::Uuid::new_v4()),
            turn_id: Some(uuid::Uuid::from_u128(1)),
            result_images_carried: None,
        };
        assert_ne!(
            tool_output_artifact_path(&call(), "raw-body.html").absolute,
            tool_output_artifact_path(&call(), "raw-body.html").absolute
        );
    }

    #[tokio::test]
    async fn tool_output_artifact_is_readable_without_untracked_git_changes() {
        use std::process::Command;
        use tokio::io::AsyncWriteExt;

        let dir = tmp_workspace();
        let init = Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(dir.path())
            .output()
            .expect("run git init");
        assert!(init.status.success(), "git init failed: {init:?}");

        let ctx = swage_tool::context::MockToolContext {
            agent_id: "test-agent".into(),
            session_id: "test-session".into(),
            working_directory: dir.path().to_path_buf(),
            allowed_paths: vec![],
            user_info: None,
            call_id: Some("test-call".into()),
            turn_id: None,
        };
        let artifact = tool_output_artifact_path(&ctx, "stdout.txt");
        let mut file = create_tool_output_artifact(&ctx, &artifact.absolute)
            .await
            .expect("create artefact");
        file.write_all(b"full tool output").await.unwrap();
        file.flush().await.unwrap();
        drop(file);

        let resolved =
            resolve_context_path(&ctx, &artifact.reported).expect("resolve reported path");
        assert_eq!(
            tokio::fs::read(resolved.path).await.unwrap(),
            b"full tool output"
        );

        let status = Command::new("git")
            .args(["status", "--porcelain", "--untracked-files=normal"])
            .current_dir(dir.path())
            .output()
            .expect("run git status");
        assert!(status.status.success(), "git status failed: {status:?}");
        assert_eq!(
            String::from_utf8(status.stdout).unwrap(),
            "",
            "tool output must not dirty the workspace repository"
        );
    }

    #[cfg(unix)]
    #[test]
    fn validate_new_path_resolves_dangling_symlink_parent() {
        let dir = tmp_workspace();
        std::os::unix::fs::symlink("missing-directory", dir.path().join("link")).unwrap();
        let resolved = validate_new_path(dir.path(), "link/probe.txt").unwrap();
        assert_eq!(resolved, dir.path().join("missing-directory/probe.txt"));
    }

    #[cfg(unix)]
    #[test]
    fn validate_new_path_rejects_dangling_symlink_cycle() {
        let dir = tmp_workspace();
        std::os::unix::fs::symlink("second-link", dir.path().join("link")).unwrap();
        std::os::unix::fs::symlink("link", dir.path().join("second-link")).unwrap();
        assert!(
            validate_new_path(dir.path(), "link").is_err(),
            "symlink cycle must refuse resolution"
        );
    }

    #[cfg(unix)]
    fn symlinked_working_directory_sibling_grant(write: bool) {
        let files = tmp_workspace();
        let real = files.path().join("real");
        let links = files.path().join("links");
        std::fs::create_dir_all(real.join("project")).unwrap();
        std::fs::create_dir_all(real.join("project-Annexe")).unwrap();
        std::fs::create_dir(&links).unwrap();
        std::os::unix::fs::symlink(real.join("project"), links.join("project")).unwrap();
        std::fs::write(real.join("project-Annexe/source.txt"), "marker").unwrap();
        let mut ctx = swage_tool::context::MockToolContext {
            agent_id: "agent".into(),
            session_id: "session".into(),
            working_directory: links.join("project"),
            allowed_paths: vec![],
            user_info: None,
            call_id: None,
            turn_id: None,
        };
        let request = if write {
            "../project-Annexe/new/report.md"
        } else {
            "../project-Annexe/source.txt"
        };
        let error = location_approval_error(
            if write { "file_write" } else { "file_read" },
            &ctx,
            request,
            if write {
                LocationAccess::Write
            } else {
                LocationAccess::Read
            },
            false,
        );
        let ToolError::RequiresLocationApproval { request: asked } = error else {
            panic!("location approval expected")
        };
        ctx.allowed_paths.push(PathBuf::from(asked.path));
        let resolved = if write {
            resolve_new_context_path(&ctx, request)
        } else {
            resolve_context_path(&ctx, request)
        };
        assert!(
            resolved.is_ok(),
            "the location grant must release the sibling request: {resolved:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_working_directory_sibling_read_is_released_by_its_grant() {
        symlinked_working_directory_sibling_grant(false);
    }
    #[cfg(unix)]
    #[test]
    fn symlinked_working_directory_sibling_write_is_released_by_its_grant() {
        symlinked_working_directory_sibling_grant(true);
    }

    #[cfg(unix)]
    #[test]
    fn file_symlink_approval_grants_the_targets_parent() {
        use swage_tool::context::MockToolContext;

        let files = tmp_workspace();
        let project = files.path().join("project");
        let sibling = files.path().join("project-Annexe");
        std::fs::create_dir(&project).unwrap();
        std::fs::create_dir(&sibling).unwrap();
        let target = sibling.join("plan");
        std::fs::write(&target, "sibling plan").unwrap();
        std::os::unix::fs::symlink(&target, project.join("plan")).unwrap();

        let mut ctx = MockToolContext::new("agent", "session");
        ctx.working_directory = project;
        assert!(resolve_context_path(&ctx, "plan").is_err());

        let ToolError::RequiresLocationApproval { request } =
            location_approval_error("file_read", &ctx, "plan", LocationAccess::Read, false)
        else {
            panic!("location approval expected");
        };
        let path = request.path;
        assert_eq!(Path::new(&path), sibling);
        ctx.allowed_paths.push(path.into());
        assert_eq!(resolve_context_path(&ctx, "plan").unwrap().path, target);
    }

    // --- validate_path ---

    #[test]
    fn validate_path_accepts_simple_relative() {
        let dir = tmp_workspace();
        let file = dir.path().join("file.txt");
        std::fs::write(&file, b"").unwrap();
        let result = validate_path(dir.path(), "file.txt");
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), file.canonicalize().unwrap());
    }

    #[test]
    fn validate_path_accepts_dot_slash_prefix() {
        let dir = tmp_workspace();
        let file = dir.path().join("hello.txt");
        std::fs::write(&file, b"").unwrap();
        let result = validate_path(dir.path(), "./hello.txt");
        assert!(result.is_ok());
    }

    #[test]
    fn validate_path_accepts_subdirectory() {
        let dir = tmp_workspace();
        let sub = dir.path().join("subdir");
        std::fs::create_dir(&sub).unwrap();
        let file = sub.join("file.txt");
        std::fs::write(&file, b"").unwrap();
        let result = validate_path(dir.path(), "subdir/file.txt");
        assert!(result.is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn validate_new_path_rejects_symlink_parent_escape() {
        use std::os::unix::fs::symlink;

        let dir = tmp_workspace();
        let outside = tmp_workspace();
        symlink(outside.path(), dir.path().join("link")).unwrap();

        let result = validate_new_path(dir.path(), "link/new.txt");
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("outside"));
    }

    #[cfg(unix)]
    #[test]
    fn validate_path_rejects_missing_file_beneath_symlink_parent_escape() {
        use std::os::unix::fs::symlink;

        let dir = tmp_workspace();
        let outside = tmp_workspace();
        symlink(outside.path(), dir.path().join("link")).unwrap();

        let result = validate_path(dir.path(), "link/new.txt");
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("outside"));
    }

    #[test]
    fn validate_path_rejects_dotdot_escape() {
        let dir = tmp_workspace();
        let result = validate_path(dir.path(), "../../../etc/passwd");
        assert!(result.is_err());
        let msg = result.unwrap_err();
        assert!(msg.contains("outside"), "expected 'outside' in: {msg}");
    }

    #[test]
    fn validate_path_rejects_absolute_outside_workspace() {
        let dir = tmp_workspace();
        let result = validate_path(dir.path(), "/etc/passwd");
        assert!(result.is_err());
    }

    #[test]
    fn validate_path_accepts_dot_workspace_root() {
        let dir = tmp_workspace();
        let result = validate_path(dir.path(), ".");
        assert!(result.is_ok());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_parent_step_through_a_file_fails_without_asking_for_access() {
        use crate::tool::{
            Tool, file_edit::FileEditTool, file_read::FileReadTool, file_write::FileWriteTool,
        };

        let dir = tempfile::tempdir().unwrap();
        let ctx = writable_test_context(dir.path(), vec![]);
        std::fs::write(dir.path().join("file"), "text").unwrap();
        std::fs::write(dir.path().join("note"), "original").unwrap();
        let path = "file/../note";
        let read = FileReadTool {
            max_output_bytes: 1024,
        };
        let edit = json!({"changes": [{"path": path, "edits": [
            {"type": "replace", "old_text": "original", "new_text": "changed"}
        ]}]});
        for (tool, params) in [
            (&read as &dyn Tool, json!({"path": path})),
            (&FileWriteTool, json!({"path": path, "content": "changed"})),
            (&FileEditTool, edit),
        ] {
            let error = tool.execute(params.clone(), &ctx).await.unwrap_err();
            assert!(
                matches!(error, ToolError::BeforeExecution { .. }),
                "{error:?}"
            );
            assert!(error.to_string().contains("not a directory"), "{error}");
            assert!(places_shut_to(tool.name(), &params, None, &[], &ctx).is_empty());
        }
        assert_eq!(
            std::fs::read_to_string(dir.path().join("note")).unwrap(),
            "original"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn file_tools_read_and_edit_unicode_notes() {
        use crate::tool::{Tool, file_edit::FileEditTool, file_read::FileReadTool};

        let dir = tempfile::tempdir().unwrap();
        let ctx = writable_test_context(dir.path(), vec![]);
        let notes = dir.path().join("notes");
        let prefix = "न".repeat(BINARY_SAMPLE_BYTES / "न".len() + 1);
        let text = format!("{prefix}\nनमस्ते दुनिया\n");
        std::fs::write(&notes, &text).unwrap();

        let read = FileReadTool {
            max_output_bytes: 16_384,
        }
        .execute(json!({"path": "notes"}), &ctx)
        .await
        .unwrap();
        assert_eq!(read["output"], text);

        FileEditTool
            .execute(
                json!({"changes": [{"path": "notes", "edits": [
                    {"type": "replace", "old_text": "दुनिया", "new_text": "दोस्त"}
                ]}]}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(notes).unwrap(),
            format!("{prefix}\nनमस्ते दोस्त\n")
        );
    }

    // --- text classification ---

    #[test]
    fn text_sample_refuses_nul() {
        assert!(
            read_text_sample(&mut &b"hello\x00world"[..])
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn text_sample_accepts_ascii() {
        let text = b"Hello, world!\nAnother line.\n";
        assert_eq!(
            read_text_sample(&mut text.as_slice()).unwrap().as_deref(),
            Some(text.as_slice())
        );
    }

    #[test]
    fn text_sample_accepts_empty_input() {
        assert_eq!(read_text_sample(&mut &b""[..]).unwrap(), Some(Vec::new()));
    }

    #[test]
    fn text_sample_refuses_mostly_non_ascii_malformed_bytes() {
        let binary = b"\xff\xfe\xfd\xfc";
        assert!(read_text_sample(&mut binary.as_slice()).unwrap().is_none());
    }

    // --- truncate_output ---

    #[test]
    fn truncate_no_op_when_within_limit() {
        let content = "hello world";
        let (out, truncated, total) = truncate_output(content, 1000);
        assert_eq!(out, "hello world");
        assert!(!truncated);
        assert_eq!(total, content.len());
    }

    #[test]
    fn truncate_cuts_at_limit() {
        let content = "abcdefghij"; // 10 bytes
        let (out, truncated, total) = truncate_output(content, 5);
        assert_eq!(out, "abcde");
        assert!(truncated);
        assert_eq!(total, 10);
    }

    #[test]
    fn truncate_respects_utf8_boundary() {
        // "é" is 2 bytes in UTF-8 (0xC3 0xA9). With limit=3 we should not
        // split in the middle of the second char.
        let content = "aéb"; // a(1) + é(2) + b(1) = 4 bytes
        let (out, truncated, total) = truncate_output(content, 3);
        // Must be valid UTF-8 — either "a" (1 byte) or "aé" (3 bytes).
        assert!(out == "a" || out == "aé", "got: {out:?}");
        assert!(truncated);
        assert_eq!(total, 4);
    }

    #[test]
    fn truncate_returns_total_bytes() {
        let content = "hello";
        let (_, _, total) = truncate_output(content, 2);
        assert_eq!(total, 5);
    }

    /// A file named under `~/` is the person's own, for a turn that has the
    /// folder and for one that is asked about it, and never a folder called
    /// `~` in the working directory.
    #[test]
    fn a_path_under_the_home_folder_leads_there() {
        let home = std::fs::canonicalize(std::env::var_os("HOME").unwrap()).unwrap();
        let folder = format!(".swage-test-{}", uuid::Uuid::new_v4());
        let requested = format!("~/{folder}/settings.toml");
        let dir = tmp_workspace();
        let mut ctx = swage_tool::context::MockToolContext {
            agent_id: "test-agent".into(),
            session_id: "test-session".into(),
            working_directory: dir.path().to_path_buf(),
            allowed_paths: vec![],
            user_info: None,
            call_id: None,
            turn_id: None,
        };
        assert!(resolve_new_context_path(&ctx, &requested).is_err());
        match location_approval_error("file_write", &ctx, &requested, LocationAccess::Write, false)
        {
            ToolError::RequiresLocationApproval { request } => {
                assert_eq!(request.path, home.join(&folder).to_string_lossy());
            }
            other => panic!("expected location approval, got {other:?}"),
        }
        ctx.allowed_paths.push(home.clone());
        assert_eq!(
            resolve_new_context_path(&ctx, &requested).unwrap().path,
            home.join(&folder).join("settings.toml")
        );
        // A folder that really is called `~` can still be named.
        assert_eq!(
            resolve_new_context_path(&ctx, "./~/notes.md").unwrap().path,
            std::fs::canonicalize(dir.path())
                .unwrap()
                .join("~/notes.md")
        );
    }

    #[test]
    fn tilde_path_fails_clearly_when_home_is_unknown_or_workspace_has_a_tilde_folder() {
        let dir = tmp_workspace();
        let home = tempfile::tempdir().unwrap();

        for missing_home in [None, Some(std::ffi::OsStr::new(""))] {
            let err = named_path_with_home(dir.path(), "~/notes.md", missing_home).unwrap_err();
            assert!(err.contains("./~/notes.md"), "{err}");
            assert_eq!(
                named_path_with_home(dir.path(), "./~/notes.md", missing_home).unwrap(),
                dir.path().join("./~/notes.md")
            );
        }

        std::fs::create_dir(dir.path().join("~")).unwrap();
        let err = named_path_with_home(dir.path(), "~/notes.md", Some(home.path().as_os_str()))
            .unwrap_err();
        assert!(err.contains("./~/notes.md"), "{err}");
        assert!(
            err.contains(&home.path().join("notes.md").display().to_string()),
            "{err}"
        );
        // Unambiguous paths still resolve cleanly.
        assert_eq!(
            named_path_with_home(dir.path(), "./~/notes.md", Some(home.path().as_os_str()))
                .unwrap(),
            dir.path().join("./~/notes.md")
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn symlink_before_dotdot_resolves_like_the_os_across_validation_approval_and_write_checks()
     {
        use std::os::unix::fs::symlink;

        let root_tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(root_tmp.path()).unwrap();
        let ws = root.join("ws");
        let outside = root.join("outside");
        std::fs::create_dir_all(ws.join("extra/real")).unwrap();
        std::fs::create_dir_all(ws.join("~")).unwrap();
        std::fs::create_dir_all(outside.join("real")).unwrap();
        std::fs::write(ws.join("extra/b.txt"), "extra target\n").unwrap();
        std::fs::write(ws.join("extra/regular.txt"), "not a dir\n").unwrap();
        std::fs::write(ws.join("b.txt"), "workspace root decoy\n").unwrap();
        std::fs::write(ws.join("~/b.txt"), "tilde decoy\n").unwrap();
        std::fs::write(outside.join("secret.txt"), "outside secret\n").unwrap();

        symlink("extra/real", ws.join("link")).unwrap();
        symlink("../extra/real", ws.join("~/link")).unwrap();
        symlink("extra/regular.txt", ws.join("file_link")).unwrap();
        symlink(outside.join("real"), ws.join("away")).unwrap();
        symlink(outside.join("real"), ws.join("~/away")).unwrap();

        // Both inside and outside a literal `~` folder, `..` after a symlink
        // resolves to `extra/b.txt`, never to the lexical decoy `b.txt`.
        let expected_extra = ws.join("extra/b.txt");
        for path in ["link/../b.txt", "./~/link/../b.txt"] {
            assert_eq!(validate_path(&ws, path).unwrap(), expected_extra, "{path}");
            assert_eq!(
                validate_new_path(&ws, path).unwrap(),
                expected_extra,
                "{path}"
            );
        }

        // Traversing `..` through a regular file fails rather than landing in its parent.
        assert!(validate_path(&ws, "file_link/../b.txt").is_err());

        // Missing directories with `..` still resolve cleanly inside the workspace.
        assert_eq!(
            validate_new_path(&ws, "missing/deep/../report.md").unwrap(),
            ws.join("missing/report.md")
        );
        assert_eq!(
            validate_new_path(&ws, "link/../missing/deep/../report.md").unwrap(),
            ws.join("extra/missing/report.md")
        );

        // Escaping the workspace via `symlink/..` is refused and asks approval
        // for the outside target directory rather than the workspace.
        let ctx = writable_test_context(&ws, vec![]);
        for escape in ["away/../secret.txt", "./~/away/../secret.txt"] {
            assert!(validate_path(&ws, escape).is_err(), "{escape}");
            assert!(validate_new_path(&ws, escape).is_err(), "{escape}");
            assert!(resolve_context_path(&ctx, escape).is_err(), "{escape}");
            assert!(resolve_new_context_path(&ctx, escape).is_err(), "{escape}");
            match location_approval_error("file_read", &ctx, escape, LocationAccess::Read, false) {
                ToolError::RequiresLocationApproval { request } => {
                    assert_eq!(request.path, outside.to_string_lossy(), "{escape}");
                }
                other => panic!("expected location approval for {escape}, got {other:?}"),
            }
        }

        // Write preflight checks the resolved attachment (`extra` is read-only),
        // refusing writes through `link/../b.txt` and `./~/link/../b.txt`.
        let session = ctx
            .storage()
            .get_session(uuid::Uuid::parse_str(ctx.session_id()).unwrap())
            .await
            .unwrap()
            .unwrap();
        ctx.storage()
            .create_workspace_attachment(swage_storage::NewWorkspaceAttachment {
                topic_id: session.topic_id,
                label: "Workspace".into(),
                path: ws.display().to_string(),
                permissions: vec!["read".into(), "write".into()],
                is_trusted: true,
            })
            .await
            .unwrap();
        ctx.storage()
            .create_workspace_attachment(swage_storage::NewWorkspaceAttachment {
                topic_id: session.topic_id,
                label: "ExtraRO".into(),
                path: ws.join("extra").display().to_string(),
                permissions: vec!["read".into()],
                is_trusted: true,
            })
            .await
            .unwrap();
        for path in ["link/../b.txt", "./~/link/../b.txt"] {
            let err = require_native_file_write_access(
                "file_write",
                &json!({ "path": path, "content": "x" }),
                &ctx,
                false,
            )
            .await
            .unwrap_err();
            assert!(
                err.to_string().contains("ExtraRO"),
                "{path} should hit ExtraRO read-only attachment: {err}"
            );
        }
    }

    #[test]
    fn missing_parent_approval_preserves_the_requested_directory_boundary() {
        let dir = tmp_workspace();
        let project = dir.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let mut ctx = swage_tool::context::MockToolContext {
            agent_id: "test-agent".into(),
            session_id: "test-session".into(),
            working_directory: project,
            allowed_paths: vec![],
            user_info: None,
            call_id: None,
            turn_id: None,
        };
        let requested = "../missing/deep/report.md";
        let root = match location_approval_error(
            "file_write",
            &ctx,
            requested,
            LocationAccess::Write,
            false,
        ) {
            ToolError::RequiresLocationApproval { request } => request.path,
            other => panic!("expected location approval, got {other:?}"),
        };
        assert_eq!(root, dir.path().join("missing/deep").to_string_lossy());
        assert!(!Path::new(&root).exists());
        ctx.allowed_paths.push(PathBuf::from(root));
        assert_eq!(
            resolve_new_context_path(&ctx, requested).unwrap().path,
            dir.path().join("missing/deep/report.md")
        );
        assert!(resolve_new_context_path(&ctx, "../missing/neighbour.md").is_err());
        assert!(resolve_new_context_path(&ctx, "../outside.md").is_err());
    }

    #[test]
    fn approval_root_uses_the_directory_flag_instead_of_the_tool_name() {
        let dir = tmp_workspace();
        let project = dir.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let ctx = swage_tool::context::MockToolContext {
            agent_id: "test-agent".into(),
            session_id: "test-session".into(),
            working_directory: project,
            allowed_paths: vec![],
            user_info: None,
            call_id: None,
            turn_id: None,
        };
        let target = dir.path().join("missing-Annexe");
        for name in ["inspect_tree", "file_read"] {
            for directory_target in [true, false] {
                let error = location_approval_error(
                    name,
                    &ctx,
                    "../missing-Annexe",
                    LocationAccess::Read,
                    directory_target,
                );
                let ToolError::RequiresLocationApproval { request } = error else {
                    panic!("expected location approval, got {error:?}");
                };
                let path = request.path;
                let expected = if directory_target {
                    target.as_path()
                } else {
                    dir.path()
                };
                assert_eq!(
                    Path::new(&path),
                    expected,
                    "{name}: directory_target={directory_target}"
                );
            }
        }
        assert!(!target.exists());
    }

    #[test]
    fn context_roots_require_directories_but_allow_missing_grants() {
        let dir = tmp_workspace();
        let tool_root = dir.path().join("not-a-directory");
        std::fs::write(&tool_root, b"").unwrap();
        let tool_context = swage_tool::context::MockToolContext {
            agent_id: "test-agent".into(),
            session_id: "test-session".into(),
            working_directory: tool_root.clone(),
            allowed_paths: vec![],
            user_info: None,
            call_id: None,
            turn_id: None,
        };

        assert_eq!(
            resolve_context_path(&tool_context, "readme.md").unwrap_err(),
            format!("Workspace root is not a directory: {}", tool_root.display())
        );

        let attachment_root = dir.path().join("missing");
        let attachment_context = swage_tool::context::MockToolContext {
            agent_id: "test-agent".into(),
            session_id: "test-session".into(),
            working_directory: dir.path().to_path_buf(),
            allowed_paths: vec![attachment_root.clone()],
            user_info: None,
            call_id: None,
            turn_id: None,
        };
        let resolved = resolve_context_path(&attachment_context, attachment_root.to_str().unwrap());
        assert!(
            resolved.is_ok(),
            "a missing grant must remain usable: {resolved:?}"
        );
        assert_eq!(resolved.unwrap().path, attachment_root);
    }
}

/// A workspace that holds the gateway's data root opens it to the file tools
/// no more than it opens it to a sandboxed command.
#[cfg(test)]
mod private_place_tests {
    use super::*;
    use crate::tool::Tool;
    use std::sync::Arc;
    use swage_storage::{SessionStore, SqliteStorage, TopicStore};

    fn workspace_holding_the_data_root(
        dir: &Path,
        allowed_paths: Vec<PathBuf>,
    ) -> crate::tool_executor::GatewayToolContext {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let session = futures::executor::block_on(async {
            let topic = storage.general_scope().await.unwrap();
            storage
                .create_session(swage_storage::fixtures::new_session(topic.id))
                .await
                .unwrap()
        });
        let state = crate::state::AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn swage_storage::Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![]))
                as Arc<dyn swage_provider::LlmProvider>,
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            dir.join("data"),
        );
        let mut base = swage_tool::context::MockToolContext::new("agent", session.id.to_string());
        base.working_directory = dir.to_path_buf();
        base.allowed_paths = allowed_paths;
        let (tx, _) = tokio::sync::mpsc::unbounded_channel();
        crate::tool_executor::GatewayToolContext::new(
            &base,
            tx,
            storage as Arc<dyn swage_storage::Storage>,
        )
        .with_app_state(Some(state))
    }

    /// The folders Swage makes hang off the data root as that is configured,
    /// which may itself be a link, or hold one. The file tools work there, and
    /// follow no link put in place of the folder Swage made.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_folder_swage_made_is_worked_in_through_a_linked_data_root() {
        for (linked, made) in [
            ("data", "worker-worktrees/owner/worker-0"),
            ("data", "scratch/topics/garden/sessions/one"),
            ("data/scratch", "scratch/general/sessions/one"),
            ("data/worker-worktrees", "worker-worktrees/owner/worker-0"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let dir = dir.path().canonicalize().unwrap();
            let gateway = workspace_holding_the_data_root(&dir, vec![]);
            let link = dir.join(linked);
            for folder in [dir.join("disk"), dir.join("private")] {
                std::fs::create_dir(folder).unwrap();
            }
            std::fs::write(dir.join("private/notes.md"), "private").unwrap();
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(dir.join("disk"), &link).unwrap();
            let folder = dir.join("data").join(made);
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join("notes.md"), "own").unwrap();
            let mut base = swage_tool::context::MockToolContext::new("agent", gateway.session_id());
            base.working_directory = folder.clone();
            base.allowed_paths = vec![folder.clone()];
            let ctx = crate::tool_executor::GatewayToolContext::new(
                &base,
                tokio::sync::mpsc::unbounded_channel().0,
                gateway.storage().clone(),
            )
            .with_app_state(gateway.app_state().cloned());
            resolve_context_path(&ctx, "notes.md")
                .unwrap_or_else(|error| panic!("{linked} {made}: {error}"));

            std::fs::rename(&folder, dir.join("aside")).unwrap();
            std::os::unix::fs::symlink(dir.join("private"), &folder).unwrap();
            let error = resolve_context_path(&ctx, "notes.md").unwrap_err();
            assert!(error.contains("now leads to"), "{linked} {made}: {error}");
        }
    }

    /// A folder of the turn's that a link replaces while the turn runs opens
    /// nothing where the link leads, the working folder or another.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_folder_replaced_by_a_link_during_a_turn_opens_nothing_there() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        for name in ["project", "reference", "private"] {
            std::fs::create_dir(dir.join(name)).unwrap();
            std::fs::write(dir.join(name).join("notes.md"), name).unwrap();
        }
        let (project, reference) = (dir.join("project"), dir.join("reference"));
        let gateway = workspace_holding_the_data_root(&dir, vec![]);
        let mut base = swage_tool::context::MockToolContext::new("agent", gateway.session_id());
        base.working_directory = project.clone();
        base.allowed_paths = vec![project.clone(), reference.clone()];
        let ctx = crate::tool_executor::GatewayToolContext::new(
            &base,
            tokio::sync::mpsc::unbounded_channel().0,
            gateway.storage().clone(),
        )
        .with_app_state(gateway.app_state().cloned());
        let notes = |folder: &Path| folder.join("notes.md").to_string_lossy().into_owned();
        let replace = |folder: &Path| {
            std::fs::rename(folder, folder.with_extension("aside")).unwrap();
            std::os::unix::fs::symlink(dir.join("private"), folder).unwrap();
        };
        assert!(resolve_context_path(&ctx, &notes(&reference)).is_ok());

        replace(&reference);
        assert!(resolve_context_path(&ctx, &notes(&reference)).is_err());
        assert!(resolve_new_context_path(&ctx, &notes(&reference)).is_err());
        assert!(resolve_context_path(&ctx, "notes.md").is_ok());

        replace(&project);
        for requested in ["notes.md".to_owned(), notes(&project)] {
            let error = resolve_context_path(&ctx, &requested).unwrap_err();
            assert!(error.contains("now leads to"), "{error}");
        }
    }

    /// A masked file is asked about itself, and allowing it opens it,
    /// where allowing the directory beside it would not.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_masked_file_is_asked_about_and_opened_on_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        std::fs::write(dir.join(".netrc"), "machine example").unwrap();
        let netrc = dir.join(".netrc");
        let private = [PrivatePlace {
            path: netrc.clone(),
            is_data_root: false,
            is_listed: false,
        }];
        assert_eq!(
            closed_place_holding(&netrc, &dir, &private),
            Some(netrc.clone())
        );
        assert_eq!(closed_place_holding(&netrc, &netrc, &private), None);
        assert!(hidden_from(&dir, &netrc, &private));
        assert!(!hidden_from(&netrc, &netrc, &private));

        // A file granted on its own is a root the file tools read through.
        let mut ctx = swage_tool::context::MockToolContext::new("agent", "session");
        ctx.working_directory = dir.join("ws");
        std::fs::create_dir(&ctx.working_directory).unwrap();
        ctx.allowed_paths = vec![netrc.clone()];
        let resolved = resolve_context_path(&ctx, netrc.to_str().unwrap()).unwrap();
        assert_eq!(resolved.path, netrc);
        assert!(resolve_context_path(&ctx, dir.join("other").to_str().unwrap()).is_err());
    }

    #[test]
    fn a_location_that_contains_several_private_places_names_each() {
        let place = |path: &str, is_data_root| PrivatePlace {
            path: PathBuf::from(path),
            is_data_root,
            is_listed: false,
        };
        let private = [
            place("/home/u/.ssh", false),
            place("/home/u/.aws", false),
            place("/home/u/.aws/credentials", false),
            place("/home/u/.swage", true),
        ];
        let note = private_place_note(Path::new("/"), &private).unwrap();
        assert_eq!(
            note,
            "This contains Swage's own data root (/home/u/.swage), which holds its database, \
             its memory pages and its secret store. This contains private places \
             (/home/u/.ssh, /home/u/.aws), which hold keys, credentials or session sockets \
             that commands in the sandbox are never shown."
        );
        let inside = private_place_note(Path::new("/home/u/.ssh/config.d"), &private).unwrap();
        assert!(
            inside.starts_with("This is inside a private place (/home/u/.ssh)"),
            "{inside}"
        );
        assert_eq!(private_place_note(Path::new("/srv"), &private), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_data_root_is_asked_about_and_says_what_it_holds() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(dir.join("data")).unwrap();
        std::fs::write(dir.join("data/config.toml"), "needle = 1").unwrap();
        std::fs::write(dir.join("notes.txt"), "needle here").unwrap();
        let ctx = workspace_holding_the_data_root(&dir, vec![dir.clone()]);

        let read = crate::tool::file_read::FileReadTool {
            max_output_bytes: 1 << 20,
        }
        .execute(json!({"path": "data/config.toml"}), &ctx)
        .await;
        let Err(ToolError::RequiresLocationApproval { request }) = read else {
            panic!("a read of the data root must be asked about: {read:?}");
        };
        let swage_core::LocationRequest {
            path,
            access,
            holds,
            ..
        } = *request;
        assert_eq!(PathBuf::from(&path), dir.join("data"));
        assert_eq!(access, LocationAccess::Read);
        let holds = holds.expect("the question says what the location holds");
        assert!(
            holds.contains("database") && holds.contains("secret store"),
            "{holds}"
        );

        // Allowed, the data root is reached through its own grant.
        let allowed = workspace_holding_the_data_root(&dir, vec![dir.clone(), dir.join("data")]);
        let read = crate::tool::file_read::FileReadTool {
            max_output_bytes: 1 << 20,
        }
        .execute(json!({"path": "data/config.toml"}), &allowed)
        .await
        .unwrap();
        assert!(read["output"].as_str().unwrap().contains("needle = 1"));
    }
}

#[cfg(test)]
mod regression_tests {
    use super::*;
    use swage_tool::context::MockToolContext;
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn regression_non_utf8_root_read_write_and_approval() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(std::ffi::OsStr::from_bytes(b"root-\xff"));
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("notes"), "hello").unwrap();
        let mut ctx = MockToolContext::new("agent", "session");
        ctx.working_directory = root.clone();
        assert_eq!(
            resolve_context_path(&ctx, "notes").unwrap().path,
            root.join("notes")
        );
        assert_eq!(
            resolve_new_context_path(&ctx, "new/notes").unwrap().path,
            root.join("new/notes")
        );
        assert_eq!(
            approval_root_for_request(&resolve_request(&ctx, "new/notes").unwrap(), false),
            root.join("new")
        );
        let error = location_approval_error(
            "file_write",
            &ctx,
            "unapproved/notes",
            LocationAccess::Write,
            false,
        );
        assert!(
            matches!(error, ToolError::ExecutionFailed { ref message, .. } if message.contains("non-UTF-8")),
            "a display path became approval authority: {error:?}"
        );
        let ctx = writable_test_context(&root, vec![]);
        crate::tool::Tool::execute(
            &crate::tool::file_write::FileWriteTool,
            json!({"path":"new/notes", "content":"lossless"}),
            &ctx,
        )
        .await
        .unwrap();
        let read = crate::tool::Tool::execute(
            &crate::tool::file_read::FileReadTool {
                max_output_bytes: 100,
            },
            json!({"path":"new/notes"}),
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(read["output"], "lossless");
    }
    #[cfg(unix)]
    #[test]
    fn regression_canonical_candidate_accepts_approved_symlink_alias() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let allowed = dir.path().join("allowed");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::create_dir(&allowed).unwrap();
        std::fs::write(allowed.join("notes"), "hello").unwrap();
        std::os::unix::fs::symlink(&allowed, workspace.join("alias")).unwrap();
        let mut ctx = MockToolContext::new("agent", "session");
        ctx.working_directory = workspace;
        ctx.allowed_paths.push(allowed.clone());
        assert_eq!(
            resolve_context_path(&ctx, "alias/notes").unwrap().path,
            allowed.join("notes")
        );
        assert_eq!(
            resolve_new_context_path(&ctx, "alias/new").unwrap().path,
            allowed.join("new")
        );
    }
    #[tokio::test(flavor = "multi_thread")]
    async fn regression_untrusted_child_cannot_release_read_only_parent() {
        use swage_storage::NewWorkspaceAttachment;
        let dir = tempfile::tempdir().unwrap();
        let child = dir.path().join("child");
        std::fs::create_dir(&child).unwrap();
        let ctx = writable_test_context(dir.path(), vec![]);
        let session = ctx
            .storage()
            .get_session(uuid::Uuid::parse_str(ctx.session_id()).unwrap())
            .await
            .unwrap()
            .unwrap();
        for (path, trusted, permissions) in [
            (dir.path(), true, vec!["read".into()]),
            (child.as_path(), false, vec!["read".into(), "write".into()]),
        ] {
            ctx.storage()
                .create_workspace_attachment(NewWorkspaceAttachment {
                    topic_id: session.topic_id,
                    label: path.display().to_string(),
                    path: path.display().to_string(),
                    permissions,
                    is_trusted: trusted,
                })
                .await
                .unwrap();
        }
        let result = crate::tool::Tool::execute(
            &crate::tool::file_write::FileWriteTool,
            json!({"path":"child/notes", "content":"forbidden"}),
            &ctx,
        )
        .await;
        assert!(
            result.is_err(),
            "untrusted child released a write: {result:?}"
        );
        assert!(!child.join("notes").exists());
    }
    async fn output_grant_fixture() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        crate::tool_executor::GatewayToolContext,
        ToolOutputArtifactPath,
    ) {
        use swage_storage::NewWorkspaceAttachment;
        use tokio::io::AsyncWriteExt;

        let workspace = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        std::fs::write(scratch.path().join("notes.txt"), "earlier scratch content").unwrap();
        let original = writable_test_context(workspace.path(), vec![]);
        let session = original
            .storage()
            .get_session(uuid::Uuid::parse_str(original.session_id()).unwrap())
            .await
            .unwrap()
            .unwrap();
        original
            .storage()
            .create_workspace_attachment(NewWorkspaceAttachment {
                topic_id: session.topic_id,
                label: "reference".into(),
                path: workspace.path().display().to_string(),
                permissions: vec!["read".into()],
                is_trusted: true,
            })
            .await
            .unwrap();
        let mut base = swage_tool::context::serialise_tool_context(&original);
        base.tool_output_directory = Some(swage_tool::context::ToolOutputLocation {
            directory: scratch.path().to_path_buf(),
        });
        let (tx, _) = tokio::sync::mpsc::unbounded_channel();
        let ctx =
            crate::tool_executor::GatewayToolContext::new(&base, tx, original.storage().clone());
        let artifact = tool_output_artifact_path(&ctx, "stdout.txt");
        let mut file = create_tool_output_artifact(&ctx, &artifact.absolute)
            .await
            .unwrap();
        file.write_all(b"retained output").await.unwrap();
        file.flush().await.unwrap();
        (workspace, scratch, ctx, artifact)
    }

    async fn assert_output_grant_refuses_mutation(edit: bool, artifact_target: bool) {
        use crate::tool::Tool;
        let (_workspace, scratch, ctx, artifact) = output_grant_fixture().await;
        let path = if artifact_target {
            artifact.absolute
        } else {
            scratch.path().join("notes.txt")
        };
        let before = std::fs::read(&path).unwrap();
        let result = if edit {
            crate::tool::file_edit::FileEditTool.execute(json!({"changes": [{
                "path": path, "edits": [{"type": "replace", "old_text": if artifact_target { "output" } else { "content" }, "new_text": "changed"}]
            }]}), &ctx).await
        } else {
            crate::tool::file_write::FileWriteTool
                .execute(json!({"path": path, "content": "changed"}), &ctx)
                .await
        };
        assert!(
            result.is_err(),
            "output grant permitted file mutation (edit={edit}, artifact={artifact_target}): {result:?}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        if artifact_target {
            let refused = result.expect_err("refused");
            assert!(
                refused.to_string().contains("read-only"),
                "artefact must be refused before reading or editing: {refused:?}"
            );
            // The call is recorded and shown as one that did not run.
            assert_eq!(
                refused.execution(),
                swage_protocol::client::conversation::ToolExecution::refused(),
                "{refused:?}"
            );
        } else {
            assert!(
                matches!(
                    result,
                    Err(ToolError::RequiresLocationApproval { ref request }) if request.access == LocationAccess::Write
                ),
                "former scratch requires a separate write grant: {result:?}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn regression_output_grant_refuses_scratch_write() {
        assert_output_grant_refuses_mutation(false, false).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn regression_output_grant_refuses_scratch_edit() {
        assert_output_grant_refuses_mutation(true, false).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn regression_output_grant_refuses_artifact_write() {
        assert_output_grant_refuses_mutation(false, true).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn regression_output_grant_refuses_artifact_edit() {
        assert_output_grant_refuses_mutation(true, true).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn regression_output_grant_reads_only_artifact_subtree() {
        use crate::tool::Tool;
        let (_workspace, scratch, ctx, artifact) = output_grant_fixture().await;
        let read = (crate::tool::file_read::FileReadTool {
            max_output_bytes: 1024,
        })
        .execute(json!({"path": artifact.reported}), &ctx)
        .await
        .unwrap();
        assert_eq!(read["output"], "retained output");
        let outside = (crate::tool::file_read::FileReadTool {
            max_output_bytes: 1024,
        })
        .execute(json!({"path": scratch.path().join("notes.txt")}), &ctx)
        .await;
        assert!(
            matches!(
                outside,
                Err(ToolError::RequiresLocationApproval { ref request }) if request.access == LocationAccess::Read
            ),
            "output grant exposed earlier scratch content: {outside:?}"
        );
    }

    /// A write into an attached folder that is not at its path is refused,
    /// where it would otherwise make the folder again with one file in it,
    /// also when a folder above it is attached for writing.
    #[tokio::test]
    async fn a_write_into_a_missing_attached_folder_is_refused() {
        let storage: std::sync::Arc<dyn swage_storage::store::Storage> =
            std::sync::Arc::new(crate::test_support::MockStorage::new());
        let topic_id = uuid::Uuid::new_v4();
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let gone = parent.join("allotment");
        for (label, path) in [("Work", &parent), ("Allotment", &gone)] {
            storage
                .create_workspace_attachment(swage_storage::model::NewWorkspaceAttachment {
                    topic_id,
                    label: label.into(),
                    path: path.to_string_lossy().into_owned(),
                    permissions: vec!["read".into(), "write".into()],
                    is_trusted: true,
                })
                .await
                .unwrap();
        }
        let write = |attachments: Vec<crate::turn::WorkspaceAttachmentAccess>, path: PathBuf| {
            require_attachment_write_access(&attachments, &path, "file_write")
        };
        let attachments = || async {
            crate::turn::load_workspace_attachment_access(&storage, topic_id)
                .await
                .unwrap()
        };

        let refused = write(attachments().await, gone.join("index.html"))
            .unwrap_err()
            .to_string();
        assert!(refused.contains("'Allotment' is no longer at"), "{refused}");
        write(attachments().await, parent.join("notes.md")).expect("the folder above is there");
        std::fs::create_dir(&gone).unwrap();
        write(attachments().await, gone.join("index.html")).expect("the folder is back");
    }

    /// The folder above a missing one may have been put back as a link, and
    /// the missing one's own trust taken away: a write into it would make it
    /// again all the same.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_missing_folder_is_not_made_again_through_a_link_above_or_without_its_trust() {
        let storage: std::sync::Arc<dyn swage_storage::store::Storage> =
            std::sync::Arc::new(crate::test_support::MockStorage::new());
        let topic_id = uuid::Uuid::new_v4();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (work, moved) = (root.join("work"), root.join("moved"));
        let project = work.join("project");
        std::fs::create_dir(&work).unwrap();
        for (label, path, is_trusted) in [
            ("Work", &work, true),
            ("Moved", &moved, true),
            ("Project", &project, false),
        ] {
            storage
                .create_workspace_attachment(swage_storage::model::NewWorkspaceAttachment {
                    topic_id,
                    label: label.into(),
                    path: path.to_string_lossy().into_owned(),
                    permissions: vec!["read".into(), "write".into()],
                    is_trusted,
                })
                .await
                .unwrap();
        }
        let write = |requested: PathBuf| {
            let storage = storage.clone();
            async move {
                let attachments = crate::turn::load_workspace_attachment_access(&storage, topic_id)
                    .await
                    .unwrap();
                let path = resolve_existing_prefix(&requested, "project").unwrap();
                require_attachment_write_access(&attachments, &path, "file_write")
            }
        };
        let refused = |result: Result<(), ToolError>| {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("'Project' is no longer at"), "{error}");
        };
        refused(write(project.join("index.html")).await);

        std::fs::rename(&work, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &work).unwrap();
        refused(write(project.join("index.html")).await);
        write(moved.join("notes.md"))
            .await
            .expect("the folder that is there");
    }

    /// A folder agents may only read holds them to that where its path leads by
    /// now, trusted or not, though it grants nothing there: in a project moved
    /// with the folder in it, and in a writable folder it was moved into.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_read_only_folder_is_not_written_in_where_a_link_now_leads() {
        use std::os::unix::fs::symlink;

        let storage: std::sync::Arc<dyn swage_storage::store::Storage> =
            std::sync::Arc::new(crate::test_support::MockStorage::new());
        let topic_id = uuid::Uuid::new_v4();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (project, moved) = (root.join("project"), root.join("moved"));
        let (nested, beside) = (project.join("nested"), root.join("beside"));
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir(&beside).unwrap();
        let mut ids = Vec::new();
        for (label, path, permissions, is_trusted) in [
            ("Project", &project, vec!["read", "write"], true),
            ("Nested", &nested, vec!["read"], true),
            ("Beside", &beside, vec!["read"], false),
        ] {
            let attachment = storage
                .create_workspace_attachment(swage_storage::model::NewWorkspaceAttachment {
                    topic_id,
                    label: label.into(),
                    path: path.to_string_lossy().into_owned(),
                    permissions: permissions.into_iter().map(str::to_owned).collect(),
                    is_trusted,
                })
                .await
                .unwrap();
            ids.push(attachment.id);
        }
        std::fs::rename(&project, &moved).unwrap();
        symlink(&moved, &project).unwrap();
        std::fs::rename(&beside, moved.join("beside")).unwrap();
        symlink(moved.join("beside"), &beside).unwrap();
        storage
            .relink_workspace_attachment(ids[0], moved.to_string_lossy().into_owned())
            .await
            .unwrap();

        let attachments = crate::turn::load_workspace_attachment_access(&storage, topic_id)
            .await
            .unwrap();
        for (label, folder) in [("Nested", "nested"), ("Beside", "beside")] {
            let path = moved.join(folder).join("notes.md");
            let error = require_attachment_write_access(&attachments, &path, "file_write")
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(&format!("workspace '{label}' has read-only access")),
                "{error}"
            );
        }
        require_attachment_write_access(&attachments, &moved.join("notes.md"), "file_write")
            .expect("the project's own files");
    }

    /// A workspace that gives no write keeps that where the file is named
    /// under `~/`. Another device's home folder is not this machine's, so a
    /// write there has to give the whole path.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_write_named_under_the_home_folder_is_held_to_its_workspace() {
        let home = std::fs::canonicalize(std::env::var_os("HOME").unwrap()).unwrap();
        let folder = format!(".swage-test-{}", uuid::Uuid::new_v4());
        let dir = tempfile::tempdir().unwrap();
        let ctx = writable_test_context(dir.path(), vec![home.clone()]);
        let session = ctx
            .storage()
            .get_session(uuid::Uuid::parse_str(ctx.session_id()).unwrap())
            .await
            .unwrap()
            .unwrap();
        ctx.storage()
            .create_workspace_attachment(swage_storage::NewWorkspaceAttachment {
                topic_id: session.topic_id,
                label: "Kept".into(),
                path: home.join(&folder).display().to_string(),
                permissions: vec!["read".into()],
                is_trusted: true,
            })
            .await
            .unwrap();
        let kept = json!({ "path": format!("~/{folder}/notes.md"), "content": "x" });
        let refused = require_native_file_write_access("file_write", &kept, &ctx, false)
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("Kept"), "{refused}");

        // On a device the same file is refused by its short name, whether or
        // not a workspace here seems to hold it, and left to the device by its
        // whole path.
        let elsewhere = format!("{folder}-elsewhere/notes.md");
        for (path, is_left_to_the_device) in [
            (format!("~/{folder}/notes.md"), false),
            (format!("~/{elsewhere}"), false),
            (home.join(&elsewhere).display().to_string(), true),
        ] {
            let write = json!({ "path": path, "content": "x" });
            let checked = require_native_file_write_access("file_write", &write, &ctx, true).await;
            assert_eq!(
                checked.is_ok(),
                is_left_to_the_device,
                "{path}: {checked:?}"
            );
            if !is_left_to_the_device {
                let msg = checked.unwrap_err().to_string();
                assert!(msg.contains(&format!("./{path}")), "{msg}");
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn regression_device_preflight_does_not_traverse_unattached_host_paths() {
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("cycle", dir.path().join("cycle")).unwrap();
        let ctx = writable_test_context(dir.path(), vec![]);
        let result = require_native_file_write_access(
            "file_write",
            &json!({"path":"cycle/notes"}),
            &ctx,
            true,
        )
        .await;
        assert!(
            result.is_ok(),
            "host traversal blocked device-owned path: {result:?}"
        );
    }
}
