//! General saves replace only the fields owned by that route. The file may
//! omit an inherited scoped value even when the running section contains it.

use super::SettingsSection;

pub(super) trait GeneralSettingsSave<S: SettingsSection> {
    fn write_to(self, file: &mut S::Partial);
    fn apply(self, running: &mut S);
}

impl<S: SettingsSection> GeneralSettingsSave<S> for S
where
    S::Partial: From<S>,
{
    fn write_to(self, file: &mut S::Partial) {
        *file = self.into();
    }

    fn apply(self, running: &mut S) {
        *running = self;
    }
}

macro_rules! declare_section {
    ($(#[$attr:meta])* section $table:ident in $panel:literal $(via $route:ident)?
        as $section:ident / $partial:ident $fields:tt $(problems($value:ident) $rules:block)?) => {
        crate::settings_section! {
            $(#[$attr])*
            #[schemars(extend(
                "x-settings-panel" = $panel,
                "x-settings-save-route" = declare_section!(@route $($route)?)
            ))]
            section (stringify!($table)) as $section / $partial $fields
            $(problems($value) $rules)?
        }
    };
    (@route) => { "general" };
    (@route scoped_security) => { "scoped_security" };
    ($(#[$attr:meta])* section $table:ident in $panel:literal as $section:ident / $partial:ident {
        $($(#[$general_attr:meta])* $field:ident: $ty:ty = $default:expr $(=> $control:tt)?),+ $(,)?
    } $(problems($value:ident) $rules:block)? scoped_security {
        $($(#[$scoped_attr:meta])* $scoped:ident: $scoped_ty:ty = $scoped_default:expr $(=> $scoped_control:tt)?),+ $(,)?
    } update $update:ident / $partial_update:ident) => {
        declare_section! {
            $(#[$attr])*
            section $table in $panel as $section / $partial {
                $($(#[$general_attr])* $field: $ty = $default $(=> $control)?,)+
                $($(#[$scoped_attr])* #[schemars(extend("x-settings-save-route" = "scoped_security"))]
                    $scoped: $scoped_ty = $scoped_default $(=> $scoped_control)?,)+
            }
            $(problems($value) $rules)?
        }

        crate::settings_section! {
            #[doc = concat!("Fields of `", stringify!($table), "` accepted by general Settings.")]
            section (stringify!($table)) as $update / $partial_update {
                $($(#[$general_attr])* $field: $ty = $default $(=> $control)?,)+
            }
            $(problems($value) $rules)?
        }

        impl $crate::client::runtime_settings::save::GeneralSettingsSave<$section> for $update {
            fn write_to(self, file: &mut $partial) {
                let layer = $partial_update::from(self);
                $(file.$field = layer.$field;)+
            }
            fn apply(self, running: &mut $section) {
                $(running.$field = self.$field;)+
            }
        }
    };
}

pub(super) use declare_section;
