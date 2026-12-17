//! Where this build's data lives.
//!
//! Development and Production share one shape and never one root: the layout is
//! derived from the bundle id and the environment, so a Development build cannot
//! read, write or lock Production data and a Production build cannot inherit a
//! Development preference.

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuildEnvironment {
    Development,
    Production,
}

impl BuildEnvironment {
    pub const fn directory_name(self) -> &'static str {
        match self {
            Self::Development => "development",
            Self::Production => "production",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorageLayout {
    pub environment: BuildEnvironment,
    pub root: PathBuf,
    pub config: PathBuf,
    pub window_state: PathBuf,
    pub models: PathBuf,
    /// The user side of the models the build ships.
    ///
    /// A preset's package lives inside the application bundle — a signed
    /// `.app` on macOS, the installation directory on Windows — which the
    /// product may not write to. The artwork that replaces a preset's cover is
    /// kept here instead, in the same per-model shape a package uses
    /// (`<id>/resources/cover.png`), so the settings page reads a cover the
    /// same way whichever origin it came from.
    pub model_overrides: PathBuf,
    pub backups: PathBuf,
    pub logs: PathBuf,
    pub updates: PathBuf,
    pub locks: PathBuf,
}

#[cfg(any(target_os = "windows", test))]
pub(crate) fn application_root_for_executable(
    executable: &Path,
    environment: BuildEnvironment,
) -> Option<StorageLayout> {
    let folder = executable.parent()?;
    if !folder.join(PORTABLE_MARKER_FILE_NAME).is_file() {
        return None;
    }
    Some(StorageLayout::under_application_root(
        folder.join(PORTABLE_DATA_DIRECTORY_NAME),
        environment,
    ))
}

impl StorageLayout {
    pub fn under_application_root(
        application_root: impl AsRef<Path>,
        environment: BuildEnvironment,
    ) -> Self {
        let root = application_root.as_ref().join(environment.directory_name());
        Self {
            environment,
            config: root.join("config.json"),
            window_state: root.join(WINDOW_STATE_FILE_NAME),
            models: root.join("models"),
            model_overrides: root.join("model-overrides"),
            backups: root.join("backups"),
            logs: root.join("logs"),
            updates: root.join("updates"),
            locks: root.join("locks"),
            root,
        }
    }

    pub fn under(base: impl AsRef<Path>, environment: BuildEnvironment) -> Self {
        Self::under_application_root(base.as_ref().join(BUNDLE_ID), environment)
    }

    pub(crate) fn create_directories(&self) -> io::Result<()> {
        create_private_dir_all(&self.root)?;
        for directory in [
            &self.models,
            &self.model_overrides,
            &self.backups,
            &self.logs,
            &self.updates,
            &self.locks,
        ] {
            create_private_dir_all(directory)?;
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PlatformStorageError {
    #[error("platform data directory is unavailable")]
    DataDirectoryUnavailable,
}

#[cfg(target_os = "macos")]
pub fn platform_layout(
    environment: BuildEnvironment,
) -> Result<StorageLayout, PlatformStorageError> {
    let root = dirs::data_dir()
        .ok_or(PlatformStorageError::DataDirectoryUnavailable)?
        .join(BUNDLE_ID);
    Ok(StorageLayout::under_application_root(root, environment))
}

/// Marker file a portable release carries beside the executable.
///
/// The Scoop package extracts the same portable archive, so its install folder
/// carries the marker too and its `data` folder is linked into the Scoop persist
/// store by the manifest.
pub const PORTABLE_MARKER_FILE_NAME: &str = "portable";

/// Data folder beside the executable; the Scoop manifest persists this folder.
pub const PORTABLE_DATA_DIRECTORY_NAME: &str = "data";

#[cfg(target_os = "windows")]
pub fn platform_layout(
    environment: BuildEnvironment,
) -> Result<StorageLayout, PlatformStorageError> {
    if let Ok(executable) = std::env::current_exe()
        && let Some(layout) = application_root_for_executable(&executable, environment)
    {
        return Ok(layout);
    }
    let root = dirs::data_dir()
        .ok_or(PlatformStorageError::DataDirectoryUnavailable)?
        .join(BUNDLE_ID);
    Ok(StorageLayout::under_application_root(root, environment))
}
