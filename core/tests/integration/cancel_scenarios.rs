//! Cancelling a mutation stuck in a program jj-lib runs: a signer waiting on
//! a prompt, a `git push` the remote never answers. The cancel has to come
//! back quickly as `Cancelled`, write no operation, and leave nothing of the
//! program running, locally and through `diffui-serve` alike.
//!
//! The stuck program is a loop that appends to a heartbeat file, so "nothing
//! left running" is checked the same way on every platform: the file stops
//! growing.

use crate::harness;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use diffui_core::repo::{Command, JobId, Payload};
use diffui_core::{FetchTarget, MutationOp, PushAllow, PushRequest, PushTarget, RevisionSelection};
use harness::{TestRepo, scratch_repo};

/// How long a cancel may take to come back: the shim looks every 50ms, and a
/// killed git or signer then has to be noticed by jj-lib and unwound.
const PROMPT: Duration = Duration::from_secs(10);

/// Point jj-lib's git and signer at the test build of the shim.
fn enable_shim() {
    diffui_core::job_shim::enable(PathBuf::from(env!("CARGO_BIN_EXE_diffui-job-shim")));
}

/// A scratch repo with a bare remote `origin` and `config` as its repo
/// config. Returns the root and the remote.
pub(crate) fn setup(test: &str, config: &str) -> Option<(PathBuf, PathBuf)> {
    if !harness::git_available() {
        eprintln!("skipping: the git CLI is not on PATH");
        return None;
    }
    enable_shim();
    let root = scratch_repo(test);
    let remote = std::env::temp_dir().join(format!("diffui-actor-{test}-remote.git"));
    harness::init_git_remote(&root, "origin", &remote);
    std::fs::write(harness::repo_dir(&root).join("config.toml"), config)
        .expect("write repo config");
    Some((root, remote))
}

/// A commit under bookmark `feature`, ready to push. Returns the commit.
pub(crate) fn prepare(repo: &mut TestRepo) -> String {
    harness::commit_file(repo, "a.txt", "first\n", "first");
    let rows = repo.graph("@-");
    let first = rows[0].summary.commit_id.clone();
    repo.mutate(MutationOp::CreateBookmark {
        name: "feature".to_owned(),
        to: RevisionSelection::Commit(first.clone()),
    })
    .expect("create bookmark");
    first
}

pub(crate) fn push_feature() -> MutationOp {
    MutationOp::Push(PushRequest {
        remote: "origin".to_owned(),
        targets: vec![PushTarget::Bookmark("feature".into())],
        allow: PushAllow::default(),
        confirm: false,
    })
}

pub(crate) fn heartbeat_size(heartbeat: &Path) -> u64 {
    std::fs::metadata(heartbeat).map_or(0, |meta| meta.len())
}

pub(crate) fn mutate(op: MutationOp) -> impl FnOnce(JobId) -> Command {
    move |job| Command::Mutate {
        job,
        op,
        allow_immutable: false,
        seen_op: None,
        seen_wc: None,
    }
}

/// Start `command`, wait for the stuck program to beat, cancel, and check the
/// cancel came back promptly, wrote no operation and killed the program.
fn cancel_while_stuck(
    repo: &mut TestRepo,
    command: impl FnOnce(JobId) -> Command,
    heartbeat: &Path,
) {
    let ops = harness::operation_log(&repo.root).len();
    let job = repo.send(command);
    let started = Instant::now();
    while heartbeat_size(heartbeat) == 0 {
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "the stuck program never started"
        );
        let ended = repo.try_wait_for(Duration::from_millis(50), |payload| {
            payload.job() == Some(job) && payload.is_terminal()
        });
        assert!(
            ended.is_none(),
            "the mutation ended before it got stuck: {ended:?}"
        );
    }

    let cancelled = Instant::now();
    repo.handle.send(Command::Cancel { job });
    let events = repo.drain(job);
    assert!(
        cancelled.elapsed() < PROMPT,
        "the cancel took {:?}",
        cancelled.elapsed()
    );
    assert!(
        matches!(events.last(), Some(Payload::Cancelled { .. })),
        "a cancelled mutation reports Cancelled: {events:?}"
    );
    assert_eq!(
        harness::operation_log(&repo.root).len(),
        ops,
        "a cancel before the commit writes no operation"
    );

    // Give a survivor time to beat again.
    std::thread::sleep(Duration::from_millis(500));
    let size = heartbeat_size(heartbeat);
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(
        heartbeat_size(heartbeat),
        size,
        "the stuck program is still running after the cancel"
    );
}

/// A signer that never answers: it beats into `heartbeat` until killed. The
/// repo config signs every commit a push picks with it.
fn stuck_signer_config(test: &str) -> (String, PathBuf) {
    let dir = std::env::temp_dir().join(format!("diffui-actor-{test}-signer"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create signer dir");
    let heartbeat = dir.join("heartbeat");
    #[cfg(windows)]
    let program = {
        let program = dir.join("sign.cmd");
        std::fs::write(
            &program,
            format!(
                "@echo off\r\n:loop\r\necho beat>> \"{}\"\r\nping -n 2 127.0.0.1 >nul\r\ngoto loop\r\n",
                heartbeat.display()
            ),
        )
        .expect("write signer");
        program
    };
    #[cfg(unix)]
    let program = {
        use std::os::unix::fs::PermissionsExt as _;
        let program = dir.join("sign.sh");
        std::fs::write(
            &program,
            format!(
                "#!/bin/sh\nwhile :; do echo beat >> '{}'; sleep 0.2; done\n",
                heartbeat.display()
            ),
        )
        .expect("write signer");
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))
            .expect("make signer executable");
        program
    };
    let program = program.to_string_lossy().replace('\\', "/");
    let config = format!(
        "[revsets]\ngit-sign-on-push = \"~signed() & mine()\"\n\
         [signing]\nbehavior = \"keep\"\nbackend = \"ssh\"\nkey = \"ssh-ed25519 AAAAtest\"\n\
         [signing.backends.ssh]\nprogram = \"{program}\"\n"
    );
    (config, heartbeat)
}

/// Make `origin` a remote that never answers a push.
pub(crate) fn stall_receive_pack(root: &Path, test: &str) -> PathBuf {
    stall_remote(root, test, "remote.origin.receivepack")
}

/// Make `origin` a remote that never answers a fetch.
fn stall_upload_pack(root: &Path, test: &str) -> PathBuf {
    stall_remote(root, test, "remote.origin.uploadpack")
}

/// git runs `key`'s command in place of `git-receive-pack` (or
/// `git-upload-pack`), through a shell, with the remote's path appended: a
/// function swallows it, then beats until killed.
fn stall_remote(root: &Path, test: &str, key: &str) -> PathBuf {
    let heartbeat = std::env::temp_dir().join(format!("diffui-actor-{test}-heartbeat"));
    let _ = std::fs::remove_file(&heartbeat);
    let beat = heartbeat.to_string_lossy().replace('\\', "/");
    let git_dir = harness::repo_dir(root).join("store").join("git");
    harness::run_git(
        root,
        &[
            "--git-dir",
            &git_dir.to_string_lossy(),
            "config",
            key,
            &format!("stall() {{ while :; do echo beat >> '{beat}'; sleep 0.2; done; }}; stall"),
        ],
    );
    heartbeat
}

#[test]
fn cancelling_a_stuck_signer_stops_it_and_writes_nothing() {
    let test = "cancel-signer";
    let (config, heartbeat) = stuck_signer_config(test);
    let Some((root, remote)) = setup(test, &config) else {
        return;
    };
    let mut repo = TestRepo::open(&root);
    let first = prepare(&mut repo);
    cancel_while_stuck(&mut repo, mutate(push_feature()), &heartbeat);
    assert!(
        harness::run_git(&remote, &["for-each-ref", "refs/heads/feature"])
            .trim()
            .is_empty(),
        "nothing reached the remote"
    );
    assert_eq!(repo.graph("feature")[0].summary.commit_id, first);
}

#[test]
fn cancelling_a_stuck_push_stops_git_and_writes_nothing() {
    let test = "cancel-push";
    let Some((root, _remote)) = setup(test, "") else {
        return;
    };
    let heartbeat = stall_receive_pack(&root, test);
    let mut repo = TestRepo::open(&root);
    prepare(&mut repo);
    cancel_while_stuck(&mut repo, mutate(push_feature()), &heartbeat);
    // The push never landed, so nothing local says it did: the bookmark is
    // still untracked, with no remote position recorded.
    let events = repo.run(|job| Command::LoadGraph {
        job,
        revset: "all()".to_owned(),
    });
    let tail = events
        .into_iter()
        .find_map(|payload| match payload {
            Payload::GraphLoaded { tail, .. } => Some(tail),
            _ => None,
        })
        .expect("graph load produced no tail");
    let entry = tail.bookmarks.entry("feature").expect("bookmark exists");
    assert!(!entry.tracks("origin"), "a cancelled push records nothing");
}

#[test]
fn cancelling_a_stuck_fetch_stops_git_and_writes_nothing() {
    let test = "cancel-fetch";
    let Some((root, _remote)) = setup(test, "") else {
        return;
    };
    let heartbeat = stall_upload_pack(&root, test);
    let mut repo = TestRepo::open(&root);
    cancel_while_stuck(
        &mut repo,
        |job| Command::Fetch {
            job,
            target: FetchTarget::Default,
        },
        &heartbeat,
    );
}

#[test]
fn cancelling_a_stuck_signer_works_through_the_server() {
    let test = "cancel-signer-remote";
    let (config, heartbeat) = stuck_signer_config(test);
    let Some((root, _remote)) = setup(test, &config) else {
        return;
    };
    let (mut repo, _host) = TestRepo::remote(&root);
    prepare(&mut repo);
    cancel_while_stuck(&mut repo, mutate(push_feature()), &heartbeat);
}
