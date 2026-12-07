//! The jj backend, split by concern: config layering ([`settings`]), the
//! working-copy lock prologue ([`workspace`]), the revset walk ([`walk`]),
//! diffs ([`diff`]), source browsing ([`browse`]), history mutation
//! ([`mutate`]), draft simulation ([`preview`]), git remotes ([`remote`]) and
//! typed revsets ([`revset`]).
//!
//! jj-lib's stores and workspaces are `!Send`, so everything below runs on the
//! repository actor's own thread ([`crate::repo`]) under a current-thread
//! runtime — that thread is the only place a `Workspace` is ever held.

pub(crate) mod browse;
pub(crate) mod colocate;
pub(crate) mod diff;
pub(crate) mod fetch;
pub(crate) mod history;
pub(crate) mod interrupt;
pub(crate) mod large_diff;
pub(crate) mod mutate;
pub(crate) mod op_args;
pub(crate) mod partial;
pub(crate) mod preview;
pub(crate) mod push;
pub(crate) mod remote;
pub(crate) mod resolve;
pub(crate) mod revops;
pub(crate) mod revset;
pub(crate) mod search;
pub(crate) mod settings;
pub(crate) mod undo;
pub(crate) mod walk;
pub(crate) mod workspace;

pub use push::validate_bookmark_name;
pub use undo::is_push_description;
pub use walk::jj_log_revset;
/// Driving the walk from outside the actor, against a workspace it opens
/// itself, is only ever the `track-alloc` memory profile: everything in the app
/// goes through [`walk_jj_with_repo`] on the repo the actor already holds.
#[cfg(feature = "track-alloc")]
pub use walk::walk_jj_commits;
pub use workspace::read_jj_op_head;

pub(crate) use browse::{list_jj_source_tree, read_jj_file_pair, read_jj_source_file};
pub(crate) use diff::{DiffOptions, DiffSides, diff_jj, jj_revision_details};
pub(crate) use fetch::fetch_jj;
pub(crate) use interrupt::{Interrupt, is_cancelled};
pub(crate) use mutate::{ImmutableRewriteError, apply_mutation, check_bookmark_move_backwards};
pub(crate) use preview::preview_at_operation;
pub(crate) use resolve::{conflict_files, conflict_text, prepare_merge_tool};
pub(crate) use walk::{WorkspaceView, compute_jj_empty_status, walk_jj_with_repo};
pub(crate) use workspace::{
    SnapshotContext, load_workspace, read_op_heads, resolve_revision, snapshot_working_copy,
};

/// What of jj-lib may cross threads, which the repository actor's lanes rely
/// on: a repo pinned at an operation and the settings travel between them;
/// a workspace may move to the thread that owns it but is never shared.
/// Transactions and most of jj-lib's futures can't cross at all, which is why
/// each lane runs its own current-thread runtime.
#[cfg(test)]
mod thread_safety {
    fn send_sync<T: Send + Sync>() {}
    fn send<T: Send>() {}

    #[test]
    fn jj_types_cross_threads() {
        send_sync::<jj_lib::repo::ReadonlyRepo>();
        send_sync::<std::sync::Arc<jj_lib::repo::ReadonlyRepo>>();
        send_sync::<jj_lib::repo::RepoLoader>();
        send_sync::<jj_lib::settings::UserSettings>();
        send::<jj_lib::workspace::Workspace>();
    }
}
