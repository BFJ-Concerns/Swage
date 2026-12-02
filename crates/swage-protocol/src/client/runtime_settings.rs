//! Runtime sections shared by the configuration cascade and Settings.
//! A section saves through general Settings unless it declares
//! `via scoped_security` after its panel. Scoped sections appear in the
//! control schema and retain the scope and clear semantics of the Security API.

use super::settings_section::{SettingsProblem, SettingsSection};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

macro_rules! runtime_settings {
    ($(
        $(#[$attr:meta])*
        section $table:ident in $panel:literal $(via $route:ident)? as $section:ident / $partial:ident $fields:tt
        $(problems($value:ident) $rules:block)?
    )+) => {
        $(
            crate::settings_section! {
                $(#[$attr])*
                #[schemars(extend(
                    "x-settings-panel" = $panel,
                    "x-settings-save-route" = runtime_settings!(@route $($route)?)
                ))]
                section (stringify!($table)) as $section / $partial $fields
                $(problems($value) $rules)?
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

        runtime_settings!(@admit [] $(($table $section $($route)?))+);
    };
    (@route) => { "general" };
    (@route scoped_security) => { "scoped_security" };

    // Only general sections become members of the closed save request.
    (@admit [$($general:tt)*] ($table:ident $section:ident scoped_security) $($rest:tt)*) => {
        runtime_settings!(@admit [$($general)*] $($rest)*);
    };
    (@admit [$($general:tt)*] ($table:ident $section:ident) $($rest:tt)*) => {
        runtime_settings!(@admit [$($general)* ($table $section)] $($rest)*);
    };
    (@admit [$(($table:ident $section:ident))*]) => {
        // Flattened into the install-wide save envelope.
        #[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, TS)]
        #[serde(deny_unknown_fields)]
        #[ts(optional_fields = nullable)]
        pub struct RuntimeSettingsUpdate {
            $(
                #[schemars(default)]
                pub $table: Option<$section>,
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
                    file.$table = Some(value.clone().into());
                })*
            }

            pub fn apply(self, running: &mut RuntimeSettings) {
                $(if let Some(value) = self.$table {
                    running.$table = value;
                })*
            }
        }
    };
}

/// The longest idle wait before a memory curation pass, in minutes: a week.
pub const MAX_CURATOR_IDLE_MINUTES: u64 = 10_080;

/// The longest archive delay a session list may be set to, in days.
pub const MAX_ARCHIVE_AFTER_DAYS: u64 = 3650;

/// A URI scheme as an image reference names it, without its colon: a letter,
/// then letters, digits, `+`, `-` or `.`. The browser checks each entry
/// against this pattern; [`is_uri_scheme`] is the same rule for the gateway.
pub const ACCEPTED_SCHEME_PATTERN: &str = "^[A-Za-z][A-Za-z0-9+.-]*$";

/// Whether `scheme` matches [`ACCEPTED_SCHEME_PATTERN`].
pub fn is_uri_scheme(scheme: &str) -> bool {
    let mut bytes = scheme.bytes();
    bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic())
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'))
}

runtime_settings! {
    /// The judging model: who answers for a request a session's grants do
    /// not cover — alone in an unattended turn, and first in an attended one,
    /// where the person takes the cases it is not sure of.
    section judge in "automation" as JudgeConfig / PartialJudgeConfig {
        /// The model that answers for a request an unattended session's grants do not cover — a file outside its granted locations — allowing or refusing it with a reason. Name a model from the catalogue; leave empty for no judge, and such requests are refused.
        model: String = String::new() => {
            label: "Judge model",
            levels: [Global],
            input_label: "Judge model",
        },
    }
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

    /// Admission policy for image references submitted with a turn.
    section attachments in "automation" as AttachmentsConfig / PartialAttachmentsConfig {
        /// Allowed URI schemes, one per line without a colon. Defaults: https and data. Saved changes apply to new turns; provider restrictions still apply.
        #[schemars(length(min = 1), inner(regex(pattern = ACCEPTED_SCHEME_PATTERN)))]
        accepted_schemes: Vec<String> = vec!["https".into(), "data".into()] => {
            label: "Image reference schemes",
            levels: [Global, Topic, Agent],
            input_label: "Accepted image reference schemes",
            item_rule: "a letter followed by letters, digits, +, - or . (without a colon)",
        },
    }
    problems(section) {
        let mut problems = Vec::new();
        if section.accepted_schemes.is_empty() {
            problems.push(SettingsProblem {
                field: "accepted_schemes".into(),
                message: "at least one image reference scheme is required".into(),
            });
        }
        for scheme in &section.accepted_schemes {
            if !is_uri_scheme(scheme) {
                problems.push(SettingsProblem {
                    field: "accepted_schemes".into(),
                    message: format!("invalid URI scheme `{scheme}`: use a letter followed by letters, digits, +, - or . (without a colon)"),
                });
            }
        }
        problems
    }

    /// Model routes for voice, served by the default provider's endpoint. An
    /// unset id leaves that capability unavailable; voice never falls back to
    /// the default chat model.
    section voice in "voice" as VoiceConfig / PartialVoiceConfig {
        /// Model id sent with speech-to-text requests, such as whisper-1.
        transcription_model: Option<String> = None => {
            label: "Transcription model",
            levels: [Global],
            input_label: "Transcription model",
        },
        /// Model id sent with text-to-speech requests, such as tts-1.
        speech_model: Option<String> = None => {
            label: "Speech model",
            levels: [Global],
            input_label: "Speech model",
        },
    }
    problems(section) {
        [("transcription_model", &section.transcription_model), ("speech_model", &section.speech_model)]
            .into_iter()
            .filter(|(_, model)| model.as_deref().is_some_and(|model| model.trim().is_empty()))
            .map(|(field, _)| SettingsProblem {
                field: field.into(),
                message: "a model id must not be blank; leave it unset to turn the capability off".into(),
            })
            .collect()
    }

    /// Live observability delivery. It has no Settings control; the file
    /// sets it and a general save carries it unchanged.
    section observability in "none" as ObservabilityConfig / PartialObservabilityConfig {
        /// Every connection receives every observability channel without subscribing.
        force_on: bool = false => {
            label: "Observability for every connection",
            levels: [Global],
        },
    }

    /// Session list housekeeping and delegation bounds.
    section sessions in "automation" as SessionsConfig / PartialSessionsConfig {
        /// Maximum child levels in a delegation chain, including cycles. Changes apply to new chains.
        #[ts(type = "number")]
        max_delegation_depth: u64 = 4 => {
            label: "Delegation depth",
            levels: [Global, Topic, Agent],
            at_least: 1,
            input_label: "Maximum delegation depth",
        },
        /// Days without a user or assistant message before a session leaves the recent list. Only a session with a turn executing stays; the next turn on an archived session brings it back, and nothing is cancelled.
        #[ts(type = "number")]
        archive_after_days: u64 = 7 => {
            label: "Session archiving",
            levels: [Global],
            range: (1, MAX_ARCHIVE_AFTER_DAYS),
            input_label: "Archive sessions after days",
            quantity: "Archive delay",
            unit: "days",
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
