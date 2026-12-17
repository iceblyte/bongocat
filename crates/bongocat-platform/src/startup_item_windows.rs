//! Windows login startup through a shortcut in the current account's Startup
//! folder. Nothing is written to the registry.
//!
//! The shortcut points at the running executable. A portable or Scoop copy keeps
//! the shortcut inside the user profile only, so removing the application folder
//! removes the program while disabling the switch removes the shortcut.

use crate::{StartupItemEnvironment, StartupItemError, StartupItemState};
use std::path::{Path, PathBuf};
use windows::{
    Win32::{
        Foundation::RPC_E_CHANGED_MODE,
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
            CoTaskMemFree, CoUninitialize, IPersistFile,
        },
        UI::Shell::{
            FOLDERID_Startup, IShellLinkW, KF_FLAG_DEFAULT, SHGetKnownFolderPath, ShellLink,
        },
    },
    core::{Interface, PCWSTR},
};

const PRODUCT_ARGUMENTS: &str = "--run-seconds 0";

struct Apartment(bool);

impl Drop for Apartment {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: balances this thread's successful CoInitializeEx call after all COM objects drop.
            unsafe { CoUninitialize() };
        }
    }
}

fn apartment() -> Result<Apartment, windows::core::Error> {
    // SAFETY: COM stays on the calling thread; an existing apartment is usable
    // without changing or uninitializing it.
    unsafe {
        let initialized = CoInitializeEx(None, COINIT_MULTITHREADED);
        if initialized == RPC_E_CHANGED_MODE {
            Ok(Apartment(false))
        } else {
            initialized.ok()?;
            Ok(Apartment(true))
        }
    }
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

fn product_name(environment: StartupItemEnvironment) -> &'static str {
    match environment {
        StartupItemEnvironment::Development => "BongoCat Development",
        StartupItemEnvironment::Production => "BongoCat",
    }
}

fn shortcut_path_in(folder: &Path, environment: StartupItemEnvironment) -> PathBuf {
    folder.join(format!("{}.lnk", product_name(environment)))
}

fn startup_folder() -> Result<PathBuf, StartupItemError> {
    // SAFETY: the returned path is freed with CoTaskMemFree on every success path.
    unsafe {
        let raw = SHGetKnownFolderPath(&FOLDERID_Startup, KF_FLAG_DEFAULT, None)
            .map_err(|_| StartupItemError::BackendUnavailable)?;
        let path = raw.to_string();
        CoTaskMemFree(Some(raw.0.cast()));
        path.map(PathBuf::from)
            .map_err(|_| StartupItemError::BackendUnavailable)
    }
}

fn write_shortcut(
    folder: &Path,
    environment: StartupItemEnvironment,
    executable: &Path,
) -> Result<PathBuf, StartupItemError> {
    std::fs::create_dir_all(folder).map_err(|_| StartupItemError::EnableFailed)?;
    let path = shortcut_path_in(folder, environment);
    let parent = executable.parent().unwrap_or(executable);
    let executable_text = executable.to_string_lossy();
    let parent_text = parent.to_string_lossy();
    let path_text = path.to_string_lossy();
    let product = product_name(environment);
    let _apartment = apartment().map_err(|_| StartupItemError::BackendUnavailable)?;
    let executable_wide = wide(&executable_text);
    let parent_wide = wide(&parent_text);
    let path_wide = wide(&path_text);
    let arguments_wide = wide(PRODUCT_ARGUMENTS);
    let product_wide = wide(product);
    // SAFETY: every PCWSTR points into a live UTF-16 buffer for its synchronous call,
    // interfaces stay on this thread, and the file save completes before returning.
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
            .map_err(|_| StartupItemError::EnableFailed)?;
        link.SetPath(PCWSTR(executable_wide.as_ptr()))
            .map_err(|_| StartupItemError::EnableFailed)?;
        link.SetArguments(PCWSTR(arguments_wide.as_ptr()))
            .map_err(|_| StartupItemError::EnableFailed)?;
        link.SetWorkingDirectory(PCWSTR(parent_wide.as_ptr()))
            .map_err(|_| StartupItemError::EnableFailed)?;
        link.SetDescription(PCWSTR(product_wide.as_ptr()))
            .map_err(|_| StartupItemError::EnableFailed)?;
        link.SetIconLocation(PCWSTR(executable_wide.as_ptr()), 0)
            .map_err(|_| StartupItemError::EnableFailed)?;
        let file: IPersistFile = link.cast().map_err(|_| StartupItemError::EnableFailed)?;
        file.Save(PCWSTR(path_wide.as_ptr()), true)
            .map_err(|_| StartupItemError::EnableFailed)?;
    }
    Ok(path)
}

fn read_shortcut(path: &Path) -> Option<(String, String)> {
    let _apartment = apartment().ok()?;
    let path_wide = wide(&path.to_string_lossy());
    // SAFETY: the path buffer lives through the load; the link and file interfaces
    // stay on this initialized COM thread.
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let file: IPersistFile = link.cast().ok()?;
        file.Load(
            PCWSTR(path_wide.as_ptr()),
            windows::Win32::System::Com::STGM_READ,
        )
        .ok()?;
        let mut target = [0u16; 32768];
        link.GetPath(&mut target, std::ptr::null_mut(), 0).ok()?;
        let mut arguments = [0u16; 2048];
        let _ = link.GetArguments(&mut arguments);
        Some((from_wide(&target), from_wide(&arguments)))
    }
}

fn from_wide(buffer: &[u16]) -> String {
    let end = buffer
        .iter()
        .position(|value| *value == 0)
        .unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end])
}

fn normalized(path: &Path) -> String {
    path.to_string_lossy()
        .replace('/', "\\")
        .trim_start_matches(r"\\?\")
        .to_ascii_lowercase()
}

fn same_arguments(arguments: &str) -> bool {
    arguments.trim() == PRODUCT_ARGUMENTS
}

pub(super) fn state(
    environment: StartupItemEnvironment,
) -> Result<StartupItemState, StartupItemError> {
    let folder = startup_folder()?;
    let path = shortcut_path_in(&folder, environment);
    if !path.is_file() {
        return Ok(StartupItemState::Disabled);
    }
    let Some((target, arguments)) = read_shortcut(&path) else {
        return Err(StartupItemError::StateReadFailed);
    };
    let executable =
        std::env::current_exe().map_err(|_| StartupItemError::CurrentExecutableUnavailable)?;
    if normalized(Path::new(&target)) == normalized(&executable) && same_arguments(&arguments) {
        Ok(StartupItemState::Enabled)
    } else {
        Ok(StartupItemState::Stale)
    }
}

pub(super) fn set_enabled(
    environment: StartupItemEnvironment,
    enabled: bool,
) -> Result<StartupItemState, StartupItemError> {
    let folder = startup_folder()?;
    let path = shortcut_path_in(&folder, environment);
    if enabled {
        let executable =
            std::env::current_exe().map_err(|_| StartupItemError::CurrentExecutableUnavailable)?;
        if !executable.is_absolute() {
            return Err(StartupItemError::InvalidExecutablePath);
        }
        write_shortcut(&folder, environment, &executable)?;
    } else {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(StartupItemError::DisableFailed),
        }
    }
    state(environment)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn environments_use_distinct_shortcut_names() {
        assert_eq!(
            product_name(StartupItemEnvironment::Development),
            "BongoCat Development"
        );
        assert_eq!(product_name(StartupItemEnvironment::Production), "BongoCat");
    }

    #[test]
    fn shortcuts_round_trip_in_a_temporary_folder() {
        let folder =
            std::env::temp_dir().join(format!("bongocat-startup-shortcut-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).expect("temporary folder");
        let executable = folder.join("bongocat-app.exe");
        fs::write(&executable, b"x").expect("dummy executable");
        let path = write_shortcut(&folder, StartupItemEnvironment::Production, &executable)
            .expect("shortcut");
        assert_eq!(path, folder.join("BongoCat.lnk"));
        assert!(path.is_file());
        let loaded = read_shortcut(&path).expect("read shortcut");
        assert_eq!(
            normalized(Path::new(&loaded.0)),
            normalized(&executable),
            "shortcut target"
        );
        assert_eq!(loaded.1.trim(), PRODUCT_ARGUMENTS);
        fs::remove_file(&path).expect("remove shortcut");
        fs::remove_dir_all(&folder).expect("remove folder");
    }
}
