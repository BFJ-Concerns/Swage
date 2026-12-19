//! Preserve systemd ownership when restarting a supervised gateway.
//!
//! The unit's next invocation determines its data root. Read the service
//! manager's environment and check that root before asking for a restart.
//! The replacement takes its own hold and publishes a launch record under
//! the runtime directory resolved from that same environment.

use std::{collections::BTreeMap, path::Path, time::Duration};

use swage_client::error::ClientError;
use tokio::process::Command;

use crate::launch::Observed;

use super::{RestartArgs, recovery::GatewayLifecycleEnvironment};

const RESTART_HEALTH_TIMEOUT: Duration = Duration::from_secs(30);
const MANAGER_QUERY_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(PartialEq, Eq)]
pub(super) struct GatewayService {
    unit: String,
    user: bool,
}

trait ServiceManager {
    async fn output(
        &self,
        service: &GatewayService,
        args: &[&str],
    ) -> std::io::Result<std::process::Output>;
}

struct Systemd;
impl ServiceManager for Systemd {
    async fn output(
        &self,
        service: &GatewayService,
        args: &[&str],
    ) -> std::io::Result<std::process::Output> {
        let mut command = service.command();
        command.args(args);
        if args.first() == Some(&"restart") {
            // The manager applies the unit's stop and start timeouts. A slow
            // stop gets its full allowance before the new gateway's health
            // deadline begins.
            command.output().await
        } else {
            tokio::time::timeout(MANAGER_QUERY_TIMEOUT, command.output()).await?
        }
    }
}

fn refused(reason: impl Into<String>) -> ClientError {
    ClientError::GatewayRestartRefused {
        reason: reason.into(),
    }
}

impl GatewayService {
    fn command(&self) -> Command {
        let mut command = Command::new("systemctl");
        if self.user {
            command.arg("--user");
            // The gateway may use its own runtime directory for launch
            // records. Talk to systemd through the account's login session.
            let account = unsafe { libc::geteuid() };
            let session = std::path::PathBuf::from(format!("/run/user/{account}"));
            if session.join("systemd/private").exists() || session.join("bus").exists() {
                command.env("XDG_RUNTIME_DIR", session);
                command.env_remove("DBUS_SESSION_BUS_ADDRESS");
            }
        }
        command.arg("--no-ask-password");
        command.kill_on_drop(true);
        command
    }

    pub(super) async fn restart(
        &self,
        args: &RestartArgs,
        previous: u32,
        from_metadata: bool,
    ) -> Result<(), ClientError> {
        self.restart_with(args, previous, from_metadata, &Systemd)
            .await
    }

    async fn restart_with(
        &self,
        args: &RestartArgs,
        previous: u32,
        from_metadata: bool,
        manager: &impl ServiceManager,
    ) -> Result<(), ClientError> {
        if args.port.is_some() || args.host.is_some() || args.foreground || args.log_file.is_some()
        {
            return Err(refused(format!(
                "{} owns this gateway. Change its service configuration and restart without CLI overrides.",
                self.unit
            )));
        }
        let environment = self.next_environment(manager).await.map_err(|reason| {
            refused(format!(
                "Cannot establish the data root for the next start of {}: {reason}",
                self.unit
            ))
        })?;
        let root = environment.swage_home();
        // systemd opens the directory itself. Release the reservation
        // immediately before asking it to start so the new process can hold it.
        drop(super::restart::preflight(root, previous, from_metadata)?);
        let began_after = chrono::Utc::now();
        let output = manager
            .output(self, &["restart", "--", &self.unit])
            .await
            .map_err(|error| {
                refused(format!(
                    "Cannot run systemctl restart for {}: {error}",
                    self.unit
                ))
            })?;
        if !output.status.success() {
            return Err(ClientError::GatewayRestartFailed {
                reason: format!(
                    "systemd restart of {} failed: {}",
                    self.unit,
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
            });
        }
        let identified = std::cell::Cell::new(None);
        let observe = async || {
            let directory = match environment.launch_directory() {
                Ok(directory) => directory,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => {
                    return Err(format!(
                        "Cannot locate the launch directory for {}: {error}",
                        root.display()
                    ));
                }
            };
            let Some(entry) = super::recovery::observe_launch(
                &directory,
                &environment.metadata_path(),
                root,
                |record| record.process.pid != previous && record.began_at >= began_after,
            )?
            else {
                return Ok(None);
            };
            let pid = entry.record.process.pid;
            let in_unit = || {
                std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
                    .ok()
                    .and_then(|cgroup| service_from_cgroup(&cgroup))
                    .as_ref()
                    == Some(self)
            };
            let belongs = identified.get() == Some(entry.record.process)
                || self.owns_replacement(manager, &entry, in_unit).await;
            if belongs {
                identified.set(Some(entry.record.process));
            }
            Ok(belongs.then_some(entry))
        };
        let address =
            super::start::wait_for_launch(RESTART_HEALTH_TIMEOUT, observe, super::start::healthy)
                .await
                .map_err(|reason| ClientError::GatewayRestartFailed {
                    reason: format!("{}: {reason} Inspect the service journal.", self.unit),
                })?;
        println!(
            "Gateway restarted through {} and is healthy on {address}",
            self.unit
        );
        Ok(())
    }

    async fn owns_replacement(
        &self,
        manager: &impl ServiceManager,
        entry: &Observed,
        in_unit: impl FnOnce() -> bool,
    ) -> bool {
        let identity = self
            .read(
                manager,
                &["show", "--property=MainPID,InvocationID", "--", &self.unit],
            )
            .await
            .unwrap_or_default();
        let fields: BTreeMap<_, _> = identity
            .lines()
            .filter_map(|line| line.split_once('='))
            .collect();
        if entry.running {
            match fields
                .get("MainPID")
                .and_then(|pid| pid.parse::<u32>().ok())
            {
                None | Some(0) => in_unit(),
                Some(pid) => pid == entry.record.process.pid,
            }
        } else {
            let invocation = fields.get("InvocationID").copied();
            invocation.is_some() && invocation == entry.record.invocation.as_deref()
        }
    }

    async fn read(&self, manager: &impl ServiceManager, args: &[&str]) -> Result<String, String> {
        let output = manager
            .output(self, args)
            .await
            .map_err(|error| format!("Cannot query systemctl for {}: {error}", self.unit))?;
        if !output.status.success() {
            return Err(format!(
                "systemd query failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        String::from_utf8(output.stdout).map_err(|error| error.to_string())
    }

    async fn next_environment(
        &self,
        manager: &impl ServiceManager,
    ) -> Result<GatewayLifecycleEnvironment, String> {
        let body = self.read(manager, &[
            "show", "--all", "--property=ExecStart,ExecStartPre,ExecCondition,ExecStop,ExecStopPost,User,WorkingDirectory,RootDirectory,RootImage,PAMName,DynamicUser,SetLoginEnvironment,Environment,EnvironmentFiles,PassEnvironment,UnsetEnvironment,RuntimeDirectory,BindPaths,BindReadOnlyPaths,TemporaryFileSystem,ProtectHome,MountImages,RootEphemeral", "--", &self.unit,
        ]).await?;
        let properties: BTreeMap<_, _> = body
            .lines()
            .filter_map(|line| line.split_once('='))
            .collect();
        let get = |name| properties.get(name).copied().unwrap_or_default();
        if !gateway_exec_start(get("ExecStart")) {
            return Err("ExecStart does not identify a direct Swage gateway invocation".into());
        }
        for property in [
            "ExecStartPre",
            "ExecCondition",
            "ExecStop",
            "ExecStopPost",
            "RootDirectory",
            "RootImage",
            "PAMName",
            "RuntimeDirectory",
            "BindPaths",
            "BindReadOnlyPaths",
            "TemporaryFileSystem",
            "MountImages",
        ] {
            if !get(property).is_empty() {
                return Err(format!(
                    "{property} can change the replacement's environment or filesystem"
                ));
            }
        }
        if ["DynamicUser", "RootEphemeral"]
            .into_iter()
            .any(|property| get(property) == "yes")
            || !matches!(get("ProtectHome"), "" | "no")
        {
            return Err("The unit changes the replacement's filesystem or account".into());
        }
        let mut values = BTreeMap::new();
        // systemd establishes HOME from the service account for user units
        // and system units with User= unless SetLoginEnvironment=no.
        let account = account_home(get("User"), self.user).await?;
        if get("SetLoginEnvironment") != "no" && (self.user || !get("User").is_empty()) {
            values.insert("HOME".into(), account.clone());
        }
        values.extend(assignments(get("Environment"))?);
        read_environment_files(get("EnvironmentFiles"), &mut values)?;
        let unset = words(get("UnsetEnvironment"))?;
        let pass = words(get("PassEnvironment"))?;
        let inherited: Vec<_> = ["HOME", "SWAGE_HOME", "XDG_RUNTIME_DIR"]
            .into_iter()
            .filter(|name| {
                !values.contains_key(*name)
                    && !unset.iter().any(|key| key == name)
                    && (self.user || pass.iter().any(|key| key == name))
            })
            .collect();
        if !inherited.is_empty() {
            // show-environment prints one shell assignment per line. Only
            // interpret values the service can inherit and actually uses.
            let environment = self.read(manager, &["show-environment"]).await?;
            for line in environment.lines() {
                if let Some((name, raw)) = line.split_once('=')
                    && inherited.contains(&name)
                {
                    let invalid = || format!("Cannot interpret systemd's {name}");
                    if raw.starts_with("$'") {
                        return Err(invalid());
                    }
                    let parsed = words(line).map_err(|_| invalid())?;
                    let [assignment] = parsed.as_slice() else {
                        return Err(invalid());
                    };
                    let (_, value) = assignment.split_once('=').ok_or_else(invalid)?;
                    values.insert(name.into(), value.into());
                }
            }
        }
        for unset in unset {
            if let Some((name, value)) = unset.split_once('=') {
                if values.get(name).is_some_and(|current| current == value) {
                    values.remove(name);
                }
            } else {
                values.remove(&unset);
            }
        }
        let directory = working_directory(get("WorkingDirectory"), &account, self.user)?;
        lifecycle_environment(values, directory)
    }
}

fn gateway_exec_start(property: &str) -> bool {
    let Some((path, tail)) = property
        .strip_prefix("{ path=")
        .and_then(|value| value.split_once(" ; argv[]="))
    else {
        return false;
    };
    let Some((argv, _)) = tail.split_once(" ; ") else {
        return false;
    };
    if property.matches("{ path=").count() != 1 || argv.contains(['$', '%']) {
        return false;
    }
    let Ok(argv) = words(argv) else {
        return false;
    };
    Path::new(path).is_absolute()
        && Path::new(path)
            .file_name()
            .is_some_and(|name| name == "swage")
        && argv.first().is_some_and(|arg| arg == path)
        && (argv.get(1).is_some_and(|arg| arg == "--server-mode")
            || (argv.get(1).is_some_and(|arg| arg == "gateway")
                && argv.get(2).is_some_and(|arg| arg == "start")
                && argv.iter().any(|arg| arg == "--foreground")))
}

async fn account_home(user: &str, user_service: bool) -> Result<String, String> {
    // SAFETY: geteuid has no preconditions.
    let account = unsafe { libc::geteuid() }.to_string();
    let user = if user.is_empty() {
        if user_service { &account } else { "0" }
    } else {
        user
    };
    let output = tokio::time::timeout(
        MANAGER_QUERY_TIMEOUT,
        Command::new("getent")
            .kill_on_drop(true)
            .args(["passwd", user])
            .output(),
    )
    .await
    .map_err(|error| format!("Service account lookup with getent timed out: {error}"))?
    .map_err(|error| format!("Cannot run getent for the service account: {error}"))?;
    let output_text = std::str::from_utf8(&output.stdout)
        .map_err(|error| format!("Cannot read the service account returned by getent: {error}"))?;
    let fields: Vec<_> = output_text.trim_end().split(':').collect();
    if !output.status.success() || fields.len() != 7 || fields[2] != account {
        return Err("Cannot inspect a service running under another or an unknown account".into());
    }
    Ok(fields[5].into())
}

fn working_directory<'a>(
    property: &'a str,
    account_home: &'a str,
    user_service: bool,
) -> Result<&'a str, String> {
    // systemctl renders an optional working directory with a leading '!'.
    let optional = property.strip_prefix('!');
    let directory = match optional.unwrap_or(property) {
        "" if user_service => account_home,
        "" => "/",
        "~" => account_home,
        path => path,
    };
    if optional.is_some() && !Path::new(directory).is_dir() {
        return Err("The optional service working directory does not exist".into());
    }
    Ok(directory)
}

fn lifecycle_environment(
    values: BTreeMap<String, String>,
    cwd: &str,
) -> Result<GatewayLifecycleEnvironment, String> {
    let cwd = Path::new(cwd);
    if !cwd.is_absolute() {
        return Err("The unit's working directory is not absolute".into());
    }
    let mut bytes = Vec::new();
    for (name, value) in values {
        bytes.extend(format!("{name}={value}\0").bytes());
    }
    let mut environment = super::recovery::lifecycle_environment_from_bytes(&bytes)
        .ok_or("The service environment provides neither a usable SWAGE_HOME nor HOME")?;
    environment.resolve_against(cwd);
    Ok(environment)
}

fn read_environment_files(
    value: &str,
    values: &mut BTreeMap<String, String>,
) -> Result<(), String> {
    let mut remaining = value.trim();
    while !remaining.is_empty() {
        let (path, flag) = remaining
            .split_once(" (ignore_errors=")
            .ok_or("Cannot interpret the unit's EnvironmentFiles")?;
        let (ignore, rest) = flag
            .split_once(')')
            .ok_or("Cannot interpret the unit's EnvironmentFiles")?;
        if !Path::new(path).is_absolute()
            || path.contains(['*', '?', '[', '%', '\\', '"', '\''])
            || !matches!(ignore, "yes" | "no")
        {
            return Err("Cannot establish the path of an EnvironmentFile".into());
        }
        remaining = rest.trim_start();
        match std::fs::read_to_string(path) {
            Ok(contents) => {
                for line in contents
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty() && !line.starts_with(['#', ';']))
                {
                    let (name, value) = line
                        .split_once('=')
                        .ok_or("Cannot interpret an EnvironmentFile assignment")?;
                    values.insert(
                        name.trim().into(),
                        environment_file_value(value.trim())?.into(),
                    );
                }
            }
            Err(error) if ignore == "yes" && error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("Cannot read EnvironmentFile {path}: {error}")),
        }
    }
    Ok(())
}

fn environment_file_value(value: &str) -> Result<&str, String> {
    if let Some(quote) = value
        .chars()
        .next()
        .filter(|character| matches!(character, '\'' | '"'))
    {
        let remainder = &value[1..];
        if let Some(contents) = remainder.strip_suffix(quote)
            && !contents.contains(quote)
            && (quote == '\'' || !contents.contains('\\'))
        {
            return Ok(contents);
        }
    } else if !value.contains(['\\', '"', '\'']) {
        return Ok(value);
    }
    Err("Cannot establish the value of an EnvironmentFile assignment".into())
}

fn assignments(text: &str) -> Result<BTreeMap<String, String>, String> {
    words(text)?
        .into_iter()
        .map(|word| {
            word.split_once('=')
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
                .ok_or_else(|| "Cannot interpret a systemd environment assignment".into())
        })
        .collect()
}

fn words(text: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    for character in text.chars() {
        match (quote, character) {
            (_, '\\') => {
                return Err("Cannot establish the value of an escaped systemd setting".into());
            }
            (Some(active), character) if active == character => quote = None,
            (None, '\'' | '"') => quote = Some(character),
            (None, character) if character.is_whitespace() => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            _ => word.push(character),
        }
    }
    if quote.is_some() {
        return Err("Cannot interpret a quoted systemd setting".into());
    }
    if !word.is_empty() {
        words.push(word);
    }
    Ok(words)
}

/// A service cgroup alone is insufficient: detached processes can inherit a
/// terminal's cgroup. Only the unit's main PID establishes gateway ownership.
pub(super) async fn gateway_service(pid: u32) -> Result<Option<GatewayService>, ClientError> {
    #[cfg(target_os = "linux")]
    {
        let cgroup = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).map_err(|error| {
            refused(format!(
                "cannot read /proc/{pid}/cgroup to determine gateway supervision: {error}"
            ))
        })?;
        service_for_cgroup(pid, &cgroup, &Systemd).await
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        Ok(None)
    }
}

#[cfg(any(target_os = "linux", test))]
async fn service_for_cgroup(
    pid: u32,
    cgroup: &str,
    manager: &impl ServiceManager,
) -> Result<Option<GatewayService>, ClientError> {
    let Some(service) = service_from_cgroup(cgroup) else {
        return Ok(None);
    };
    let output = manager
        .output(
            &service,
            &["show", "--property=MainPID", "--value", "--", &service.unit],
        )
        .await
        .map_err(|error| {
            refused(format!(
                "cannot inspect gateway supervisor {} with systemctl: {error}",
                service.unit
            ))
        })?;
    if !output.status.success() {
        return Err(refused(format!(
            "cannot inspect gateway service {}: {}",
            service.unit,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let main_pid = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u32>()
        .map_err(|error| refused(format!("invalid gateway service MainPID: {error}")))?;
    Ok((main_pid == pid).then_some(service))
}

#[cfg(any(target_os = "linux", test))]
fn service_from_cgroup(contents: &str) -> Option<GatewayService> {
    for line in contents.lines() {
        let mut fields = line.splitn(3, ':');
        let hierarchy = fields.next()?;
        let controllers = fields.next()?;
        let path = fields.next()?;
        if hierarchy != "0" && !controllers.split(',').any(|value| value == "name=systemd") {
            continue;
        }
        let components: Vec<_> = path.split('/').filter(|part| !part.is_empty()).collect();
        let unit = components.last()?;
        if !unit.ends_with(".service") || unit.starts_with("user@") {
            continue;
        }
        return Some(GatewayService {
            unit: (*unit).to_owned(),
            user: components
                .iter()
                .any(|part| part.starts_with("user@") && part.ends_with(".service")),
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launch::LaunchRecord;

    #[test]
    fn recognises_user_and_system_services_without_treating_scopes_as_services() {
        let user = service_from_cgroup(
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/swage-gateway.service\n",
        )
        .unwrap();
        assert!(user.user);
        assert_eq!(user.unit, "swage-gateway.service");
        let system = service_from_cgroup("1:name=systemd:/system.slice/swage.service\n").unwrap();
        assert!(!system.user);
        assert_eq!(system.unit, "swage.service");
        assert!(
            service_from_cgroup("0::/user.slice/user@1000.service/app.slice/terminal.scope\n")
                .is_none()
        );
        assert!(service_from_cgroup("0::/user.slice/user@1000.service\n").is_none());
    }

    struct FakeManager {
        success: bool,
        stdout: String,
        environment: String,
        calls: std::cell::RefCell<Vec<Vec<String>>>,
    }

    impl ServiceManager for FakeManager {
        fn output(
            &self,
            _service: &GatewayService,
            args: &[&str],
        ) -> impl Future<Output = std::io::Result<std::process::Output>> {
            #[cfg(unix)]
            use std::os::unix::process::ExitStatusExt;
            #[cfg(windows)]
            use std::os::windows::process::ExitStatusExt;
            self.calls
                .borrow_mut()
                .push(args.iter().map(|arg| (*arg).to_owned()).collect());
            std::future::ready(Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(if self.success { 0 } else { 256 }),
                stdout: if args == ["show-environment"] {
                    &self.environment
                } else {
                    &self.stdout
                }
                .as_bytes()
                .to_vec(),
                stderr: b"service start refused".to_vec(),
            }))
        }
    }

    fn manager(success: bool, main_pid: u32) -> FakeManager {
        FakeManager {
            success,
            stdout: main_pid.to_string(),
            environment: String::new(),
            calls: Default::default(),
        }
    }

    #[tokio::test]
    async fn main_pid_alone_establishes_service_ownership() {
        let cgroup = "0::/system.slice/swage.service\n";
        let manager = manager(true, 42);
        assert!(
            service_for_cgroup(42, cgroup, &manager)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            service_for_cgroup(43, cgroup, &manager)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            manager.calls.borrow()[0],
            [
                "show",
                "--property=MainPID",
                "--value",
                "--",
                "swage.service"
            ]
        );
    }

    fn user_unit(environment: &str) -> FakeManager {
        let mut unit = manager(true, 0);
        unit.stdout = format!(
            "ExecStart={{ path=/bin/swage ; argv[]=/bin/swage --server-mode ; }}\nEnvironment={environment}"
        );
        unit
    }

    #[tokio::test]
    async fn unit_directories_need_no_manager_environment() {
        let service = GatewayService {
            unit: "swage.service".into(),
            user: true,
        };
        let manager =
            user_unit("SWAGE_HOME=/data HOME=/home/operator XDG_RUNTIME_DIR=/run/operator");
        let environment = service.next_environment(&manager).await.unwrap();
        assert_eq!(environment.swage_home(), Path::new("/data"));
        assert_eq!(manager.calls.borrow().len(), 1);
    }

    #[tokio::test]
    async fn only_an_inherited_directory_can_fail_manager_assignment_parsing() {
        let service = GatewayService {
            unit: "swage.service".into(),
            user: true,
        };
        let mut manager = user_unit("SWAGE_HOME=/data");
        manager.environment = r#"OTHER=$'a\nb'
SWAGE_HOME=bad\path
XDG_RUNTIME_DIR="/run/my session""#
            .into();
        let environment = service.next_environment(&manager).await.unwrap();
        assert_eq!(
            environment.runtime_dir(),
            Some(Path::new("/run/my session"))
        );
        assert_eq!(environment.swage_home(), Path::new("/data"));
        manager.environment = r"XDG_RUNTIME_DIR=bad\path".into();
        let error = service.next_environment(&manager).await.unwrap_err();
        assert!(error.contains("XDG_RUNTIME_DIR"));
    }

    #[tokio::test]
    async fn a_service_cannot_restart_on_a_retargeted_root_or_bad_placement() {
        use crate::data_root_hold::DataRootHold;
        use std::os::unix::fs::symlink;

        let service = GatewayService {
            unit: "swage.service".into(),
            user: true,
        };
        let args = RestartArgs {
            force: false,
            port: None,
            host: None,
            foreground: false,
            log_file: None,
        };
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("root");
        let alias = directory.path().join("alias");
        let other = directory.path().join("other");
        let _hold = DataRootHold::acquire(&root).unwrap();
        let manager = user_unit(&format!(
            "SWAGE_HOME={} XDG_RUNTIME_DIR=/run/operator",
            alias.display()
        ));
        symlink(&root, &alias).unwrap();
        let placement = swage_config::ProviderCallPlacement::path(&root);
        std::fs::write(&placement, "[").unwrap();
        let restart = async || {
            service
                .restart_with(&args, std::process::id(), false, &manager)
                .await
                .unwrap_err()
        };
        let error = restart().await.to_string();
        assert!(error.contains(&placement.display().to_string()), "{error}");
        assert!(!error.contains("/proc/self/fd/"));

        std::fs::remove_file(&alias).unwrap();
        symlink(&other, &alias).unwrap();
        let error = restart().await.to_string();
        assert!(error.contains("cannot open the data root"), "{error}");
        assert!(!other.exists());
        std::fs::create_dir(&other).unwrap();
        let error = restart().await.to_string();
        assert!(error.contains("does not hold the data root"), "{error}");
        assert!(
            manager
                .calls
                .borrow()
                .iter()
                .all(|call| call[0] != "restart")
        );
    }

    #[tokio::test]
    async fn an_unreadable_service_environment_never_issues_restart() {
        let service = GatewayService {
            unit: "swage.service".into(),
            user: true,
        };
        let manager = manager(false, 0);
        let args = RestartArgs {
            force: false,
            port: None,
            host: None,
            foreground: false,
            log_file: None,
        };
        let error = service
            .restart_with(&args, 22, false, &manager)
            .await
            .unwrap_err();
        assert!(matches!(error, ClientError::GatewayRestartRefused { .. }));
        let calls = manager.calls.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0][0], "show");
    }

    #[tokio::test]
    async fn a_replacement_with_no_usable_main_pid_is_followed_only_in_its_service() {
        use crate::launch::{Boundary, Phase, ProcessIdentity};

        let service = GatewayService {
            unit: "swage.service".into(),
            user: true,
        };
        let mut entry = Observed {
            running: true,
            record: LaunchRecord {
                process: ProcessIdentity::current().unwrap(),
                root: "/unused".into(),
                began_at: chrono::Utc::now(),
                invocation: Some("replacement".into()),
                boundary: Boundary::Before,
                phase: Phase::Carrying {
                    from: "0.0.2".into(),
                },
            },
        };
        for (success, stdout) in [
            (false, ""),
            (true, ""),
            (true, "MainPID=unreadable"),
            (true, "MainPID=0"),
        ] {
            let mut manager = manager(success, 0);
            manager.stdout = stdout.into();
            assert!(service.owns_replacement(&manager, &entry, || true).await);
            assert!(!service.owns_replacement(&manager, &entry, || false).await);
        }
        let mut manager = manager(true, 0);
        manager.stdout = format!("MainPID={}", entry.record.process.pid + 1);
        assert!(!service.owns_replacement(&manager, &entry, || true).await);
        entry.running = false;
        assert!(!service.owns_replacement(&manager, &entry, || true).await);
        manager.stdout = "MainPID=0\nInvocationID=replacement".into();
        assert!(service.owns_replacement(&manager, &entry, || false).await);
    }

    #[test]
    fn a_user_units_optional_working_directory_can_resolve_relative_paths() {
        assert_eq!(working_directory("!/usr", "/unused", true).unwrap(), "/usr");
        assert!(working_directory("!/dev/null", "/unused", true).is_err());
        assert_eq!(
            working_directory("~", "/home/operator", false).unwrap(),
            "/home/operator"
        );
        assert_eq!(
            working_directory("", "/home/operator", true).unwrap(),
            "/home/operator"
        );
    }

    #[test]
    fn a_unit_environment_accepts_quoted_relative_roots() {
        let values = assignments(
            r#"HOME=/home/operator "SWAGE_HOME=roots/new one" XDG_RUNTIME_DIR=/run/user/1000"#,
        )
        .unwrap();
        let environment = lifecycle_environment(values, "/srv/swage").unwrap();
        assert_eq!(
            environment.swage_home(),
            Path::new("/srv/swage/roots/new one")
        );
        assert_eq!(environment.runtime_dir(), Some(Path::new("/run/user/1000")));
    }

    #[test]
    fn a_dynamic_exec_start_cannot_establish_the_replacement_root() {
        assert!(!gateway_exec_start(
            "{ path=/bin/sh ; argv[]=/bin/sh -c swage --server-mode ; }"
        ));
        assert!(gateway_exec_start(
            "{ path=/usr/bin/swage ; argv[]=/usr/bin/swage --server-mode ; }"
        ));
        assert!(!gateway_exec_start(
            "{ path=/usr/bin/swage ; argv[]=/usr/bin/swage $ARGS ; }"
        ));
    }
}
