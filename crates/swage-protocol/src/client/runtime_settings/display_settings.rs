//! The choices under Settings → Appearance and Accessibility: how every
//! browser the person uses draws Swage. Each is held by the gateway so
//! that a change, made on the page or by an agent the person allows,
//! reaches every browser. An unset choice leaves each browser to the one
//! it keeps for itself.

use crate::client::settings_section::settings_choice;

settings_choice! {
    /// Light, dark, or the device's own setting.
    #[derive(Default)]
    pub enum ThemeChoice {
        #[default]
        System => "system",
        Light => "light",
        Dark => "dark",
    }
}

settings_choice! {
    /// How much space surrounds the page's contents.
    #[derive(Default)]
    pub enum SpacingChoice {
        Compact => "compact",
        #[default]
        Comfortable => "comfortable",
    }
}

settings_choice! {
    /// Which messages name the model that wrote them.
    #[derive(Default)]
    pub enum MessageModelLabels {
        #[default]
        Off => "off",
        Assistant => "assistant",
        All => "all",
    }
}

settings_choice! {
    /// Whether replies are drawn from their Markdown or shown as plain text.
    #[derive(Default)]
    pub enum ReplyRendering {
        #[default]
        Markdown => "markdown",
        Plain => "plain",
    }
}

settings_choice! {
    /// Whether things on the page move: the device's reduced-motion setting, or always or never.
    #[derive(Default)]
    pub enum MotionChoice {
        #[default]
        System => "system",
        On => "on",
        Off => "off",
    }
}

settings_choice! {
    /// Whether the page's background pattern is drawn.
    #[derive(Default)]
    pub enum BackgroundPattern {
        #[default]
        On => "on",
        Off => "off",
    }
}

settings_choice! {
    /// The device's contrast setting, standard contrast, or more.
    #[derive(Default)]
    pub enum ContrastChoice {
        #[default]
        System => "system",
        Standard => "standard",
        More => "more",
    }
}

settings_choice! {
    /// The size of the page's text.
    #[derive(Default)]
    pub enum TextSizeChoice {
        Smaller => "smaller",
        #[default]
        Standard => "standard",
        Larger => "larger",
        Largest => "largest",
    }
}

settings_choice! {
    /// The space between letters, words and lines.
    #[derive(Default)]
    pub enum TextSpacingChoice {
        #[default]
        Standard => "standard",
        Wider => "wider",
    }
}

settings_choice! {
    /// Whether links are underlined always or only under the pointer.
    #[derive(Default)]
    pub enum LinkUnderlineChoice {
        #[default]
        OnHover => "on-hover",
        Always => "always",
    }
}
