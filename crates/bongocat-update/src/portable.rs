//! Portable and Scoop updates from the fork's public release repository.
//!
//! A portable folder (identified by a `portable` marker beside the executable)
//! checks the release Atom feed of `iceblyte/portable-releases` for the newest
//! `bongocat-v<version>` release, downloads the matching zip and `SHA256SUMS.txt`,
//! verifies the archive, unpacks it beside the application's data and starts the
//! staged executable as a helper. The helper waits for this process to exit,
//! replaces the program files while keeping `data`, and starts the new build.
//!
//! A Scoop installation extracts the same archive and persists `data`; it only
//! reports the newer release and points the user at `scoop update bongocat`.

use std::{
    cmp::Ordering,
    fs::{self, OpenOptions},
    io::{Cursor, Read as _},
    path::{Component, Path, PathBuf},
    process::Command,
    thread,
    time::Duration,
};

use semver::Version;
use sha2::{Digest, Sha256};

use crate::{
    UpdateError, UpdateErrorCode, UpdateEvent, UpdateOutcome, UpdateProgress, UpdateRelease,
    UpdateStage,
};

pub(crate) const PORTABLE_MARKER: &str = "portable";
pub(crate) const DATA_DIR: &str = "data";
pub(crate) const SCOOP_PACKAGE: &str = "bongocat";
pub(crate) const RELEASES_OWNER: &str = "iceblyte";
pub(crate) const RELEASES_REPOSITORY: &str = "portable-releases";
pub(crate) const TAG_PREFIX: &str = "bongocat-v";
pub(crate) const APPLY_UPDATE_FLAG: &str = "--apply-portable-update";
pub(crate) const APPLICATION_BINARY: &str = "bongocat-app.exe";

const RELEASES_ATOM: &str = "https://github.com/iceblyte/portable-releases/releases.atom";
const RELEASES_DOWNLOAD: &str = "https://github.com/iceblyte/portable-releases/releases/download";
const MAX_ATOM_BYTES: usize = 2 * 1024 * 1024;
const MAX_CHECKSUM_BYTES: usize = 1024 * 1024;
const MAX_ARCHIVE_BYTES: usize = 512 * 1024 * 1024;
const MAX_UNPACKED_BYTES: u64 = 1024 * 1024 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PortableDistribution {
    pub(crate) data_root: PathBuf,
    pub(crate) scoop: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PortableTarget {
    pub(crate) distribution: PortableDistribution,
    pub(crate) environment: &'static str,
}

impl PortableDistribution {
    pub(crate) fn current() -> Option<Self> {
        let executable = std::env::current_exe().ok()?;
        Self::from_executable(&executable)
    }

    pub(crate) fn from_executable(executable: &Path) -> Option<Self> {
        let folder = executable.parent()?;
        if !folder.join(PORTABLE_MARKER).is_file() {
            return None;
        }
        let data_root = folder.join(DATA_DIR);
        let scoop = is_scoop_path(folder) || persisted_by_scoop(&data_root);
        Some(Self { data_root, scoop })
    }

    pub(crate) fn updates_directory(&self, environment: &str) -> PathBuf {
        self.data_root.join(environment).join("updates")
    }
}

fn normalized(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase()
}

/// `<scoop>\apps\bongocat\current` (or the version folder beside it).
fn is_scoop_path(folder: &Path) -> bool {
    let text = normalized(folder);
    let parts: Vec<&str> = text.split('/').filter(|part| !part.is_empty()).collect();
    parts
        .windows(3)
        .any(|window| window[0] == "apps" && window[1] == SCOOP_PACKAGE && window[2] == "current")
        || text.contains(&format!("/persist/{SCOOP_PACKAGE}/data"))
}

/// Scoop's `persist: data` links the application's `data` folder to the persist store.
fn persisted_by_scoop(data_root: &Path) -> bool {
    fs::canonicalize(data_root)
        .is_ok_and(|real| normalized(&real).contains(&format!("/persist/{SCOOP_PACKAGE}/data")))
}

fn agent(timeout: Duration) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(timeout)
        .user_agent(concat!("BongoCat-Updater/", env!("CARGO_PKG_VERSION")))
        .build()
}

fn fetch(
    agent: &ureq::Agent,
    url: &str,
    limit: usize,
    stage: UpdateStage,
    failure: UpdateErrorCode,
    mut progress: impl FnMut(u64, Option<u64>),
) -> Result<Vec<u8>, UpdateError> {
    let response = agent
        .get(url)
        .call()
        .map_err(|_| UpdateError::at(stage, failure))?;
    let total = response
        .header("Content-Length")
        .and_then(|value| value.parse::<u64>().ok());
    if total.is_some_and(|total| total > limit as u64) {
        return Err(UpdateError::at(stage, UpdateErrorCode::ArchiveInvalid));
    }
    let mut reader = response.into_reader();
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|_| UpdateError::at(stage, failure))?;
        if read == 0 {
            break;
        }
        if bytes.len().saturating_add(read) > limit {
            return Err(UpdateError::at(stage, UpdateErrorCode::ArchiveInvalid));
        }
        bytes.extend_from_slice(&buffer[..read]);
        progress(bytes.len() as u64, total);
    }
    Ok(bytes)
}

fn parse_versions(feed: &str) -> Vec<Version> {
    let mut versions = Vec::new();
    let mut rest = feed;
    while let Some(start) = rest.find("<title>") {
        rest = &rest[start + "<title>".len()..];
        let Some(end) = rest.find("</title>") else {
            break;
        };
        let title = rest[..end].trim();
        if let Some(version) = title.strip_prefix(TAG_PREFIX)
            && let Ok(parsed) = Version::parse(version)
        {
            versions.push(parsed);
        }
        rest = &rest[end + "</title>".len()..];
    }
    versions
}

fn fetch_atom(agent: &ureq::Agent) -> Result<Vec<Version>, UpdateError> {
    let bytes = fetch(
        agent,
        RELEASES_ATOM,
        MAX_ATOM_BYTES,
        UpdateStage::Check,
        UpdateErrorCode::ReleaseFetchFailed,
        |_, _| {},
    )?;
    let feed = String::from_utf8(bytes).map_err(|_| {
        UpdateError::at(UpdateStage::Check, UpdateErrorCode::ReleaseManifestInvalid)
    })?;
    let versions = parse_versions(&feed);
    if versions.is_empty() {
        return Err(UpdateError::at(
            UpdateStage::Check,
            UpdateErrorCode::ReleaseFetchFailed,
        ));
    }
    Ok(versions)
}

fn parse_checksum(sums: &str, file: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let hash = parts.next()?;
        let name = parts.next()?;
        (name == file
            && hash.len() == 64
            && hash.chars().all(|character| character.is_ascii_hexdigit()))
        .then(|| hash.to_ascii_lowercase())
    })
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub(crate) fn check(
    current_version: &str,
    distribution: &PortableDistribution,
) -> Result<UpdateOutcome, UpdateError> {
    let current = Version::parse(current_version)
        .map_err(|_| UpdateError::new(UpdateErrorCode::NotConfigured))?;
    let agent = agent(READ_TIMEOUT);
    let versions = fetch_atom(&agent)?;
    let Some(latest) = versions.into_iter().max() else {
        return Err(UpdateError::at(
            UpdateStage::Check,
            UpdateErrorCode::ReleaseFetchFailed,
        ));
    };
    if latest.cmp(&current) != Ordering::Greater {
        return Ok(UpdateOutcome::UpToDate);
    }
    let release = UpdateRelease {
        version: latest.to_string(),
        notes: None,
    };
    if distribution.scoop {
        Ok(UpdateOutcome::ManagedByScoop { release })
    } else {
        Ok(UpdateOutcome::Available { release })
    }
}

fn extract_portable_zip(bytes: &[u8], top: &str, into: &Path) -> Result<(), UpdateError> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
        .map_err(|_| UpdateError::at(UpdateStage::Install, UpdateErrorCode::ArchiveInvalid))?;
    let mut files = 0usize;
    let mut total = 0u64;
    for index in 0..archive.len() {
        let mut entry = archive
            .by_index(index)
            .map_err(|_| UpdateError::at(UpdateStage::Install, UpdateErrorCode::ArchiveInvalid))?;
        let path = entry
            .enclosed_name()
            .ok_or(UpdateError::at(
                UpdateStage::Install,
                UpdateErrorCode::ArchiveInvalid,
            ))?
            .to_path_buf();
        let mut components = path.components();
        match components.next() {
            Some(Component::Normal(first)) if first.to_string_lossy() == top => {}
            _ => {
                return Err(UpdateError::at(
                    UpdateStage::Install,
                    UpdateErrorCode::ArchiveInvalid,
                ));
            }
        }
        let relative = components.as_path().to_path_buf();
        if relative.as_os_str().is_empty() {
            continue;
        }
        if relative
            .components()
            .next()
            .is_some_and(|first| first.as_os_str() == DATA_DIR)
        {
            continue;
        }
        let destination = into.join(&relative);
        if entry.is_dir() {
            fs::create_dir_all(&destination).map_err(|_| {
                UpdateError::at(
                    UpdateStage::Install,
                    UpdateErrorCode::InstallPathNotWritable,
                )
            })?;
            continue;
        }
        total = total.saturating_add(entry.size());
        if total > MAX_UNPACKED_BYTES {
            return Err(UpdateError::at(
                UpdateStage::Install,
                UpdateErrorCode::ArchiveInvalid,
            ));
        }
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|_| {
                UpdateError::at(
                    UpdateStage::Install,
                    UpdateErrorCode::InstallPathNotWritable,
                )
            })?;
        }
        let mut output = fs::File::create(&destination).map_err(|_| {
            UpdateError::at(
                UpdateStage::Install,
                UpdateErrorCode::InstallPathNotWritable,
            )
        })?;
        std::io::copy(&mut entry, &mut output)
            .map_err(|_| UpdateError::at(UpdateStage::Install, UpdateErrorCode::InstallFailed))?;
        files += 1;
    }
    if files == 0 || !into.join(APPLICATION_BINARY).is_file() {
        return Err(UpdateError::at(
            UpdateStage::Install,
            UpdateErrorCode::ArchiveInvalid,
        ));
    }
    Ok(())
}

pub(crate) fn install(
    current_version: &str,
    distribution: &PortableDistribution,
    environment: &str,
    observe: &dyn Fn(UpdateEvent),
) -> Result<UpdateOutcome, UpdateError> {
    let current = Version::parse(current_version)
        .map_err(|_| UpdateError::new(UpdateErrorCode::NotConfigured))?;
    if distribution.scoop {
        return Err(UpdateError::at(
            UpdateStage::Install,
            UpdateErrorCode::InstallFailed,
        ));
    }
    let read_agent = agent(READ_TIMEOUT);
    let versions = fetch_atom(&read_agent)?;
    let Some(latest) = versions.into_iter().max() else {
        return Err(UpdateError::at(
            UpdateStage::Check,
            UpdateErrorCode::ReleaseFetchFailed,
        ));
    };
    if latest.cmp(&current) != Ordering::Greater {
        return Ok(UpdateOutcome::UpToDate);
    }
    let version = latest.to_string();
    let tag = format!("{TAG_PREFIX}{version}");
    let root = format!("{tag}-windows-x64");
    let zip_name = format!("{root}.zip");
    let base = format!("{RELEASES_DOWNLOAD}/{tag}");

    let sums = fetch(
        &read_agent,
        &format!("{base}/SHA256SUMS.txt"),
        MAX_CHECKSUM_BYTES,
        UpdateStage::Download,
        UpdateErrorCode::ReleaseFetchFailed,
        |_, _| {},
    )?;
    let sums = String::from_utf8(sums)
        .map_err(|_| UpdateError::at(UpdateStage::Download, UpdateErrorCode::ReleaseFetchFailed))?;
    let expected = parse_checksum(&sums, &zip_name)
        .ok_or_else(|| UpdateError::at(UpdateStage::Verify, UpdateErrorCode::ChecksumMismatch))?;

    let download_agent = agent(DOWNLOAD_TIMEOUT);
    let bytes = fetch(
        &download_agent,
        &format!("{base}/{zip_name}"),
        MAX_ARCHIVE_BYTES,
        UpdateStage::Download,
        UpdateErrorCode::DownloadTransportFailed,
        |downloaded, total| {
            observe(UpdateEvent::Progress(UpdateProgress {
                downloaded_bytes: downloaded,
                total_bytes: total,
            }));
        },
    )?;
    observe(UpdateEvent::DownloadFinished);
    if sha256_hex(&bytes) != expected {
        return Err(UpdateError::at(
            UpdateStage::Verify,
            UpdateErrorCode::ChecksumMismatch,
        ));
    }
    observe(UpdateEvent::Verified);

    let updates = distribution.updates_directory(environment);
    let stage = updates.join("staging").join(&version);
    if stage.exists() {
        fs::remove_dir_all(&stage).map_err(|_| {
            UpdateError::at(
                UpdateStage::Install,
                UpdateErrorCode::InstallPathNotWritable,
            )
        })?;
    }
    if let Some(parent) = stage.parent() {
        fs::create_dir_all(parent).map_err(|_| {
            UpdateError::at(
                UpdateStage::Install,
                UpdateErrorCode::InstallPathNotWritable,
            )
        })?;
    }
    extract_portable_zip(&bytes, &root, &stage)?;

    let helper = stage.join(APPLICATION_BINARY);
    let target = std::env::current_exe()
        .map_err(|_| UpdateError::at(UpdateStage::Install, UpdateErrorCode::InstallFailed))?;
    Command::new(&helper)
        .arg(APPLY_UPDATE_FLAG)
        .arg(&target)
        .current_dir(&stage)
        .spawn()
        .map_err(|_| UpdateError::at(UpdateStage::Install, UpdateErrorCode::RestartFailed))?;
    Ok(UpdateOutcome::Installed { version })
}

/// Runs the staged helper mode when the executable was started with
/// `--apply-portable-update <target>`. Returns the exit code, or `None` for a
/// normal product launch.
pub fn run_apply_update_helper() -> Option<i32> {
    let mut arguments = std::env::args_os().skip(1);
    if arguments.next()?.to_str()? != APPLY_UPDATE_FLAG {
        return None;
    }
    let target = PathBuf::from(arguments.next()?);
    Some(if apply_staged_update(&target) { 0 } else { 1 })
}

fn wait_until_not_running(target: &Path) -> bool {
    for _ in 0..240 {
        if OpenOptions::new().write(true).open(target).is_ok() {
            return true;
        }
        thread::sleep(Duration::from_millis(250));
    }
    false
}

fn copy_tree(source: &Path, destination: &Path) -> std::io::Result<()> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        if name == DATA_DIR {
            continue;
        }
        let target = destination.join(&name);
        if path.is_dir() {
            fs::create_dir_all(&target)?;
            copy_tree(&path, &target)?;
        } else if path.is_file() {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut copied = false;
            let mut last_error = None;
            for _ in 0..20 {
                match fs::copy(&path, &target) {
                    Ok(_) => {
                        copied = true;
                        break;
                    }
                    Err(error) => {
                        last_error = Some(error);
                        thread::sleep(Duration::from_millis(250));
                    }
                }
            }
            if !copied {
                return Err(last_error
                    .unwrap_or_else(|| std::io::Error::other("update file replace failed")));
            }
        }
    }
    Ok(())
}

fn apply_staged_update(target: &Path) -> bool {
    let Ok(helper) = std::env::current_exe() else {
        return false;
    };
    let Some(source) = helper.parent() else {
        return false;
    };
    let Some(target_dir) = target.parent() else {
        return false;
    };
    if !wait_until_not_running(target) {
        return false;
    }
    if copy_tree(source, target_dir).is_err() {
        return false;
    }
    let mut command = Command::new(target);
    command.current_dir(target_dir);
    command.spawn().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    #[test]
    fn the_marker_beside_the_executable_selects_portable_storage() {
        let directory = std::env::temp_dir().join(format!(
            "bongocat-portable-distribution-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).expect("temporary directory");
        let executable = directory.join("bongocat-app.exe");
        assert!(PortableDistribution::from_executable(&executable).is_none());
        fs::write(directory.join(PORTABLE_MARKER), b"portable\n").expect("marker");
        let distribution = PortableDistribution::from_executable(&executable).expect("portable");
        assert_eq!(distribution.data_root, directory.join(DATA_DIR));
        assert!(!distribution.scoop);
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn scoop_layout_is_recognized() {
        let directory = std::env::temp_dir().join(format!(
            "bongocat-scoop-distribution-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&directory);
        let current = directory.join("apps").join(SCOOP_PACKAGE).join("current");
        fs::create_dir_all(&current).expect("scoop folder");
        fs::write(current.join(PORTABLE_MARKER), b"portable\n").expect("marker");
        let distribution = PortableDistribution::from_executable(&current.join("bongocat-app.exe"))
            .expect("scoop distribution");
        assert!(distribution.scoop);
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn the_atom_feed_names_only_this_application_releases() {
        let feed = "<entry><title>argus-v0.8.0</title></entry>\
                    <entry><title>bongocat-c-v1.15.0</title></entry>\
                    <entry><title>bongocat-v2.4.0</title></entry>\
                    <entry><title>bongocat-v2.4.1</title></entry>";
        let versions = parse_versions(feed);
        assert_eq!(
            versions.iter().map(ToString::to_string).collect::<Vec<_>>(),
            vec!["2.4.0", "2.4.1"]
        );
        assert_eq!(
            parse_versions(feed)
                .into_iter()
                .max()
                .map(|version| version.to_string()),
            Some("2.4.1".to_owned())
        );
    }

    #[test]
    fn checksum_lines_are_parsed() {
        let sums = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  bongocat-v2.4.1-windows-x64.zip\n";
        assert_eq!(
            parse_checksum(sums, "bongocat-v2.4.1-windows-x64.zip"),
            Some("a".repeat(64))
        );
        assert_eq!(parse_checksum(sums, "other.zip"), None);
    }

    #[test]
    fn the_archive_must_carry_the_release_top_folder() {
        let bytes = {
            let mut cursor = Cursor::new(Vec::new());
            {
                let mut writer = zip::ZipWriter::new(&mut cursor);
                writer
                    .start_file(
                        "bongocat-v2.4.1-windows-x64/bongocat-app.exe",
                        zip::write::SimpleFileOptions::default(),
                    )
                    .expect("zip entry");
                writer.write_all(b"new").expect("zip content");
                writer.finish().expect("zip finish");
            }
            cursor.into_inner()
        };
        let directory =
            std::env::temp_dir().join(format!("bongocat-portable-extract-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        extract_portable_zip(&bytes, "bongocat-v2.4.1-windows-x64", &directory).expect("extract");
        assert_eq!(
            fs::read(directory.join(APPLICATION_BINARY)).expect("extracted executable"),
            b"new"
        );
        let other = std::env::temp_dir().join(format!(
            "bongocat-portable-extract-other-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&other);
        fs::create_dir_all(&other).expect("directory");
        assert!(extract_portable_zip(&bytes, "other", &other).is_err());
        let _ = fs::remove_dir_all(&directory);
        let _ = fs::remove_dir_all(&other);
    }

    #[test]
    fn copying_program_files_never_touches_the_data_folder() {
        let directory =
            std::env::temp_dir().join(format!("bongocat-portable-copy-{}", std::process::id()));
        let source = directory.join("stage");
        let destination = directory.join("install");
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(source.join("resources")).expect("source resources");
        fs::create_dir_all(destination.join("data")).expect("destination data");
        fs::write(source.join("bongocat-app.exe"), b"new").expect("new executable");
        fs::write(source.join("resources/readme.txt"), b"resource").expect("resource");
        fs::write(source.join(DATA_DIR), b"not a directory").expect("data file");
        fs::write(destination.join("data/config.json"), b"keep").expect("existing data");
        copy_tree(&source, &destination).expect("copy");
        assert_eq!(
            fs::read(destination.join("bongocat-app.exe")).expect("executable"),
            b"new"
        );
        assert_eq!(
            fs::read(destination.join("resources/readme.txt")).expect("resource"),
            b"resource"
        );
        assert_eq!(
            fs::read(destination.join("data/config.json")).expect("kept data"),
            b"keep"
        );
        let _ = fs::remove_dir_all(&directory);
    }
}
