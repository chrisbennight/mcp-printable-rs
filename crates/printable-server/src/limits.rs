//! Limits an operator can set. They are process-wide, like the work lanes
//! they bound.

use std::{sync::OnceLock, time::Duration};

use crate::config::SettingsError;

static CONFIGURED: OnceLock<Limits> = OnceLock::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Largest photograph or picture that a tool takes as input.
    pub photo_bytes: u64,
    /// Largest depth, normal or mask map that photograph analysis stores and
    /// a relief takes as input.
    pub map_bytes: u64,
    /// Largest picture or map that a comparison takes as input.
    pub compare_bytes: u64,
    /// How long one operation may hold the geometry lane.
    pub geometry_time: Duration,
    /// Model library requests served at once.
    pub library_requests: usize,
    /// Collision findings one check of a toolpath keeps in memory.
    pub collision_findings: usize,
    /// How much of one output stream of a tool run is kept.
    pub tool_log_bytes: u64,
    /// How long an upload may stay open without `begin`, `chunk` or `commit`.
    pub upload_idle: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self::from_env(&|_| None).expect("the defaults are valid")
    }
}

impl Limits {
    pub(crate) fn from_env(get: &impl Fn(&str) -> Option<String>) -> Result<Self, SettingsError> {
        let value = |key, default| crate::config::positive(get, key, default);
        let bytes =
            |key, mib| Ok::<_, SettingsError>((value(key, mib)? as u64).saturating_mul(1 << 20));
        let seconds =
            |key, default| Ok::<_, SettingsError>(Duration::from_secs(value(key, default)? as u64));
        Ok(Self {
            photo_bytes: bytes("PRINTABLE_PHOTO_MAX_MIB", 64)?,
            map_bytes: bytes("PRINTABLE_MAP_MAX_MIB", 64)?,
            compare_bytes: bytes("PRINTABLE_COMPARE_MAX_MIB", 128)?,
            geometry_time: seconds("PRINTABLE_GEOMETRY_TIMEOUT_SECONDS", 600)?,
            library_requests: value("PRINTABLE_LIBRARY_CONCURRENCY", 2)?,
            collision_findings: value("PRINTABLE_COLLISION_FINDINGS_MAX", 512)?,
            tool_log_bytes: bytes(printable_scad::LOG_SETTING, 8)?,
            upload_idle: seconds("PRINTABLE_UPLOAD_IDLE_SECONDS", 300)?,
        })
    }

    /// Read the limits from the environment and use them, for a worker process
    /// that has no other server settings.
    ///
    /// # Errors
    ///
    /// Returns an error for a value that is not a positive whole number.
    pub fn apply_environment() -> Result<(), SettingsError> {
        Self::from_env(&|key| std::env::var(key).ok())?.apply();
        Ok(())
    }

    /// Use these limits for the whole process. The first call decides.
    pub fn apply(self) {
        let _ = CONFIGURED.set(self);
    }
}

/// Options for a connection to Blender. A reply may always be large enough for
/// the whole kept output of executed code: an error text and two output
/// streams, where JSON can write one byte as six, and 2 MiB for the code's
/// result and the other fields. The bridge states the length in four bytes.
pub(crate) fn blender_options() -> printable_blender::ClientOptions {
    let output = limits()
        .tool_log_bytes
        .saturating_mul(18)
        .saturating_add(2 << 20)
        .min(u64::from(u32::MAX));
    let defaults = printable_blender::ClientOptions::default();
    printable_blender::ClientOptions {
        max_frame_length: defaults.max_frame_length.max(output as usize),
        ..defaults
    }
}

/// The limits in effect: the defaults until [`Limits::apply`] has run.
pub(crate) fn limits() -> Limits {
    CONFIGURED.get().copied().unwrap_or_default()
}

/// Read a tool's output into `output` until it ends. A longer log says so at
/// its end.
pub(crate) async fn read_tool_log(
    pipe: impl tokio::io::AsyncRead + Unpin,
    output: &mut Vec<u8>,
) -> std::io::Result<()> {
    printable_scad::read_log(pipe, output, limits().tool_log_bytes).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_replace_the_defaults_and_must_be_positive() {
        let set = Limits::from_env(&|key| {
            (key == "PRINTABLE_PHOTO_MAX_MIB" || key == "PRINTABLE_GEOMETRY_TIMEOUT_SECONDS")
                .then(|| "7".into())
        })
        .unwrap();
        assert_eq!(
            set,
            Limits {
                photo_bytes: 7 << 20,
                geometry_time: Duration::from_secs(7),
                ..Limits::default()
            }
        );
        let error = Limits::from_env(&|key| (key == "PRINTABLE_MAP_MAX_MIB").then(|| "0".into()))
            .unwrap_err();
        assert!(
            error.to_string().contains("PRINTABLE_MAP_MAX_MIB"),
            "{error}"
        );
    }
}
