//! Reads alongside writes: the jj actor answers reads on one lane while its
//! writer lane waits on a push, and keeps the writers themselves in order.
//!
//! The push waits on a remote that never answers (or answers once a gate
//! file appears), from [`crate::cancel_scenarios`].

use crate::cancel_scenarios::{
    heartbeat_size, mutate, prepare, push_feature, setup, stall_receive_pack,
};
use crate::harness;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use diffui_core::repo::{Command, JobId, Payload};
use diffui_core::{MutationOp, RevisionSelection};
use harness::TestRepo;

/// How long a read may take while a push is stuck: it shouldn't wait on the
/// push at all, so this only absorbs a slow machine.
const READ: Duration = Duration::from_secs(10);

/// Send a push to a remote that never answers, and wait until git is stuck
/// on it. Returns the push's job.
fn stuck_push(repo: &mut TestRepo, heartbeat: &Path) -> JobId {
    let push = repo.send(mutate(push_feature()));
    let started = Instant::now();
    while heartbeat_size(heartbeat) == 0 {
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "the push never reached the remote"
        );
        let ended = repo.try_wait_for(Duration::from_millis(50), |payload| {
            payload.job() == Some(push) && payload.is_terminal()
        });
        assert!(ended.is_none(), "the push ended early: {ended:?}");
    }
    push
}

/// `job`'s terminal event, if it comes within `patience`.
fn ended_within(repo: &mut TestRepo, job: JobId, patience: Duration) -> Option<Payload> {
    repo.try_wait_for(patience, |payload| {
        payload.job() == Some(job) && payload.is_terminal()
    })
}

fn cancel(repo: &mut TestRepo, job: JobId) -> Vec<Payload> {
    repo.handle.send(Command::Cancel { job });
    repo.drain(job)
}

#[test]
fn a_diff_answers_while_a_push_waits_on_the_remote() {
    let test = "concurrent-read-during-push";
    let Some((root, _remote)) = setup(test, "") else {
        return;
    };
    let heartbeat = stall_receive_pack(&root, test);
    let mut repo = TestRepo::open(&root);
    let first = prepare(&mut repo);
    let push = stuck_push(&mut repo, &heartbeat);

    let diff = repo.send(|job| Command::LoadDiff {
        job,
        revision: RevisionSelection::Commit(first.clone()),
        base: diffui_core::DiffBase::Parents,
        expand: Vec::new(),
    });
    let details = repo.send(|job| Command::RevisionDetails {
        job,
        revision: RevisionSelection::Commit(first.clone()),
    });
    assert!(
        matches!(
            ended_within(&mut repo, diff, READ),
            Some(Payload::DiffLoaded { .. })
        ),
        "the diff waited on the push"
    );
    assert!(
        matches!(
            ended_within(&mut repo, details, READ),
            Some(Payload::DetailsLoaded { .. })
        ),
        "the details waited on the push"
    );
    assert!(
        ended_within(&mut repo, push, Duration::ZERO).is_none(),
        "the push is still waiting"
    );

    let events = cancel(&mut repo, push);
    assert!(matches!(events.last(), Some(Payload::Cancelled { .. })));
}

#[test]
fn writers_sent_during_a_push_run_after_it_in_order() {
    let test = "concurrent-writers-queue";
    let Some((root, _remote)) = setup(test, "") else {
        return;
    };
    let heartbeat = stall_receive_pack(&root, test);
    let mut repo = TestRepo::open(&root);
    prepare(&mut repo);
    let ops = harness::operation_log(&root).len();
    let push = stuck_push(&mut repo, &heartbeat);

    let new = repo.send(mutate(MutationOp::New {
        parent: RevisionSelection::WorkingCopy,
    }));
    let snapshot = repo.send(|job| Command::Snapshot {
        job,
        origin: diffui_core::RefreshOrigin::Focus,
        disk: diffui_core::DiskSync::Fold,
    });
    assert!(
        ended_within(&mut repo, new, Duration::from_secs(1)).is_none(),
        "a mutation ran alongside the push"
    );

    cancel(&mut repo, push);
    let new_events = repo.drain(new);
    assert!(
        matches!(new_events.last(), Some(Payload::MutationDone { .. })),
        "{new_events:?}"
    );
    let snapshot_events = repo.drain(snapshot);
    assert!(
        matches!(snapshot_events.last(), Some(Payload::SnapshotDone { .. })),
        "{snapshot_events:?}"
    );
    let log = harness::operation_log(&root);
    assert_eq!(log.len(), ops + 1, "just the new commit: {log:?}");
    assert!(
        !log.iter()
            .any(|(description, _)| description.contains("reconcile")),
        "the writers forked the operation log: {log:?}"
    );
}

#[test]
fn a_cancel_reaches_a_writer_queued_behind_a_push() {
    let test = "concurrent-cancel-queued";
    let Some((root, _remote)) = setup(test, "") else {
        return;
    };
    let heartbeat = stall_receive_pack(&root, test);
    let mut repo = TestRepo::open(&root);
    let first = prepare(&mut repo);
    let ops = harness::operation_log(&root).len();
    let push = stuck_push(&mut repo, &heartbeat);

    let queued = repo.send(mutate(MutationOp::New {
        parent: RevisionSelection::WorkingCopy,
    }));
    // A read sent after the queued writer starts, and ends, before it.
    let read = repo.send(|job| Command::RevisionDetails {
        job,
        revision: RevisionSelection::Commit(first),
    });
    assert!(ended_within(&mut repo, read, READ).is_some());

    let events = cancel(&mut repo, queued);
    assert!(
        matches!(events.last(), Some(Payload::Cancelled { .. })),
        "a writer cancelled while queued never runs: {events:?}"
    );
    cancel(&mut repo, push);
    assert_eq!(harness::operation_log(&root).len(), ops);
}

/// Make `origin` answer a push once `gate` exists: until then it waits, as a
/// slow network would.
fn gated_receive_pack(root: &Path, test: &str) -> PathBuf {
    let gate = std::env::temp_dir().join(format!("diffui-actor-{test}-gate"));
    let _ = std::fs::remove_file(&gate);
    let path = gate.to_string_lossy().replace('\\', "/");
    let git_dir = harness::repo_dir(root).join("store").join("git");
    harness::run_git(
        root,
        &[
            "--git-dir",
            &git_dir.to_string_lossy(),
            "config",
            "remote.origin.receivepack",
            &format!(
                "gated() {{ while [ ! -f '{path}' ]; do sleep 0.1; done; git receive-pack \"$1\"; }}; gated"
            ),
        ],
    );
    gate
}

/// The push's own operation reaches the frontend through its `MutationDone`,
/// not as an `OpHeadChanged`, even when reads load it while the push is still
/// finishing and the watcher sees it written.
#[test]
fn a_push_is_not_announced_as_someone_elses_operation() {
    let test = "concurrent-push-announce";
    let Some((root, _remote)) = setup(test, "") else {
        return;
    };
    let gate = gated_receive_pack(&root, test);
    let mut repo = TestRepo::open(&root);
    let first = prepare(&mut repo);

    let push = repo.send(mutate(push_feature()));
    std::thread::sleep(Duration::from_millis(500));
    std::fs::write(&gate, "").expect("open the gate");
    for _ in 0..20 {
        repo.send(|job| Command::RevisionDetails {
            job,
            revision: RevisionSelection::Commit(first.clone()),
        });
    }
    let events = repo.drain(push);
    let Some(Payload::MutationDone { outcome, .. }) = events.last() else {
        panic!("the push failed: {events:?}");
    };
    let own = outcome.operation_id.clone().expect("the push wrote an op");

    // Give the watcher time to report the write.
    let announced = repo.try_wait_for(
        Duration::from_secs(3),
        |payload| matches!(payload, Payload::OpHeadChanged { fingerprint } if *fingerprint == own),
    );
    let early = repo.parked().iter().any(|event| {
        matches!(&event.payload, Payload::OpHeadChanged { fingerprint } if *fingerprint == own)
    });
    assert!(
        announced.is_none() && !early,
        "the push's own operation was announced as an external one"
    );
}
