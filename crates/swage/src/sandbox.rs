//! Sandbox execution — re-exported from `swage-sandbox`.
//!
//! The [`Sandbox`] trait abstracts platform isolation. [`BubblewrapSandbox`]
//! provides namespace + Landlock isolation on Linux; [`FallbackSandbox`]
//! uses Landlock where available and has no filesystem confinement without it.
//! Both dispatch tools over IPC to a
//! child process with a constructed environment.

pub use swage_sandbox::*;
