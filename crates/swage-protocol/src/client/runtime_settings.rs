//! Runtime sections shared by the configuration cascade and Settings.
//! A section saves through general Settings unless it declares
//! `via scoped_security` after its panel. Scoped sections appear in the
//! control schema and retain the scope and clear semantics of the Security API.
//! A table shared by the two routes has one file and response member.
//! Its `scoped_security { ... }` fields belong to Security. A
//! `flatten { member: Group => GroupUpdate }` block exposes a group's fields
//! in the same table and delegates saves to its general update type. Finish
//! either declaration with `update Name / PartialName`. Shared section rules
//! can refer to the fields present in the general update.

#[cfg(test)]
mod example;
mod save;
use save::{GeneralSettingsSave, declare_section};

use super::settings_section::SettingsSection;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

macro_rules! runtime_settings {
    ($(
        $(#[$attr:meta])*
        section $table:ident in $panel:literal $(via $route:ident)? as $section:ident / $partial:ident $fields:tt
        $(flatten $group:tt)*
        $(problems($value:ident) $rules:block)?
        $(scoped_security $scoped:tt)? $(update $update:ident / $partial_update:ident)?
    )+) => {
        $(
            declare_section! {
                $(#[$attr])*
                #[schemars(extend(
                    "x-settings-panel" = $panel,
                    "x-settings-save-route" = runtime_settings!(@route $($route)?)
                ))]
                section $table $(via $route)? as $section / $partial $fields
                $(flatten $group)*
                $(problems($value) $rules)?
                $(scoped_security $scoped)? $(update $update / $partial_update)?
            }
        )+

        // Flattened into both the running configuration and the Settings response.
        #[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
        pub struct RuntimeSettings {
            $(pub $table: $section,)+
        }

        /// The declared tables supplied by one configuration file.
        #[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
        pub struct PartialRuntimeSettings {
            $(pub $table: Option<$partial>,)+
        }

        impl From<RuntimeSettings> for PartialRuntimeSettings {
            fn from(settings: RuntimeSettings) -> Self {
                Self { $($table: Some(settings.$table.into()),)+ }
            }
        }

        impl PartialRuntimeSettings {
            pub fn overlay(self, child: Self) -> Self {
                Self {
                    $($table: match (self.$table, child.$table) {
                        (Some(base), Some(child)) => Some(base.overlay(child)),
                        (base, child) => child.or(base),
                    },)+
                }
            }

            pub fn resolve(self) -> RuntimeSettings {
                RuntimeSettings { $($table: self.$table.unwrap_or_default().resolve(),)+ }
            }
        }

        /// Supply the declared section types to the configuration file walker.
        #[macro_export]
        macro_rules! with_runtime_settings_sections {
            ($visit:ident) => {
                $visit!($($crate::client::runtime_settings::$section),+)
            };
        }

        runtime_settings!(@admit [] $(($table $section $($route)? $(update $update)?))+);
    };

    (@route) => { "general" };
    (@route scoped_security) => { "scoped_security" };

    // Only general sections become members of the closed save request.
    (@admit [$($general:tt)*] ($table:ident $section:ident scoped_security) $($rest:tt)*) => {
        runtime_settings!(@admit [$($general)*] $($rest)*);
    };
    (@admit [$($general:tt)*] ($table:ident $section:ident update $update:ident) $($rest:tt)*) => {
        runtime_settings!(@admit [$($general)* ($table $section $update)] $($rest)*);
    };
    (@admit [$($general:tt)*] ($table:ident $section:ident) $($rest:tt)*) => {
        runtime_settings!(@admit [$($general)* ($table $section $section)] $($rest)*);
    };
    (@admit [$(($table:ident $section:ident $accepted:ident))*]) => {
        // Flattened into the install-wide save envelope.
        #[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, TS)]
        #[serde(deny_unknown_fields)]
        #[ts(optional_fields = nullable)]
        pub struct RuntimeSettingsUpdate {
            $(
                #[schemars(default)]
                pub $table: Option<$accepted>,
            )*
        }

        impl RuntimeSettingsUpdate {
            pub fn problems(&self) -> Vec<String> {
                let mut problems = Vec::new();
                $(if let Some(section) = &self.$table {
                    problems.extend(section.problems().into_iter().map(|problem|
                        format!("{}.{}: {}", stringify!($table), problem.field, problem.message)));
                })*
                problems
            }

            pub fn write_to(&self, file: &mut PartialRuntimeSettings) {
                $(if let Some(value) = &self.$table {
                    let layer = file.$table.get_or_insert_with(Default::default);
                    GeneralSettingsSave::<$section>::write_to(value.clone(), layer);
                })*
            }

            pub fn apply(self, running: &mut RuntimeSettings) {
                $(if let Some(value) = self.$table {
                    value.apply(&mut running.$table);
                })*
            }
        }
    };
}

/// The longest idle wait before a memory curation pass, in minutes: a week.
pub const MAX_CURATOR_IDLE_MINUTES: u64 = 10_080;

runtime_settings! {
    /// Memory curation for attended conversations.
    section memory in "automation" as MemoryConfig / PartialMemoryConfig {
        /// Minutes a conversation you are in must have been idle before the curator reads what was said into your memory.
        #[ts(type = "number")]
        curator_idle_minutes: u64 = 10 => {
            label: "Memory curation",
            levels: [Global],
            range: (1, MAX_CURATOR_IDLE_MINUTES),
            input_label: "Curate memory after idle minutes",
            quantity: "Memory curation idle minutes",
        },
    }
}

#[cfg(test)]
mod tests {
    use super::super::settings::SaveSettingsRequest;
    use serde_json::json;

    #[test]
    fn collecting_runtime_sections_keeps_the_save_envelope_closed() {
        let mut body = json!({
            "providers": {}, "default_provider": "", "models": {}, "default_model": "",
            "memory": { "curator_idle_minutes": 15 }
        });
        let request: SaveSettingsRequest = serde_json::from_value(body.clone()).unwrap();
        assert_eq!(request.runtime.memory.unwrap().curator_idle_minutes, 15);
        body["sandbox"] = json!({});
        assert!(serde_json::from_value::<SaveSettingsRequest>(body).is_err());
    }
}
