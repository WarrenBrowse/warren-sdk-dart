//! The daemon's state directory, where its clients keep their anchors.
//!
//! The app configures a new client at every connect, and the daemon ends with
//! its owner connection, so what those clients learn must outlive the
//! process: the anchor generation they reached along a succession chain, and
//! the `/v3` routes they verified a document from. Kept in memory only, a
//! restarted daemon would take a `404` on such a route as a reason to read its
//! legacy route again, the downgrade the sticky rule exists to refuse.
//!
//! The directory is private to the daemon's account, root in production:
//! created with mode 0700 when missing, refused when its last component is a
//! link, when another account owns it, or when group or others hold any bit
//! on it, because an account that can rewrite or remove the store can clear
//! those marks. It is judged by what `fstat` reports for the descriptor
//! opened without following a link. The store then opens its files by path
//! for the daemon's whole life, so every directory above it must be one no
//! other account can rearrange ([`socket_dir_is_trusted`]), or that account
//! could rename the judged directory away and put its own in its place: the
//! platform defaults (`/var/lib`, `/Library/Application Support`) are root's,
//! and a directory given on the command line is held to the same rule.

use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use warren_sdk::{AnchorStore, FileAnchorStore};

use crate::control_socket::{file_type, fstat, mode_bits, open_dir, socket_dir_is_trusted};

/// The state directory when none is given: the platform's place for a
/// system service's own state.
#[cfg(target_os = "macos")]
pub const DEFAULT_STATE_DIR: &str = "/Library/Application Support/Warren";
/// The state directory when none is given: the platform's place for a
/// system service's own state, named after the daemon as its socket
/// directory is (`/var/lib/warren` is the exit node's).
#[cfg(not(target_os = "macos"))]
pub const DEFAULT_STATE_DIR: &str = "/var/lib/warrend";

/// The file in the state directory that keeps the succession statements the
/// clients' anchors were followed along, with the `/v3` routes they verified
/// a document from beside it (`anchors.v3-seen`): the name the Flutter
/// bridge and the engine's own FFI use in theirs.
pub const ANCHORS_FILE: &str = "anchors";

/// The file beside [`ANCHORS_FILE`] that keeps the `/v3` routes the clients
/// verified a document from, the name the SDK's store gives it.
#[cfg(test)]
pub const MARKS_FILE: &str = "anchors.v3-seen";

/// Opens the anchor store in `dir`, creating `dir` with mode 0700 when it is
/// missing, for a daemon running as `euid`.
///
/// # Errors
///
/// A directory above `dir` another account can rearrange; `dir` cannot be
/// created or opened, is a link, is not [private](state_dir_is_private) to
/// `euid`, or does not hold the store (an anchor file it cannot read, a
/// directory that takes no file). The daemon then refuses to start: started
/// on a store in memory, it would forget its marks at its next restart. A
/// marks file (`anchors.v3-seen`) that is damaged, empty or cannot be read
/// stops nothing: the SDK's store heals it to every `/v3` document route
/// marked and rewrites it in that form, which drops no mark it held.
pub fn claim_anchor_store(dir: &Path, euid: u32) -> Result<Arc<dyn AnchorStore>> {
    let dir = &held_path(dir, euid)?;
    create_dir_if_missing(dir)?;
    let opened =
        open_dir(dir).with_context(|| format!("opening the state directory {}", dir.display()))?;
    let meta = fstat(&opened)?;
    anyhow::ensure!(
        state_dir_is_private(
            file_type(&meta) == libc::S_IFDIR,
            meta.st_uid,
            mode_bits(&meta),
            euid
        ),
        "refusing the state directory {}: it must be a directory owned by this account that \
         no other account can open (mode 0700)",
        dir.display()
    );
    let store = FileAnchorStore::new(dir.join(ANCHORS_FILE)).with_context(|| {
        format!(
            "the state directory {} cannot hold the anchor store",
            dir.display()
        )
    })?;
    Ok(Arc::new(store))
}

/// Whether a directory may hold the daemon's state: a real directory owned
/// by the daemon's own account on which group and others hold no bit.
pub fn state_dir_is_private(is_dir: bool, owner: u32, mode: u32, euid: u32) -> bool {
    const GROUP_OR_OTHER: u32 = 0o077;
    is_dir && owner == euid && mode & GROUP_OR_OTHER == 0
}

/// `dir` with the directory above it resolved to its real path, once every
/// directory from `/` down to that one is a real directory no other account
/// can rearrange ([`socket_dir_is_trusted`]: owned by root or by `euid`, and
/// not writable by group or others unless sticky).
fn held_path(dir: &Path, euid: u32) -> Result<PathBuf> {
    let name = dir
        .file_name()
        .with_context(|| format!("the state directory {} names no directory", dir.display()))?;
    let parent = match dir.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let parent = parent
        .canonicalize()
        .with_context(|| format!("resolving the directory above {}", dir.display()))?;
    for ancestor in parent.ancestors() {
        let meta = std::fs::symlink_metadata(ancestor)
            .with_context(|| format!("inspecting {}", ancestor.display()))?;
        anyhow::ensure!(
            socket_dir_is_trusted(meta.is_dir(), meta.uid(), meta.mode(), euid),
            "refusing the state directory {}: {} is not a directory owned by root or by this \
             account that no other account can write to",
            dir.display(),
            ancestor.display()
        );
    }
    Ok(parent.join(name))
}

fn create_dir_if_missing(dir: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;

    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("creating the state directory {}", dir.display()))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    fn euid() -> u32 {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() }
    }

    /// A fresh private directory for one test, removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "warrend-state-{tag}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&dir).expect("scratch dir");
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).expect("chmod");
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_missing_state_directory_is_created_private_to_the_daemon() {
        let scratch = Scratch::new("create");
        let dir = scratch.0.join("state");

        let claimed = claim_anchor_store(&dir, euid());

        assert!(claimed.is_ok(), "{:?}", claimed.err());
        let meta = std::fs::symlink_metadata(&dir).expect("created");
        assert!(meta.is_dir());
        assert_eq!(meta.uid(), euid());
        assert_eq!(format!("{:o}", meta.permissions().mode() & 0o7777), "700");
    }

    #[test]
    fn a_state_directory_other_accounts_can_open_is_refused() {
        let scratch = Scratch::new("open");
        let dir = scratch.0.join("state");
        std::fs::create_dir(&dir).expect("state dir");

        for mode in [0o755, 0o710, 0o701] {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).expect("chmod");
            assert!(
                claim_anchor_store(&dir, euid()).is_err(),
                "mode {mode:o} was taken for private"
            );
        }
    }

    #[test]
    fn a_state_directory_of_another_account_is_refused() {
        // Judged on the rule itself: an unprivileged test cannot give a
        // directory to another account, and one this account owns under
        // directories another account owns fails on those first.
        let (me, other) = (euid(), euid().wrapping_add(1));

        assert!(state_dir_is_private(true, me, 0o700, me));
        assert!(!state_dir_is_private(true, other, 0o700, me));
        assert!(
            !state_dir_is_private(true, 0, 0o700, other),
            "root's directory is not a private one of another account"
        );
        assert!(
            !state_dir_is_private(false, me, 0o700, me),
            "not a directory"
        );
    }

    #[test]
    fn a_state_directory_under_one_other_accounts_can_rearrange_is_refused() {
        let scratch = Scratch::new("parent");
        let shared = scratch.0.join("shared");
        std::fs::create_dir(&shared).expect("shared dir");
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o777)).expect("chmod");
        let dir = shared.join("state");

        assert!(claim_anchor_store(&dir, euid()).is_err());
        assert!(
            std::fs::symlink_metadata(&dir).is_err(),
            "the daemon created its state where another account can swap it"
        );

        // Sticky, like `/tmp`: no other account can rename what this one owns.
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o1777)).expect("chmod");
        let claimed = claim_anchor_store(&dir, euid());
        assert!(claimed.is_ok(), "{:?}", claimed.err());
    }

    #[test]
    fn a_file_in_place_of_the_state_directory_is_refused() {
        let scratch = Scratch::new("file");
        let dir = scratch.0.join("state");
        std::fs::write(&dir, "not a directory").expect("a file in the directory's place");

        assert!(claim_anchor_store(&dir, euid()).is_err());
    }

    #[test]
    fn a_link_in_place_of_the_state_directory_is_refused() {
        let scratch = Scratch::new("link");
        let target = scratch.0.join("elsewhere");
        std::fs::create_dir(&target).expect("target dir");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).expect("chmod");
        let dir = scratch.0.join("state");
        std::os::unix::fs::symlink(&target, &dir).expect("symlink");

        assert!(claim_anchor_store(&dir, euid()).is_err());
        assert!(
            std::fs::read_dir(&target).expect("target").next().is_none(),
            "the daemon wrote through the link"
        );
    }

    #[test]
    fn a_state_directory_whose_anchor_file_cannot_be_read_is_refused() {
        let scratch = Scratch::new("unreadable");
        let dir = scratch.0.join("state");
        std::fs::create_dir(&dir).expect("state dir");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).expect("chmod");
        std::fs::create_dir(dir.join(ANCHORS_FILE)).expect("a directory in the file's place");

        let Err(error) = claim_anchor_store(&dir, euid()) else {
            panic!("an unreadable anchor file was taken for no chain");
        };
        let message = format!("{error:#}");
        assert!(
            message.contains("cannot hold the anchor store"),
            "{message}"
        );
    }

    #[test]
    fn a_state_directory_whose_marks_file_is_damaged_heals_to_every_route_marked() {
        for how in ["unparsable", "another shape", "zero-length", "unreadable"] {
            let scratch = Scratch::new("marks");
            let dir = scratch.0.join("state");
            std::fs::create_dir(&dir).expect("state dir");
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).expect("chmod");
            let marks = dir.join(MARKS_FILE);
            match how {
                "unparsable" => std::fs::write(&marks, "not the marks"),
                "another shape" => std::fs::write(&marks, r#"{"beta":"/v3/exits"}"#),
                "zero-length" => std::fs::write(&marks, ""),
                _ => std::fs::write(&marks, "not the marks").and_then(|()| {
                    std::fs::set_permissions(&marks, std::fs::Permissions::from_mode(0o000))
                }),
            }
            .expect("a damaged marks file");

            let claimed = claim_anchor_store(&dir, euid());

            let anchors = match claimed {
                Ok(anchors) => anchors,
                Err(error) => panic!("{how}: the daemon refused its state: {error:#}"),
            };
            assert!(anchors.load_seen("any scope").is_all(), "{how}");
            let rewritten: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&marks).expect("rewritten"))
                    .unwrap_or_else(|e| panic!("{how}: the healed file does not parse: {e}"));
            assert_eq!(
                rewritten,
                serde_json::json!({ "all_routes_marked": true }),
                "{how}"
            );
        }
    }
}
