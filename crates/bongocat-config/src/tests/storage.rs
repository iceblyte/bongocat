use super::*;
use crate::storage::{
    PORTABLE_DATA_DIRECTORY_NAME, PORTABLE_MARKER_FILE_NAME, application_root_for_executable,
};
use tempfile::tempdir;

#[test]
fn a_folder_without_the_portable_marker_keeps_the_platform_layout() {
    let directory = tempdir().expect("temporary directory");
    let executable = directory.path().join("bongocat-app.exe");

    assert_eq!(
        application_root_for_executable(&executable, BuildEnvironment::Production),
        None
    );
}

#[test]
fn the_portable_marker_moves_production_data_beside_the_executable() {
    let directory = tempdir().expect("temporary directory");
    std::fs::write(
        directory.path().join(PORTABLE_MARKER_FILE_NAME),
        b"portable\n",
    )
    .expect("portable marker");
    let executable = directory.path().join("bongocat-app.exe");

    let layout = application_root_for_executable(&executable, BuildEnvironment::Production)
        .expect("portable layout");
    let data = directory.path().join(PORTABLE_DATA_DIRECTORY_NAME);
    assert_eq!(layout.root, data.join("production"));
    assert_eq!(layout.config, data.join("production/config.json"));
    assert_eq!(layout.models, data.join("production/models"));
    assert_eq!(layout.logs, data.join("production/logs"));
    assert_eq!(layout.updates, data.join("production/updates"));
}
