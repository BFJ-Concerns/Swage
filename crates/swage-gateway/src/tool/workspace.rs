//! Workspace path validation and tool-output handling.
//!
//! File and shell tools receive their working directory and permitted paths
//! from attached workspaces or managed turn scratch roots. This module keeps
//! path operations within those runtime-provided boundaries.

use serde_json::{Value, json};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use swage_core::ToolError;
use swage_protocol::client::question::LocationAccess;
use swage_tool::context::ToolContext;

const TOOL_OUTPUT_ROOT: &str = ".swage/tool-output";

/// The text classification sample size, before completing a split character.
const BINARY_SAMPLE_BYTES: usize = 8192;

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
/// The path includes the turn id and tool-call id where available so repeated
/// calls do not overwrite each other while remaining readable by `file_read`.
pub fn tool_output_artifact_path(ctx: &dyn ToolContext, filename: &str) -> ToolOutputArtifactPath {
    let turn_id = ctx
        .turn_id()
        .map(|id| id.to_string())
        .unwrap_or_else(|| "adhoc".to_string());
    let call_id = ctx
        .call_id()
        .map(sanitise_path_segment)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let artifact = format!("{turn_id}/{call_id}/{filename}");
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
pub(super) async fn create_pending_tool_output_artifact(
    ctx: &dyn ToolContext,
    path: &Path,
) -> io::Result<(tokio::fs::File, PendingToolOutput)> {
    let base = ctx
        .tool_output_directory()
        .unwrap_or_else(|| ctx.working_directory())
        .to_owned();
    let root = tool_output_root(ctx);
    let relative = path
        .strip_prefix(&root)
        .map_err(io::Error::other)?
        .to_owned();
    tokio::task::spawn_blocking(move || create_output_file(&base, &relative))
        .await
        .map_err(io::Error::other)?
        .map(|(file, pending)| (tokio::fs::File::from_std(file), pending))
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
pub(crate) fn create_relative_directories(
    base: &std::fs::File,
    path: &Path,
) -> io::Result<std::fs::File> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;

    let mut dir = base.try_clone()?;
    for component in path.components() {
        let Component::Normal(component) = component else {
            return Err(io::Error::other("expected a relative directory component"));
        };
        let component = CString::new(component.as_bytes()).map_err(io::Error::other)?;
        // SAFETY: the descriptor and NUL-terminated name remain valid for both calls.
        if unsafe { libc::mkdirat(dir.as_raw_fd(), component.as_ptr(), 0o700) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error);
            }
        }
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                component.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the successful openat returned a new descriptor.
        dir = unsafe { std::fs::File::from_raw_fd(fd) };
    }
    Ok(dir)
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

    let base = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(base)?;
    let root = create_relative_directories(&base, Path::new(TOOL_OUTPUT_ROOT))?;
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
    let parent = create_relative_directories(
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
/// home.
pub(crate) struct PrivatePlace {
    path: PathBuf,
    is_data_root: bool,
    reopenable: bool,
}

impl PrivatePlace {
    fn closed_to(&self, root: &Path) -> bool {
        !self.reopenable || !root.starts_with(&self.path)
    }
}

fn protected_from_tools(path: &Path, private: &[PrivatePlace]) -> bool {
    private
        .iter()
        .any(|place| !place.reopenable && path.starts_with(&place.path))
}

fn private_operator_path(tool_name: &str) -> ToolError {
    ToolError::ExecutionFailed {
        name: tool_name.to_owned(),
        message: "Operator credentials are outside tool access.".into(),
    }
}

/// The private places of the gateway a tool runs in. A context with no
/// gateway behind it — a device's receiver, a nested tool's — has none:
/// its own host enforces its roots.
pub(crate) fn private_places(ctx: &dyn ToolContext) -> Vec<PrivatePlace> {
    let Some(state) = ctx
        .as_any()
        .downcast_ref::<crate::tool_executor::GatewayToolContext>()
        .and_then(|gateway| gateway.app_state())
    else {
        return Vec::new();
    };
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
    let mut places: Vec<_> = masked
        .into_iter()
        .map(|path| PrivatePlace {
            is_data_root: path == data_root,
            path,
            reopenable: true,
        })
        .collect();
    if let Some(path) = state.access_gate.operator_directory() {
        places.push(PrivatePlace {
            path: path.to_owned(),
            is_data_root: false,
            reopenable: false,
        });
    }
    places
}

/// Whether `path`, reached through `root`, is in a private place that root
/// does not open.
pub(crate) fn hidden_from(root: &Path, path: &Path, private: &[PrivatePlace]) -> bool {
    private
        .iter()
        .any(|place| path.starts_with(&place.path) && place.closed_to(root))
}

/// The private places `root` does not open, which a walk of the tree under
/// it passes by.
pub(crate) fn closed_places(ctx: &dyn ToolContext, root: &Path) -> Vec<PathBuf> {
    private_places(ctx)
        .into_iter()
        .filter(|place| place.closed_to(root))
        .map(|place| place.path)
        .collect()
}

/// What a person is told a location holds before they allow it, where it
/// is, holds or lies in private places: the data root, then every other
/// private place it reaches, each named once by its outermost path.
fn private_place_note(path: &Path, private: &[PrivatePlace]) -> Option<String> {
    let reached: Vec<&PrivatePlace> = private
        .iter()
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

pub fn location_approval_error(
    tool_name: &str,
    ctx: &dyn ToolContext,
    requested: &str,
    access: LocationAccess,
    directory_target: bool,
) -> ToolError {
    let private = private_places(ctx);
    let target = resolve_request(ctx, requested);
    if target
        .as_deref()
        .is_some_and(|target| protected_from_tools(target, &private))
    {
        return private_operator_path(tool_name);
    }
    let path = approval_root_for_request(ctx, requested, directory_target)
        .unwrap_or_else(|| PathBuf::from(requested));
    // A private place the directory asked about would not open — a masked
    // file such as `~/.netrc` beside it — is asked about itself, so that
    // allowing the question opens what was asked for.
    let path = target
        .and_then(|target| closed_place_holding(&target, &path, &private))
        .unwrap_or(path);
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
    ToolError::RequiresLocationApproval {
        name: tool_name.to_string(),
        path: path.to_owned(),
        access,
        holds,
        within_private,
        timeout_secs: None,
        timeout_policy: None,
    }
}

/// Resolves a tool path against the current turn's workspace roots.
///
/// Relative paths are interpreted from `ctx.working_directory()`. Absolute
/// paths are accepted only when they remain inside the working directory, one
/// of `ctx.allowed_paths()`, or the `.swage/tool-output` subtree of the
/// output directory, or the shipped-skill projection. Built-in file tools use
/// this resolver as their runtime permission boundary so location approvals can
/// take effect without rebuilding a sandbox mount set mid-turn. Output and
/// shipped-skill grants permit reads only.
pub fn resolve_context_path(
    ctx: &dyn ToolContext,
    requested: &str,
) -> Result<ResolvedToolPath, String> {
    resolve_context_path_for_access(ctx, requested, LocationAccess::Read)
}

pub(super) fn resolve_context_path_for_access(
    ctx: &dyn ToolContext,
    requested: &str,
    access: LocationAccess,
) -> Result<ResolvedToolPath, String> {
    let working_directory = canonical_existing_root(ctx.working_directory())?;
    let allowed_roots = context_roots(ctx, access)?;

    let candidate = if Path::new(requested).is_absolute() {
        PathBuf::from(requested)
    } else {
        working_directory.join(requested)
    };
    let private = private_places(ctx);
    let mut last_error = None;
    for root in allowed_roots {
        match validate_path(&root, &candidate) {
            Ok(path) if !hidden_from(&root, &path, &private) => {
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
    let working_directory = canonical_existing_root(ctx.working_directory())?;
    let allowed_roots = context_roots(ctx, LocationAccess::Write)?;

    let candidate = if Path::new(requested).is_absolute() {
        PathBuf::from(requested)
    } else {
        working_directory.join(requested)
    };
    let private = private_places(ctx);
    let mut last_error = None;
    for root in allowed_roots {
        match validate_new_path(&root, &candidate) {
            Ok(path) if !hidden_from(&root, &path, &private) => {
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
/// Device and nested-tool receivers use a serialised context after their
/// gateway preflight. Devices also enforce their own workspace roots. Other
/// contexts without authority fail closed.
pub async fn require_workspace_write_access(
    ctx: &dyn ToolContext,
    path: &Path,
    tool_name: &str,
) -> Result<(), ToolError> {
    if protected_from_tools(path, &private_places(ctx)) {
        return Err(private_operator_path(tool_name));
    }
    require_runtime_read_only(ctx, path, tool_name)?;
    // Both DeviceConnection and NestedToolRuntime preflight gateway attachments
    // before dispatching native tools with this wire context. The type alone
    // carries no attachment authority; those callers own the preceding check.
    if ctx
        .as_any()
        .is::<swage_tool::context::SerializableToolContext>()
    {
        return Ok(());
    }
    let attachments = workspace_attachment_access(ctx, tool_name).await?;
    require_attachment_write_access(&attachments, path, tool_name)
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
    let policy = gateway
        .app_state()
        .and_then(|state| state.operator_policy.as_deref());
    if let Some(policy) = policy {
        policy
            .database
            .active_workspace(&session)
            .map_err(|error| failure(format!("Cannot check workspace write access: {error}")))?;
    }
    let attachments =
        crate::turn::load_workspace_attachment_access(gateway.storage(), policy, session.topic_id)
            .await
            .map_err(|error| failure(format!("Cannot check workspace write access: {error}")))?;
    Ok(attachments)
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
    // A more specific attachment overrides its parent. Equally specific,
    // conflicting declarations retain the read-only restriction.
    let effective = attachments
        .iter()
        .filter(|access| access.grant.is_trusted || !access.grant.can_write)
        .filter_map(|access| {
            let root = access
                .grant
                .path
                .canonicalize()
                .unwrap_or_else(|_| access.grant.path.clone());
            path.starts_with(&root).then_some((root, access))
        })
        .max_by_key(|(root, access)| (root.components().count(), !access.grant.can_write));
    if let Some((_, access)) = effective
        && !access.grant.can_write
    {
        return Err(failure(format!(
            "Permission denied: workspace '{}' has read-only access: {}",
            access.label,
            path.display()
        )));
    }
    Ok(())
}

/// Checks attachment access before native file mutations leave the gateway.
/// Device paths outside gateway attachments remain governed by the device.
pub(crate) async fn require_native_file_write_access(
    tool_name: &str,
    params: &Value,
    ctx: &dyn ToolContext,
    device_owned: bool,
) -> Result<(), ToolError> {
    let paths = native_write_paths(tool_name, params)?;
    if paths.is_empty() {
        return Ok(());
    }
    let attachments = workspace_attachment_access(ctx, tool_name).await?;
    for requested in paths {
        let path = Path::new(requested);
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            ctx.working_directory().join(path)
        };
        let path = normalise_path(&path);
        if device_owned
            && !attachments.iter().any(|access| {
                path.starts_with(&access.grant.path) || path.starts_with(&access.declared_path)
            })
        {
            // This path belongs to the paired machine. Only its receiver
            // can resolve it; traversing the host filesystem is unrelated.
            continue;
        }
        let path = resolve_existing_prefix(&path, requested).map_err(|message| {
            ToolError::ExecutionFailed {
                name: tool_name.to_owned(),
                message,
            }
        })?;
        if protected_from_tools(&path, &private_places(ctx)) {
            return Err(private_operator_path(tool_name));
        }
        require_runtime_read_only(ctx, &path, tool_name)?;
        require_attachment_write_access(&attachments, &path, tool_name)?;
    }
    Ok(())
}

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

#[cfg(target_os = "linux")]
pub(crate) async fn preflight_placed_file(
    tool_name: &str,
    params: &Value,
    ctx: &dyn ToolContext,
) -> Result<(), ToolError> {
    match tool_name {
        "file_read" | "file_list" | "file_search" => {
            let path = params["path"].as_str().unwrap_or(".");
            resolve_context_path(ctx, path).map_err(|_| {
                location_approval_error(
                    tool_name,
                    ctx,
                    path,
                    LocationAccess::Read,
                    tool_name != "file_read",
                )
            })?;
        }
        "file_write" | "file_edit" => {
            for path in native_write_paths(tool_name, params)? {
                let resolved = if tool_name == "file_write" {
                    resolve_new_context_path(ctx, path)
                } else {
                    resolve_context_path_for_access(ctx, path, LocationAccess::Write)
                }
                .map_err(|_| {
                    location_approval_error(tool_name, ctx, path, LocationAccess::Write, false)
                })?;
                require_workspace_write_access(ctx, &resolved.path, tool_name).await?;
            }
        }
        _ => {}
    }
    Ok(())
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
/// Works with both existing and not-yet-existing paths — the normalisation
/// step resolves `..` components without requiring the path to be on disk.
/// Symlink targets are checked even when their final path does not exist yet.
pub fn validate_path(
    workspace_root: &Path,
    requested: impl AsRef<Path>,
) -> Result<PathBuf, String> {
    let requested = requested.as_ref();
    let display = requested.display();
    // Absolute paths are only accepted if they fall inside the workspace root.
    let raw = if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        workspace_root.join(requested)
    };

    // Manually normalise `.` and `..` without requiring the path to exist.
    let normalised = normalise_path(&raw);

    // The workspace root itself must be canonical so starts_with is reliable.
    let canonical_root = workspace_root
        .canonicalize()
        .unwrap_or_else(|_| workspace_root.to_path_buf());

    let resolved = resolve_existing_prefix(&normalised, &display.to_string())?;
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

/// Reads a file for a file tool. Text is read whole; a binary file is never
/// read past its classification sample, so a multi-gigabyte model or archive
/// costs a few kilobytes rather than its size in memory.
pub async fn read_file_content(path: &Path) -> io::Result<FileContent> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut file = std::fs::File::open(&path)?;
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
        json!({
            "output": output,
            "truncated": true,
            "total_bytes": total_bytes,
        })
    } else {
        json!({ "output": output })
    }
}

/// Builds JSON output for a textual result that can be continued by calling a
/// follow-up tool with a byte offset.
///
/// Small first-surface results keep the historical `{ "output": ... }` shape.
/// Offset or truncated results include the offset, total byte count, and a
/// ready-to-use follow-up invocation when more content remains.
pub fn continuable_output_value(
    content: &str,
    max_bytes: usize,
    offset_bytes: usize,
    follow_up_tool: &str,
    mut follow_up_arguments: serde_json::Map<String, Value>,
) -> Result<Value, String> {
    if max_bytes == 0 {
        return Err("max_output_bytes must be positive".to_owned());
    }
    if offset_bytes > content.len() || !content.is_char_boundary(offset_bytes) {
        return Err(
            "offset_bytes must be a valid UTF-8 byte boundary within the result".to_owned(),
        );
    }

    let remaining = &content[offset_bytes..];
    let mut value = truncated_output_value(remaining, max_bytes);
    let output_len = value
        .get("output")
        .and_then(Value::as_str)
        .map(str::len)
        .unwrap_or(0);
    if output_len == 0 && !remaining.is_empty() {
        return Err(
            "the installation's output limit is too small to return the next character".to_owned(),
        );
    }
    let next_offset = offset_bytes + output_len;

    if offset_bytes > 0 || next_offset < content.len() {
        let object = value
            .as_object_mut()
            .expect("truncated_output_value always returns an object");
        object.insert("offset_bytes".to_string(), json!(offset_bytes));
        object.insert("total_bytes".to_string(), json!(content.len()));
    }

    if next_offset < content.len() {
        follow_up_arguments.insert("offset_bytes".to_string(), json!(next_offset));
        let object = value
            .as_object_mut()
            .expect("truncated_output_value always returns an object");
        object.insert("truncated".to_string(), json!(true));
        object.insert("next_offset_bytes".to_string(), json!(next_offset));
        object.insert(
            "follow_up".to_string(),
            json!({
                "tool": follow_up_tool,
                "arguments": follow_up_arguments,
            }),
        );
    }

    Ok(value)
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

/// Normalises a path by resolving `.` and `..` components without touching
/// the filesystem. This allows safe path checks on paths that don't exist yet.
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

fn context_roots(ctx: &dyn ToolContext, access: LocationAccess) -> Result<Vec<PathBuf>, String> {
    let mut roots = vec![canonical_existing_root(ctx.working_directory())?];
    for path in swage_tool::context::path_grants(ctx, access) {
        let root = if !path.exists() {
            resolve_existing_prefix(&normalise_path(path), &path.to_string_lossy())?
        } else if path.is_file() {
            // A single file allowed on its own, such as a masked one the
            // person was asked about.
            path.canonicalize().map_err(|error| {
                format!("Granted file is unavailable: {}: {error}", path.display())
            })?
        } else {
            canonical_existing_root(path)?
        };
        if !roots.contains(&root) {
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
    Ok(roots)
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

/// The path a tool asked for, absolute and with every link followed.
fn resolve_request(ctx: &dyn ToolContext, requested: &str) -> Option<PathBuf> {
    let raw = if Path::new(requested).is_absolute() {
        PathBuf::from(requested)
    } else {
        canonical_existing_root(ctx.working_directory())
            .ok()?
            .join(requested)
    };
    resolve_existing_prefix(&normalise_path(&raw), requested).ok()
}

/// The private place holding `target` that a grant of `root` would not
/// open, if there is one.
fn closed_place_holding(target: &Path, root: &Path, private: &[PrivatePlace]) -> Option<PathBuf> {
    private
        .iter()
        .find(|place| target.starts_with(&place.path) && place.closed_to(root))
        .map(|place| place.path.clone())
}

fn approval_root_for_request(
    ctx: &dyn ToolContext,
    requested: &str,
    directory_target: bool,
) -> Option<PathBuf> {
    let resolved = resolve_request(ctx, requested)?;
    // Missing parents are part of the requested location, not a reason to
    // grant access to a broader existing ancestor.
    if resolved.is_dir() || (directory_target && !resolved.exists()) {
        Some(resolved)
    } else {
        resolved.parent().map(Path::to_path_buf)
    }
}

/// Follows every symlink before appending missing path components, including
/// links whose targets do not exist yet. Relative link targets start at the
/// link's parent, and a traversal bound refuses cycles.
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
                resolved.pop();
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
            read_granted_paths: vec![],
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
            read_granted_paths: vec![],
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
        let ToolError::RequiresLocationApproval { path, .. } = error else {
            panic!("location approval expected")
        };
        ctx.allowed_paths.push(PathBuf::from(path));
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

        let ToolError::RequiresLocationApproval { path, .. } =
            location_approval_error("file_read", &ctx, "plan", LocationAccess::Read, false)
        else {
            panic!("location approval expected");
        };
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
    async fn file_tools_read_search_and_edit_unicode_notes() {
        use crate::tool::{
            Tool, file_edit::FileEditTool, file_read::FileReadTool, file_search::FileSearchTool,
        };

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

        let search = FileSearchTool {
            max_output_bytes: 1024,
        }
        .execute(json!({"pattern": "दुनिया"}), &ctx)
        .await
        .unwrap();
        assert!(search["output"].as_str().unwrap().contains("नमस्ते दुनिया"));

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

    #[test]
    fn continuable_output_rejects_zero_limit() {
        let result = continuable_output_value("abcdef", 0, 0, "file_read", serde_json::Map::new());

        assert_eq!(result.unwrap_err(), "max_output_bytes must be positive");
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
            read_granted_paths: vec![],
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
            ToolError::RequiresLocationApproval { path, .. } => path,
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
            read_granted_paths: vec![],
            user_info: None,
            call_id: None,
            turn_id: None,
        };
        let target = dir.path().join("missing-Annexe");
        for name in ["inspect_tree", "file_list"] {
            for directory_target in [true, false] {
                let error = location_approval_error(
                    name,
                    &ctx,
                    "../missing-Annexe",
                    LocationAccess::Read,
                    directory_target,
                );
                let ToolError::RequiresLocationApproval { path, .. } = error else {
                    panic!("expected location approval, got {error:?}");
                };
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
    fn call_scoped_read_grant_opens_reads_and_preserves_independent_writes() {
        use swage_tool::context::{MockToolContext, serialise_tool_context};

        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside = outside.path().canonicalize().unwrap();
        let writable = outside.join("writable");
        std::fs::create_dir(&writable).unwrap();
        let reference = outside.join("notes.txt");
        std::fs::write(&reference, "notes").unwrap();

        let mut ctx = MockToolContext::new("gateway", "session");
        ctx.working_directory = workspace.path().to_path_buf();
        ctx.read_granted_paths = vec![outside];
        ctx.allowed_paths = vec![writable.clone()];
        let ctx = serialise_tool_context(&ctx);

        let path = reference.to_str().unwrap();
        assert_eq!(resolve_context_path(&ctx, path).unwrap().path, reference);
        assert!(resolve_context_path_for_access(&ctx, path, LocationAccess::Write).is_err());
        assert!(resolve_new_context_path(&ctx, path).is_err());
        let output = writable.join("output.txt");
        assert_eq!(
            resolve_new_context_path(&ctx, output.to_str().unwrap())
                .unwrap()
                .path,
            output,
        );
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
            read_granted_paths: vec![],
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
            read_granted_paths: vec![],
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
            Arc::new(crate::turn::tests::MockProvider::new(vec![]))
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
            reopenable: true,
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
    fn a_grant_cannot_reopen_the_operator_directory() {
        let custody = Path::new("/operator/state");
        let credential = custody.join("private");
        let private = [PrivatePlace {
            path: custody.into(),
            is_data_root: false,
            reopenable: false,
        }];
        assert!(hidden_from(custody, &credential, &private));
        assert!(hidden_from(&credential, &credential, &private));
        assert!(protected_from_tools(&credential, &private));
    }

    #[test]
    fn a_location_that_contains_several_private_places_names_each() {
        let place = |path: &str, is_data_root| PrivatePlace {
            path: PathBuf::from(path),
            is_data_root,
            reopenable: true,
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
        let Err(ToolError::RequiresLocationApproval {
            path,
            access,
            holds,
            ..
        }) = read
        else {
            panic!("a read of the data root must be asked about: {read:?}");
        };
        assert_eq!(PathBuf::from(&path), dir.join("data"));
        assert_eq!(access, LocationAccess::Read);
        let holds = holds.expect("the question says what the location holds");
        assert!(
            holds.contains("database") && holds.contains("secret store"),
            "{holds}"
        );

        let found = crate::tool::file_search::FileSearchTool {
            max_output_bytes: 1 << 20,
        }
        .execute(json!({"pattern": "needle"}), &ctx)
        .await
        .unwrap();
        let output = found["output"].as_str().unwrap();
        assert!(output.contains("notes.txt"), "{output}");
        assert!(!output.contains("config.toml"), "{output}");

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
            approval_root_for_request(&ctx, "new/notes", false).unwrap(),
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
            assert!(
                matches!(result, Err(ToolError::ExecutionFailed { ref message, .. }) if message.contains("read-only")),
                "artefact must be refused before reading or editing: {result:?}"
            );
        } else {
            assert!(
                matches!(
                    result,
                    Err(ToolError::RequiresLocationApproval {
                        access: LocationAccess::Write,
                        ..
                    })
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
                Err(ToolError::RequiresLocationApproval {
                    access: LocationAccess::Read,
                    ..
                })
            ),
            "output grant exposed earlier scratch content: {outside:?}"
        );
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
