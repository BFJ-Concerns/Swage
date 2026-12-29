//! What an agent may use, one named thing at a time.
//!
//! A [`Resource`] is one thing on one machine: a folder, a tool, a login, a
//! setting. Everything about what an agent may use is said of one of these,
//! and nothing keeps a second list of its own: what a run holds, what the
//! person refused, what waits for their yes, what a call names beside it,
//! what a refusal says was missing, and what the audit trail says was
//! decided.
//!
//! It is named in one way for an agent and in the record: the text
//! [`Resource`]'s `Display` writes and `FromStr` reads, such as
//! `folder:/srv/notes`. A person is shown words made from the fields, which
//! the client writes from the wire form.
//!
//! How a run stands towards one is a [`Standing`], worked out by
//! `swage_tool::run_access::RunAccess` and nowhere else.
//!
//! A new kind of thing is:
//!
//! 1. a [`ResourceItem`] variant, with an arm in `Display`, in `FromStr`
//!    and in [`ResourceItem::covers`];
//! 2. the consumer that opens it to a run once it is held, and that asks
//!    `RunAccess` before it does (for a folder, the sandbox policy and the
//!    file tools);
//! 3. its arm in the gateway's `TurnAccess::settle` (`turn/access.rs`),
//!    which until then answers that it cannot be named;
//! 4. an entry among what waits for a yes, where it does by default.

use std::fmt;
use std::path::Path;
use std::str::FromStr;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;

use super::question::LocationAccess;

/// One thing an agent could use, on the machine that has it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, TS, JsonSchema)]
pub struct Resource {
    /// The device that has it, by its registered id. Absent for the machine
    /// the run works on, which is what an agent means when it names none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub machine: Option<String>,
    pub item: ResourceItem,
}

/// The kinds of thing an agent could use.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ResourceItem {
    /// A folder and everything in it, except the private places inside it,
    /// each of which is a folder of its own to ask for.
    Folder {
        path: String,
        access: LocationAccess,
    },
    /// A tool, by the name it is registered under.
    Tool { name: String },
    /// A stored login. It is known by `id`, the id of its entry among the
    /// stored secrets, and shown by the name the person gave it, which another
    /// login may have later. Text that names one has no id until the name is
    /// looked up, and a login with none is one nobody has.
    Login {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional = nullable)]
        id: Option<Uuid>,
    },
    /// Something a person can change in Swage.
    Setting { name: String },
    /// A site, by its host as [`site_host`] writes it. `*.example.org` is
    /// that site and every one beneath it.
    Site { host: String },
    /// A service listening on this machine, by the path of its socket or of
    /// a folder of sockets.
    LocalService { path: String },
    /// Administrator rights.
    Administrator,
    /// One invocation, or all invocations for this destination and login
    /// when both command and script are absent. Only the gateway resolves
    /// these, never a name supplied in a tool's generic needs.
    AdministratorCommand {
        #[serde(flatten)]
        #[ts(flatten)]
        call: Box<AdministratorCommand>,
    },
    /// Running something where Swage's limits do not hold it.
    Unconfined,
}

/// The machine, login and work covered by one administrator answer.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, TS, JsonSchema)]
#[schemars(inline)]
pub struct AdministratorCommand {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub destination: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub login: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub login_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub times_marked: Option<u32>,
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub script: Option<String>,
    /// SHA-384 of the script bytes covered by this answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub digest: Option<String>,
}
impl AdministratorCommand {
    pub fn allows_any_command(&self) -> bool {
        self.command.is_empty() && self.script.is_none()
    }

    /// Mask the parts supplied in the call. The resolved login identity,
    /// marks and script version must still match independently of its arguments.
    pub fn mask_arguments(&mut self, mut mask: impl FnMut(&mut String) -> bool) -> bool {
        let mut changed = false;
        for text in self
            .command
            .iter_mut()
            .chain(&mut self.destination)
            .chain(&mut self.script)
            .chain(&mut self.login)
        {
            changed |= mask(text);
        }
        changed
    }
}

/// How a run stands towards one resource, freest first.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, TS, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Standing {
    /// The run has it.
    Has,
    /// The run has it as soon as it names it, with nobody asked.
    CanTake,
    /// It waits for the person's yes.
    MustAsk,
    /// The run cannot have it, and nobody is asked.
    CannotHave,
}

/// Why a resource that was named is not open, where the standing alone does
/// not say.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RefusedBecause {
    /// The person was asked and said no.
    Declined,
    /// The person was asked and the question ended with no answer.
    Unanswered,
    /// The person has been asked and has not answered yet. The question
    /// waits for them, and the work is told when they answer.
    Waiting,
    /// It waits for a yes and this run has nobody to put the question to.
    NobodyToAsk,
    /// There is no such thing on that machine.
    NotFound,
    /// Nothing opens this kind of thing to a run by its name, or not on the
    /// machine named.
    NotOffered,
}

/// One resource a call lacked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
pub struct LackedResource {
    /// The resource's name, as a call names it.
    pub name: String,
    pub standing: Standing,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub because: Option<RefusedBecause>,
}

/// What a call was refused, in the one form a refusal takes whichever tool
/// ran into it: the whole of a call's error where nothing ran, and the
/// `refused` field of a result where a command ran and was stopped at
/// something.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
pub struct ResourceRefusal {
    /// What the call lacked. Empty where a command was stopped by a limit of
    /// Swage's and its own complaint does not say at what.
    pub lacks: Vec<LackedResource>,
    /// The names of what is open to the run now, of the kinds it lacked.
    pub open: Vec<String>,
    /// The call parameter that names more, where the tool takes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub name_in: Option<String>,
}

impl Resource {
    /// `item` on the machine the run works on.
    pub fn here(item: ResourceItem) -> Self {
        Self {
            machine: None,
            item,
        }
    }

    /// A folder on the machine the run works on.
    pub fn folder(path: impl Into<String>, access: LocationAccess) -> Self {
        Self::here(ResourceItem::Folder {
            path: path.into(),
            access,
        })
    }

    /// The site at `host`, however an address spells it.
    pub fn site(host: &str) -> Self {
        Self::here(ResourceItem::Site {
            host: site_host(host),
        })
    }

    /// What holds agents: how freely each runs, and what waits for the
    /// person's yes.
    pub fn the_limits() -> Self {
        Self::here(ResourceItem::Setting {
            name: Self::LIMITS.to_owned(),
        })
    }

    pub fn is_the_limits(&self) -> bool {
        matches!(&self.item, ResourceItem::Setting { name } if name == Self::LIMITS)
    }

    const LIMITS: &str = "limits";

    /// Listing or refusing administrator rights or a particular login
    /// applies to every command using them. Granting either still needs a
    /// separate yes for the command and destination.
    pub fn lists(&self, asked: &Self) -> bool {
        if self.machine != asked.machine {
            return false;
        }
        match (&self.item, &asked.item) {
            (ResourceItem::Administrator, ResourceItem::AdministratorCommand { .. }) => true,
            (
                ResourceItem::Login { id: Some(id), .. },
                ResourceItem::AdministratorCommand { call },
            ) => Some(*id) == call.login_id,
            _ => self.item.covers(&asked.item),
        }
    }

    /// Whether whoever has `self` has `asked`.
    pub fn covers(&self, asked: &Self) -> bool {
        self.machine == asked.machine && self.item.covers(&asked.item)
    }
}

/// `host` in the one spelling a site is known by, so that a name leads to the
/// same site however an address writes it: in lower case, an international
/// name and an IP address as a browser writes them, and without the dot that
/// may end a full name.
pub fn site_host(host: &str) -> String {
    let host = host.trim().trim_end_matches('.');
    if let Ok(ip) = host.parse::<std::net::Ipv6Addr>() {
        return format!("[{ip}]");
    }
    let (pattern, name) = (host.strip_prefix("*.")).map_or(("", host), |name| ("*.", name));
    let name = url::Host::parse(name).map_or_else(|_| name.to_lowercase(), |name| name.to_string());
    format!("{pattern}{}", name.trim_end_matches('.'))
}

impl ResourceItem {
    /// The stored login this resource uses, including one used only by sudo.
    pub fn login_id(&self) -> Option<Uuid> {
        match self {
            Self::Login { id, .. } => *id,
            Self::AdministratorCommand { call } => call.login_id,
            _ => None,
        }
    }

    /// Whether whoever has `self` has `asked`, both on one machine. For
    /// folders this is the paths and the access alone: what a private place
    /// or a read-only workspace inside one withholds is
    /// `swage_tool::filesystem_authority`'s to say.
    fn covers(&self, asked: &Self) -> bool {
        match (self, asked) {
            (
                Self::Folder { path, access },
                Self::Folder {
                    path: asked,
                    access: asked_access,
                },
            ) => access.includes(*asked_access) && Path::new(asked).starts_with(path),
            (Self::LocalService { path }, Self::LocalService { path: asked }) => {
                Path::new(asked).starts_with(path)
            }
            (Self::Site { host }, Self::Site { host: asked }) => {
                host == asked
                    || host.strip_prefix("*.").is_some_and(|above| {
                        asked
                            .strip_suffix(above)
                            .is_some_and(|below| below.is_empty() || below.ends_with('.'))
                    })
            }
            (Self::Login { id: Some(id), .. }, Self::Login { id: asked, .. }) => {
                Some(id) == asked.as_ref()
            }
            (Self::Login { id: None, .. }, _) => false,
            (
                Self::AdministratorCommand { call: allowed },
                Self::AdministratorCommand { call: need },
            ) => {
                allowed.destination == need.destination
                    && allowed.login_id == need.login_id
                    && allowed.times_marked == need.times_marked
                    && (allowed.allows_any_command()
                        || (allowed.command == need.command
                            && allowed.script == need.script
                            && allowed.digest == need.digest))
            }
            (
                Self::Folder { .. }
                | Self::LocalService { .. }
                | Self::Tool { .. }
                | Self::Login { .. }
                | Self::Setting { .. }
                | Self::Site { .. }
                | Self::Administrator
                | Self::AdministratorCommand { .. }
                | Self::Unconfined,
                _,
            ) => self == asked,
        }
    }
}

/// `kind:which`, after `machine::` where it is another machine's. A folder
/// is named for writing, which includes reading, unless it says
/// `folder.read`.
impl fmt::Display for Resource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(machine) = &self.machine {
            write!(f, "{machine}::")?;
        }
        match &self.item {
            ResourceItem::Folder {
                path,
                access: LocationAccess::Write,
            } => write!(f, "folder:{path}"),
            ResourceItem::Folder {
                path,
                access: LocationAccess::Read,
            } => write!(f, "folder.read:{path}"),
            ResourceItem::Tool { name } => write!(f, "tool:{name}"),
            ResourceItem::Login { name, .. } => write!(f, "login:{name}"),
            ResourceItem::Setting { name } => write!(f, "setting:{name}"),
            ResourceItem::Site { host } => write!(f, "site:{host}"),
            ResourceItem::LocalService { path } => write!(f, "service:{path}"),
            ResourceItem::Administrator => f.write_str("administrator"),
            ResourceItem::AdministratorCommand { call } => {
                let AdministratorCommand {
                    destination,
                    login,
                    command,
                    script,
                    digest,
                    ..
                } = call.as_ref();
                let mut declaration = serde_json::json!({});
                if let Some(host) = destination {
                    declaration["machine"] = host.clone().into();
                }
                if let Some(name) = login {
                    declaration["login"] = format!("login:{name}").into();
                }
                if let Some(path) = script {
                    declaration["script"] = path.clone().into();
                } else if !command.is_empty() {
                    declaration["command"] = serde_json::json!(command);
                }
                if let Some(hash) = digest {
                    declaration["digest"] = hash.clone().into();
                }
                write!(f, "administrator_command:{declaration}")
            }
            ResourceItem::Unconfined => f.write_str("unconfined"),
        }
    }
}

/// Text that names no resource.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "a name is `folder:` or `folder.read:` and a path, `site:` and a host, `service:` and a \
     socket's path, `tool:` and a tool's name, or `unconfined`, and this is none of them: `{0}`"
)]
pub struct UnreadableName(pub String);

impl FromStr for Resource {
    type Err = UnreadableName;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let unreadable = || UnreadableName(text.to_owned());
        // A login name may start with a colon, and an IPv6 address does. The
        // listed local reference takes precedence even when the rest looks
        // like another resource.
        let (machine, name) = match text.split_once("::") {
            Some((machine, name))
                if !machine.is_empty()
                    && !matches!(machine, "login" | "site")
                    && !machine.contains(':') =>
            {
                (Some(machine.to_owned()), name)
            }
            _ => (None, text),
        };
        let item = match name.split_once(':') {
            None if name == "administrator" => ResourceItem::Administrator,
            None if name == "unconfined" => ResourceItem::Unconfined,
            Some((kind, which)) if !which.trim().is_empty() => {
                let which = which.to_owned();
                match kind {
                    "folder" => ResourceItem::Folder {
                        path: which,
                        access: LocationAccess::Write,
                    },
                    "folder.read" => ResourceItem::Folder {
                        path: which,
                        access: LocationAccess::Read,
                    },
                    "tool" => ResourceItem::Tool { name: which },
                    "login" => ResourceItem::Login {
                        name: which,
                        id: None,
                    },
                    "setting" => ResourceItem::Setting { name: which },
                    "site" => ResourceItem::Site {
                        host: site_host(&which),
                    },
                    "service" => ResourceItem::LocalService { path: which },
                    _ => return Err(unreadable()),
                }
            }
            _ => return Err(unreadable()),
        };
        Ok(Self { machine, item })
    }
}

/// One entry of the list of what waits for the person's yes: a thing by its
/// name, or `private` for the private places on the machine together.
///
/// Where this list applies, changing it or how freely agents run waits
/// for permission too. A tool the person wants to be asked about goes in
/// the approval list, which can also say how long a question waits.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum WaitsForYes {
    /// The places Swage keeps apart: its own stored data, and where this
    /// machine keeps private keys and logins.
    PrivatePlaces,
    Resource(Resource),
}

impl WaitsForYes {
    const PRIVATE: &str = "private";

    /// What waits until the person changes it.
    pub fn shipped() -> Vec<Self> {
        vec![
            Self::Resource(Resource::here(ResourceItem::Administrator)),
            Self::Resource(Resource::here(ResourceItem::Unconfined)),
            Self::PrivatePlaces,
        ]
    }
}

impl fmt::Display for WaitsForYes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PrivatePlaces => f.write_str(Self::PRIVATE),
            Self::Resource(resource) => resource.fmt(f),
        }
    }
}

/// Text that is no entry of the list.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UnreadableWaitsForYes {
    #[error("{0}. `private` stands for the private places together")]
    Name(#[from] UnreadableName),
    #[error("`{0}` is a tool: a tool that waits for approval goes in `require_approval`")]
    Tool(String),
    #[error(
        "`{0}` is a login: whether it waits for a yes is kept with the login, in Settings under \
         Logins"
    )]
    Login(String),
    #[error(
        "Use a host name such as example.org or *.example.org without a scheme, port or path. \
         The rule covers every port on that host. Received `{0}`."
    )]
    Site(String),
    #[error(
        "`{0}` cannot be made to wait for a yes: the list holds `administrator`, `unconfined`, \
         `private`, and a folder, site or service of this machine as `folder:<absolute path>`, \
         `site:<host>` or `service:<absolute path of its socket>`"
    )]
    NotHeld(String),
}

impl FromStr for WaitsForYes {
    type Err = UnreadableWaitsForYes;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text == Self::PRIVATE {
            return Ok(Self::PrivatePlaces);
        }
        let resource: Resource = text.parse()?;
        match (&resource.machine, &resource.item) {
            (_, ResourceItem::Tool { .. }) => Err(UnreadableWaitsForYes::Tool(text.to_owned())),
            // By a name, another login stored under it later would take the
            // mark over.
            (_, ResourceItem::Login { .. }) => Err(UnreadableWaitsForYes::Login(text.to_owned())),
            (None, ResourceItem::Administrator | ResourceItem::Unconfined) => {
                Ok(Self::Resource(resource))
            }
            // Each of these is closed to an agent that has it already, for
            // reading and writing alike. The whole machine is no one folder.
            (
                None,
                ResourceItem::Folder {
                    path,
                    access: LocationAccess::Write,
                }
                | ResourceItem::LocalService { path },
            ) if path.starts_with("~/")
                || (path.starts_with('/') && !path.trim_matches('/').is_empty()) =>
            {
                Ok(Self::Resource(resource))
            }
            (None, ResourceItem::Site { host }) => {
                let (prefix, name) = host
                    .strip_prefix("*.")
                    .map_or(("", host.as_str()), |name| ("*.", name));
                let parsed = url::Host::parse(name)
                    .map_err(|_| UnreadableWaitsForYes::Site(text.to_owned()))?;
                if parsed.to_string().contains('*')
                    || (!prefix.is_empty() && !matches!(parsed, url::Host::Domain(_)))
                {
                    return Err(UnreadableWaitsForYes::Site(text.to_owned()));
                }
                Ok(Self::Resource(resource))
            }
            // An entry would say that something asks about these, and nothing
            // does.
            _ => Err(UnreadableWaitsForYes::NotHeld(text.to_owned())),
        }
    }
}

impl Serialize for WaitsForYes {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for WaitsForYes {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_waits_for_a_yes_is_named_as_things_are_and_a_tool_is_sent_elsewhere() {
        let listed = ["administrator", "unconfined", "private"];
        assert_eq!(
            WaitsForYes::shipped()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            listed
        );
        let named = [
            "folder:/srv/notes",
            "site:example.org",
            "service:/run/docker.sock",
        ];
        for name in listed.into_iter().chain(named) {
            let read: WaitsForYes = serde_json::from_value(name.into()).unwrap();
            assert_eq!(serde_json::to_value(read).unwrap(), name);
        }
        let tool = "tool:web_fetch".parse::<WaitsForYes>().unwrap_err();
        assert!(tool.to_string().contains("require_approval"), "{tool}");
        let login = "login:Bank".parse::<WaitsForYes>().unwrap_err();
        assert!(login.to_string().contains("under Logins"), "{login}");
        for name in [
            "notes",
            "folder:/",
            "folder:notes",
            "folder.read:/srv/notes",
            "setting:voice",
            "site:https://example.org/",
            "service:docker.sock",
            "desktop::administrator",
            "desktop::folder:/srv/notes",
        ] {
            assert!(name.parse::<WaitsForYes>().is_err(), "{name}");
        }
    }

    #[test]
    fn a_listed_site_matches_the_host_as_an_address_gives_it() {
        for (entry, host) in [
            ("site:BÜCHER.example", "site:xn--bcher-kva.example"),
            ("site:*.bücher.example", "site:*.xn--bcher-kva.example"),
            ("site:[0:0:0:0:0:0:0:1]", "site:[::1]"),
            ("site:::1", "site:[::1]"),
            ("site:Bank.example.", "site:bank.example"),
            ("site:*.bank.example.", "site:*.bank.example"),
        ] {
            let listed: WaitsForYes = serde_json::from_value(entry.into()).unwrap();
            assert_eq!(listed.to_string(), host);
        }
        for (site, host) in [
            ("bank.example.org", "bank.example.org."),
            ("bank.example.org", "BANK.example.org"),
            ("127.0.0.1", "0x7f.1"),
            ("[::1]", "::1"),
        ] {
            assert_eq!(Resource::site(host).to_string(), format!("site:{site}"));
        }
    }

    #[test]
    fn a_site_with_a_port_or_path_cannot_be_listed() {
        for entry in [
            "site:bank.example:443",
            "site:[::1]:8080",
            "site:bank.example/path",
            "site:x*.example",
        ] {
            let error = entry.parse::<WaitsForYes>().unwrap_err();
            assert!(error.to_string().contains("port"), "{error}");
        }
    }

    fn named(name: &str) -> Resource {
        name.parse().unwrap()
    }

    #[test]
    fn a_name_reads_back_as_the_resource_it_was_written_from() {
        for name in [
            "folder:/srv/notes",
            "folder.read:/srv/notes",
            "folder:/srv/odd::name",
            "desktop::folder:/srv/notes",
            "tool:page_act",
            "login:Example mail",
            "setting:voice",
            "site:example.org",
            "service:/run/docker.sock",
            "administrator",
            "desktop::administrator",
            "unconfined",
        ] {
            assert_eq!(named(name).to_string(), name);
        }
        for text in [
            "",
            "/srv/notes",
            "folder:",
            "file:/srv/notes",
            "administrator:x",
        ] {
            assert!(text.parse::<Resource>().is_err(), "{text}");
        }
    }

    #[test]
    fn a_leading_colon_belongs_to_the_login_name() {
        for name in [":mail", ":login:mail", "::mail"] {
            let login = Resource::here(ResourceItem::Login {
                name: name.into(),
                id: None,
            });
            assert_eq!(named(&login.to_string()), login);
        }
        assert_eq!(
            named("desktop::login::mail").machine.as_deref(),
            Some("desktop")
        );
    }

    #[test]
    fn having_one_thing_is_having_what_lies_inside_it_and_nothing_else() {
        let notes = named("folder:/srv/notes");
        assert!(notes.covers(&named("folder.read:/srv/notes/in")));
        assert!(!notes.covers(&named("folder:/srv/notesbook")));
        assert!(!named("folder.read:/srv/notes").covers(&notes));
        assert!(!notes.covers(&named("desktop::folder:/srv/notes")));
        assert!(!notes.covers(&named("service:/srv/notes")));
        assert!(named("service:/run/app").covers(&named("service:/run/app/a.sock")));
        assert!(!named("administrator").covers(&named("unconfined")));
        let sites = named("site:*.example.org");
        for (site, covered) in [
            ("site:example.org", true),
            ("site:mail.example.org", true),
            ("site:badexample.org", false),
        ] {
            assert_eq!(sites.covers(&named(site)), covered, "{site}");
        }
    }

    #[test]
    fn a_login_is_the_one_with_its_id_whatever_either_is_called() {
        let login = |name: &str, id| {
            Resource::here(ResourceItem::Login {
                name: name.into(),
                id,
            })
        };
        let (one, other) = (Some(Uuid::new_v4()), Some(Uuid::new_v4()));
        assert!(login("mail", one).covers(&login("post", one)));
        assert!(!login("mail", one).covers(&login("mail", other)));
        assert!(!login("mail", one).covers(&login("mail", None)));
        assert!(!login("mail", None).covers(&login("mail", one)));
        assert!(!login("mail", None).covers(&login("mail", None)));
    }
}
