//! A runtime settings section declared once.
//!
//! The section type crosses the wire and serves as the resolved configuration.
//! Its partial overlays individual fields. Field rules feed file and save
//! validation and the JSON Schema consumed by Settings.

use std::fmt;

/// Which level of the hierarchy a value or instruction came from.
///
/// Used by instruction assembly to attribute sections to their source level.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum HierarchyLevel {
    Global,
    Topic,
    Agent,
}

impl std::fmt::Display for HierarchyLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            Self::Global => "Global",
            Self::Topic => "Topic",
            Self::Agent => "Agent",
        };
        write!(f, "{name}")
    }
}

/// The TOML kind a declared field holds, checked by the config file walker
/// before the typed deserialisation runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsFieldKind {
    Integer,
    Boolean,
    String,
    Float,
    Array,
    Table,
}

impl SettingsFieldKind {
    /// The name the walker reports in a type problem.
    pub fn name(self) -> &'static str {
        match self {
            Self::Integer => "integer",
            Self::Boolean => "boolean",
            Self::String => "string",
            Self::Float => "float",
            Self::Array => "array",
            Self::Table => "table",
        }
    }
}

mod choice;
pub(crate) use choice::settings_choice;

#[cfg(test)]
mod example;
mod field;
pub use field::{SettingsField, SettingsScalar, choice_values, overlay_field, present_field};

/// One declared field, as the config file walker reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingsFieldSchema {
    pub name: &'static str,
    pub kind: SettingsFieldKind,
    /// File hierarchy levels where an explicit value takes effect.
    pub levels: &'static [HierarchyLevel],
}

/// A declared section's table name and fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingsSectionSchema {
    pub name: &'static str,
    pub fields: &'static [SettingsFieldSchema],
    /// Sections whose fields belong to this same table.
    pub flattened: &'static [SettingsSectionSchema],
}

impl SettingsSectionSchema {
    pub fn field(&self, name: &str) -> Option<&SettingsFieldSchema> {
        self.fields
            .iter()
            .find(|field| field.name == name)
            .or_else(|| self.flattened.iter().find_map(|group| group.field(name)))
    }
}

/// A value a declared section refuses, named by the field that carries it so
/// the file loader can point at `section.field`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsProblem {
    pub field: String,
    pub message: String,
}

impl SettingsProblem {
    pub fn under(mut self, parent: &str) -> Self {
        self.field = format!("{parent}.{}", self.field);
        self
    }
}

impl fmt::Display for SettingsProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// What every declared section provides: its schema, its partial, and the
/// semantic check its values must pass wherever they arrive — the config
/// file, the settings API, a programmatic overlay.
pub trait SettingsSection: Sized + Default {
    /// The file-layer mirror: every field optional, overlaid child-wins
    /// across the config hierarchy and resolved against the defaults.
    type Partial: Default;

    const SCHEMA: SettingsSectionSchema;

    /// Resolve a partial to a complete section, defaults filling the gaps.
    fn resolve_partial(partial: Self::Partial) -> Self;

    /// The values this section refuses. Empty means acceptable.
    fn problems(&self) -> Vec<SettingsProblem>;
}

/// Declare a runtime settings section once.
///
/// Editable sections use this declaration inside the collection in
/// [`runtime_settings`](crate::client::runtime_settings). A labelled field
/// names the levels that can set it. Its optional inclusive range, or a lower
/// bound alone (`at_least`), drives the schema and the value check. A string
/// can instead name its accepted choices. A field whose values name things
/// the installation keeps a list of says which list (`offers`, a
/// [`SettingsCatalogue`](crate::client::settings_choices::SettingsCatalogue)):
/// a page then offers what that list holds and still takes any other value,
/// since the list limits nothing.
/// Section rules handle semantics specific to the section.
///
/// Field attributes are applied to the section struct only (the partial
/// derives no projection, so a `#[ts(...)]` attribute has nothing to say
/// there). Field types are those `SettingsField` is implemented for.
/// A trailing `flatten { member: Section }` keeps the declared section as a
/// Rust member while exposing its individual fields in this table.
#[macro_export]
macro_rules! settings_section {
    (
        $(#[$attr:meta])*
        section $table:tt as $name:ident / $partial:ident {
            $(
                $(#[$fattr:meta])*
                $field:ident : $ty:ty = $default:expr
                $(=> { label: $label:literal, levels: [$($level:ident),+]
                        $(, range: ($min:expr, $max:expr))?
                        $(, at_least: $floor:expr)?
                        $(, choices: $choices:expr)?
                        $(, offers: $offers:ident)?
                        $(, input_label: $input:literal)?
                        $(, quantity: $quantity:literal)?
                        $(, unit: $unit:literal)?
                        $(, item_rule: $item_rule:literal)? $(,)? })?
            ),+ $(,)?
        }
        $(flatten { $group:ident: $group_ty:ty })*
        $(problems($this:ident) $problems:block)?
    ) => {
        #[derive(
            Debug, Clone, PartialEq, ::serde::Serialize, ::serde::Deserialize,
            ::schemars::JsonSchema, ::ts_rs::TS,
        )]
        $(#[$attr])*
        #[serde(deny_unknown_fields)]
        #[ts(optional_fields = nullable)]
        pub struct $name {
            $(
                $(#[$fattr])*
                $(#[schemars(title = $label, extend(
                    "default" = ($name::default().$field),
                    "x-settings-levels" = [$(stringify!($level)),+]
                    $(, "x-input-label" = $input)?
                    $(, "x-quantity" = $quantity)?
                    $(, "x-unit" = $unit)?
                    $(, "x-item-rule" = $item_rule)?
                    $(, "x-settings-offers" = $crate::client::settings_choices::SettingsCatalogue::$offers)?
                ))]
                $(#[schemars(range(min = $min, max = $max))])?
                $(#[schemars(range(min = $floor))])?
                $(#[schemars(extend("enum" = $crate::client::settings_section::choice_values::<$ty>(&$choices)))])?)?
                pub $field: $ty,
            )+
            $(
                #[serde(flatten)]
                pub $group: $group_ty,
            )*
        }

        impl Default for $name {
            fn default() -> Self {
                Self {
                    $($field: $default,)+
                    $($group: Default::default(),)*
                }
            }
        }

        #[doc = concat!("The file-layer mirror of [`", stringify!($name), "`]: every field optional.")]
        #[derive(Debug, Clone, Default, PartialEq, ::serde::Serialize, ::serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        pub struct $partial {
            $(
                #[serde(
                    default, skip_serializing_if = "Option::is_none",
                    deserialize_with = "swage_protocol::client::settings_section::present_field")]
                pub $field: Option<<$ty as $crate::client::settings_section::SettingsField>::Layer>,
            )+
            $(
                #[serde(flatten)]
                pub $group: <$group_ty as $crate::client::settings_section::SettingsField>::Layer,
            )*
        }

        impl From<$name> for $partial {
            fn from(section: $name) -> Self {
                Self {
                    $($field: Some(<$ty as $crate::client::settings_section::SettingsField>::into_layer(section.$field)),)+
                    $($group: section.$group.into(),)*
                }
            }
        }

        impl $partial {
            /// Apply the child layer using each field type’s overlay semantics.
            pub fn overlay(self, overlay: Self) -> Self {
                Self {
                    $($field: $crate::client::settings_section::overlay_field::<$ty>(self.$field, overlay.$field),)+
                    $($group: self.$group.overlay(overlay.$group),)*
                }
            }

            /// The complete section, defaults filling what no layer set.
            pub fn resolve(self) -> $name {
                self.resolve_over($name::default())
            }

            /// Write the change from `before` to `after` into this layer:
            /// each field the two hold differently, by its type's own
            /// rule, and nothing of a field they hold alike.
            pub fn write_changes(&mut self, before: &$name, after: &$name) {
                $(if before.$field != after.$field {
                    <$ty as $crate::client::settings_section::SettingsField>::write_change(
                        &mut self.$field, &before.$field, &after.$field,
                        stringify!($field), || $default);
                })+
                $(self.$group.write_changes(&before.$group, &after.$group);)*
            }

            fn resolve_over(self, base: $name) -> $name {
                $name {
                    $($field: match self.$field {
                        Some(layer) => <$ty as $crate::client::settings_section::SettingsField>::resolve(layer, base.$field),
                        None => base.$field,
                    },)+
                    $($group: <$group_ty as $crate::client::settings_section::SettingsField>::resolve(
                        self.$group, base.$group),)*
                }
            }
        }

        impl $crate::client::settings_section::SettingsField for $name {
            type Layer = $partial;
            const KIND: $crate::client::settings_section::SettingsFieldKind =
                $crate::client::settings_section::SettingsFieldKind::Table;

            fn into_layer(self) -> Self::Layer { self.into() }
            fn merge(base: Self::Layer, child: Self::Layer) -> Self::Layer { base.overlay(child) }
            fn resolve(layer: Self::Layer, base: Self) -> Self { layer.resolve_over(base) }
            fn write_change(file: &mut Option<Self::Layer>, before: &Self, after: &Self, _: &str, _: impl FnOnce() -> Self) {
                file.get_or_insert_with(Default::default).write_changes(before, after);
            }

            fn child_problems(&self) -> Vec<$crate::client::settings_section::SettingsProblem> {
                <Self as $crate::client::settings_section::SettingsSection>::problems(self)
            }
        }

        impl $crate::client::settings_section::SettingsSection for $name {
            type Partial = $partial;

            const SCHEMA: $crate::client::settings_section::SettingsSectionSchema =
                $crate::client::settings_section::SettingsSectionSchema {
                    name: $table,
                    fields: &[
                        $(
                            $crate::client::settings_section::SettingsFieldSchema {
                                name: stringify!($field),
                                kind: <$ty as $crate::client::settings_section::SettingsField>::KIND,
                                levels: $crate::settings_section!(@levels $($($level),+)?),
                            },
                        )+
                    ],
                    flattened: &[$(<$group_ty as $crate::client::settings_section::SettingsSection>::SCHEMA,)*],
                };

            fn resolve_partial(partial: Self::Partial) -> Self {
                partial.resolve()
            }

            fn problems(&self) -> Vec<$crate::client::settings_section::SettingsProblem> {
                #[allow(unused_mut)]
                let mut problems = Vec::new();
                $(
                    let $this = self;
                    problems.append(&mut $problems);
                )?
                $(
                    problems.extend(<$ty as $crate::client::settings_section::SettingsField>::child_problems(&self.$field)
                        .into_iter().map(|p| p.under(stringify!($field))));
                    $crate::settings_section!(@check problems, self.$field, $field;
                        $($(range($min, $max))? $(at_least($floor))? $(choices($choices))?)?
                    );
                )+
                $(problems.extend(
                    <$group_ty as $crate::client::settings_section::SettingsSection>::problems(&self.$group)
                );)*
                problems
            }
        }
    };
    (@check $problems:ident, $value:expr, $field:ident;) => {};
    (@check $problems:ident, $value:expr, $field:ident; range($min:expr, $max:expr)) => {
        if let Some(value) = $crate::client::settings_section::SettingsScalar::present(&$value)
            && !($min..=$max).contains(value) {
            $problems.push($crate::client::settings_section::SettingsProblem {
                field: stringify!($field).into(),
                message: format!("must be between {} and {}, got {}", $min, $max, value),
            });
        }
    };
    (@check $problems:ident, $value:expr, $field:ident; at_least($floor:expr)) => {
        if let Some(value) = $crate::client::settings_section::SettingsScalar::present(&$value)
            && *value < $floor {
            $problems.push($crate::client::settings_section::SettingsProblem {
                field: stringify!($field).into(),
                message: format!("must be at least {}, got {}", $floor, value),
            });
        }
    };
    (@check $problems:ident, $value:expr, $field:ident; choices($choices:expr)) => {
        if let Some(value) = $crate::client::settings_section::SettingsScalar::present(&$value)
            && !$choices.contains(&value.as_str()) {
            $problems.push($crate::client::settings_section::SettingsProblem {
                field: stringify!($field).into(),
                message: format!("must be one of {}, got {}", $choices.join(", "), value),
            });
        }
    };
    (@levels) => {
        $crate::settings_section!(@levels Global, Topic, Agent)
    };
    (@levels $($level:ident),+) => {
        &[$($crate::client::settings_section::HierarchyLevel::$level),+]
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    settings_section! {
        /// A section for the tests alone.
        section "probe" as ProbeConfig / PartialProbeConfig {
            /// How many.
            #[ts(type = "number")]
            count: u64 = 3,
            /// Whether.
            enabled: bool = true,
            /// A name.
            label: String = String::from("probe") => {
                label: "Name", levels: [Global, Topic], choices: ["probe", "x"]
            },
        }
        problems(section) {
            let mut problems = Vec::new();
            if section.count == 0 {
                problems.push(SettingsProblem {
                    field: "count".into(),
                    message: "probe.count must be positive".into(),
                });
            }
            problems
        }
    }

    #[test]
    fn a_declaration_yields_its_schema_defaults_and_partial() {
        assert_eq!(ProbeConfig::SCHEMA.name, "probe");
        assert_eq!(
            ProbeConfig::SCHEMA
                .fields
                .iter()
                .map(|field| (field.name, field.kind))
                .collect::<Vec<_>>(),
            vec![
                ("count", SettingsFieldKind::Integer),
                ("enabled", SettingsFieldKind::Boolean),
                ("label", SettingsFieldKind::String),
            ]
        );
        let defaults = ProbeConfig::default();
        assert_eq!(
            (defaults.count, defaults.enabled, defaults.label.as_str()),
            (3, true, "probe")
        );
        assert_eq!(PartialProbeConfig::default().resolve(), defaults);
    }

    #[test]
    fn the_partial_overlays_child_wins_and_resolves_against_defaults() {
        let base = PartialProbeConfig {
            count: Some(5),
            enabled: Some(false),
            label: None,
        };
        let overlay = PartialProbeConfig {
            count: Some(9),
            enabled: None,
            label: None,
        };
        let merged = base.overlay(overlay);
        assert_eq!(merged.count, Some(9), "the overlay's value wins");
        assert_eq!(
            merged.enabled,
            Some(false),
            "the base survives where the overlay is silent"
        );
        let resolved = merged.resolve();
        assert_eq!(
            (resolved.count, resolved.enabled, resolved.label.as_str()),
            (9, false, "probe")
        );
    }

    #[test]
    fn a_section_round_trips_into_its_partial_and_back() {
        let section = ProbeConfig {
            count: 1,
            enabled: false,
            label: "x".into(),
        };
        let partial: PartialProbeConfig = section.clone().into();
        assert_eq!(partial.resolve(), section);
    }

    #[test]
    fn the_semantic_check_names_the_field_it_refuses() {
        let problems = ProbeConfig {
            count: 0,
            ..ProbeConfig::default()
        }
        .problems();
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].field, "count");
        let refused = ProbeConfig {
            label: "other".into(),
            ..ProbeConfig::default()
        };
        assert_eq!(refused.problems()[0].field, "label");
        let schema = schemars::schema_for!(ProbeConfig).to_value();
        assert_eq!(
            schema["properties"]["label"]["enum"],
            serde_json::json!(["probe", "x"])
        );
        assert!(ProbeConfig::default().problems().is_empty());
    }

    #[test]
    fn the_wire_shape_refuses_an_unknown_field_and_the_partial_does_too() {
        let unknown = serde_json::json!({ "count": 1, "enabled": true, "label": "x", "extra": 1 });
        assert!(serde_json::from_value::<ProbeConfig>(unknown.clone()).is_err());
        assert!(serde_json::from_value::<PartialProbeConfig>(unknown).is_err());
        let sparse: PartialProbeConfig =
            serde_json::from_value(serde_json::json!({ "count": 4 })).unwrap();
        assert_eq!(sparse.count, Some(4));
        assert_eq!(sparse.label, None);
    }
    settings_section! {
        /// List field probe.
        section "list_probe" as ListProbeConfig / PartialListProbeConfig {
            values: Vec<String> = vec!["default".into()],
        }
        problems(_section) { Vec::new() }
    }

    #[test]
    fn a_list_field_keeps_its_shape_defaults_and_child_wins_overlay() {
        assert_eq!(ListProbeConfig::SCHEMA.fields[0].kind.name(), "array");
        assert_eq!(
            PartialListProbeConfig::default().resolve().values,
            ["default"]
        );
        let base: PartialListProbeConfig =
            serde_json::from_value(serde_json::json!({"values": ["base", "other"]})).unwrap();
        let child: PartialListProbeConfig =
            serde_json::from_value(serde_json::json!({"values": ["child"]})).unwrap();
        let resolved = base.overlay(child).resolve();
        assert_eq!(resolved.values, ["child"]);
        let partial: PartialListProbeConfig = resolved.clone().into();
        assert_eq!(partial.resolve(), resolved);
        assert!(
            serde_json::from_value::<PartialListProbeConfig>(serde_json::json!({"values": [42]}))
                .is_err()
        );
        assert!(
            serde_json::from_value::<ListProbeConfig>(
                serde_json::json!({"values": [], "extra": 1})
            )
            .is_err()
        );
    }
}
