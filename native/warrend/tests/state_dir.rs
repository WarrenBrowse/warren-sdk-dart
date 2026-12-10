//! The daemon's state directory, where its clients keep their anchors and the
//! `/v3` routes they verified a document from across restarts. Another
//! account that can open it could clear those marks, so the daemon keeps it
//! private to its own account or does not start.

mod common;

use std::os::unix::fs::{MetadataExt, PermissionsExt};

use common::{
    default_state_dir, scratch_dir, set_mode, spawn_daemon, stop, wait_for_exit,
    wait_for_listening, Launch,
};

#[test]
fn the_daemon_creates_its_state_directory_private_to_its_account() {
    let dir = scratch_dir("state-create");
    let socket = dir.join("d.sock");

    // Even a launcher that masks nothing gets a private directory.
    let mut daemon = spawn_daemon(
        &socket,
        Launch {
            umask: Some(0),
            ..Launch::default()
        },
    );
    let listening = wait_for_listening(&mut daemon);
    let meta = std::fs::symlink_metadata(default_state_dir(&socket));
    stop(&mut daemon);
    std::fs::remove_dir_all(&dir).ok();

    assert!(listening, "the daemon never announced its socket");
    let meta = meta.expect("the state directory was created");
    assert!(meta.is_dir());
    // SAFETY: geteuid has no preconditions.
    assert_eq!(meta.uid(), unsafe { libc::geteuid() });
    assert_eq!(format!("{:o}", meta.permissions().mode() & 0o7777), "700");
}

#[test]
fn the_daemon_refuses_a_state_directory_other_accounts_can_open() {
    let dir = scratch_dir("state-open");
    let socket = dir.join("d.sock");
    let state = default_state_dir(&socket);
    std::fs::create_dir(&state).expect("state dir");
    set_mode(&state, 0o755);

    let mut daemon = spawn_daemon(&socket, Launch::default());
    let status = wait_for_exit(&mut daemon);
    let bound = std::fs::symlink_metadata(&socket).is_ok();
    std::fs::remove_dir_all(&dir).ok();

    assert!(
        status.is_some_and(|status| !status.success()),
        "the daemon must refuse to start: {status:?}"
    );
    assert!(!bound, "the daemon served a socket over a shared state");
}

#[test]
fn the_daemon_starts_over_a_damaged_marks_file_and_heals_it_to_every_route_marked() {
    let dir = scratch_dir("state-marks");
    let socket = dir.join("d.sock");
    let state = default_state_dir(&socket);
    std::fs::create_dir(&state).expect("state dir");
    set_mode(&state, 0o700);
    let marks = state.join("anchors.v3-seen");
    std::fs::write(&marks, "not the marks").expect("damaged marks");

    let mut daemon = spawn_daemon(&socket, Launch::default());
    let listening = wait_for_listening(&mut daemon);
    let healed = std::fs::read(&marks);
    stop(&mut daemon);
    std::fs::remove_dir_all(&dir).ok();

    assert!(listening, "the daemon refused to start over damaged marks");
    let healed: serde_json::Value =
        serde_json::from_slice(&healed.expect("the marks file")).expect("the healed file parses");
    assert_eq!(healed, serde_json::json!({ "all_routes_marked": true }));
}
