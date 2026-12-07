//! One owner per open repository.
//!
//! Every backend operation used to be a free function over a path that loaded
//! the settings, loaded the workspace, loaded the repo at head, did its thing
//! and dropped all three. Nothing owned the repository, so everything that
//! *needs* an owner — serializing mutations, deduping external operations,
//! cancelling superseded work — lived in the frontend.
//!
//! A [`RepoActor`] owns it instead: the workspaces, the repo at head, and (for
//! jj) a dedicated thread with a current-thread runtime, because jj-lib's types
//! are not `Send`. It takes [`Command`]s and emits [`Event`]s, and it is the
//! only thing that ever takes the working-copy lock. Mutations serialize
//! because it is single-threaded; a fetch can no longer race one.
//!
//! [`open`] spawns the actor and hands back its event stream; the actor's life
//! is that stream's life, so the frontend can key it on a subscription and let
//! the last tab closing take the actor with it.

pub(crate) mod cancel;
mod diff_actor;
mod git_actor;
mod jj_actor;
mod pr_actor;
pub mod protocol;
mod remote_actor;

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};

use futures::Stream;
use tokio::sync::mpsc;

pub use cancel::CancelFlag;
use cancel::{CancelRegistry, JobTicket};
pub use jj_actor::{canonical_selection, rewritten_targets};
pub use protocol::{
    Capabilities, Command, DiskState, DiskSync, Event, GraphTail, JobId, OpenSpec, Payload,
    PreviewRequest, RepoError, RepoId,
};

use crate::repository::{Repository, Vcs};
use crate::watcher::WatchBatch;

/// Feed watch events through the actor's command queue so they serialize with
/// repository operations and the watch ends when its actor shuts down.
fn watch(root: PathBuf, poke: mpsc::UnboundedSender<Envelope>) {
    let spawned = std::thread::Builder::new()
        .name("diffui-repo-watch".to_owned())
        .spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build()
            else {
                return;
            };
            runtime.block_on(async move {
                let mut watcher = match crate::watcher::RepoWatcher::start(&root) {
                    Ok(watcher) => watcher,
                    Err(error) => {
                        tracing::warn!(
                            root = %root.display(),
                            %error,
                            "filesystem watcher unavailable; auto-refresh is off for this repository"
                        );
                        return;
                    }
                };
                loop {
                    tokio::select! {
                        batch = watcher.next_batch() => match batch {
                            Some(batch) => {
                                if poke.send(Envelope::Watch(batch)).is_err() {
                                    return;
                                }
                            }
                            None => return,
                        },
                        () = poke.closed() => return,
                    }
                }
            });
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "failed to spawn the repository watcher thread");
    }
}

/// Run `work`, turning a panic inside it into the panic's message.
///
/// A panic used to unwind straight out of the actor and end it: the thread (or
/// task) died, the job in flight never got its terminal event, and every later
/// command was dropped on a closed channel, leaving the tab spinning forever.
/// The panic hook has already logged the backtrace by the time this returns.
pub(crate) async fn catch_panic<F: Future>(work: F) -> Result<F::Output, String> {
    use futures::FutureExt as _;
    std::panic::AssertUnwindSafe(work)
        .catch_unwind()
        .await
        .map_err(|payload| {
            payload
                .downcast_ref::<&str>()
                .map(|message| (*message).to_owned())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".to_owned())
        })
}

/// Run one command's job, the part every actor shares: answer `Cancelled`
/// without starting when a cancel got there first, and turn an error or a
/// panic into `Failed`. `ticket` is the one [`route_commands`] took for the
/// job (registered here when there is none). `work` gets it; dropping it ends
/// the job, so work that detaches onto a thread of its own moves the ticket
/// there and sends its own terminal event.
///
/// Returns whether `work` panicked, so an actor holding loaded state can drop
/// what the panic may have left half-updated.
pub(crate) async fn run_job<Fut>(
    jobs: &Jobs,
    job: JobId,
    ticket: Option<JobTicket>,
    span: tracing::Span,
    emit: impl Fn(Payload),
    work: impl FnOnce(JobTicket) -> Fut,
) -> bool
where
    Fut: Future<Output = Result<(), RepoError>>,
{
    use tracing::Instrument as _;
    let ticket = ticket.unwrap_or_else(|| JobTicket::begin(jobs, job));
    // A caller that supersedes its own work sends the cancel right behind the
    // replacement, so on a busy actor most superseded jobs are cancelled before
    // their turn. Running them anyway queued one full diff per row an arrow
    // key passed.
    if ticket.flag().is_cancelled() {
        drop(ticket);
        emit(Payload::Cancelled { job });
        return false;
    }
    match catch_panic(work(ticket)).instrument(span.clone()).await {
        Ok(Ok(())) => false,
        Ok(Err(error)) => {
            span.in_scope(|| tracing::warn!(%error, "command failed"));
            emit(Payload::Failed { job, error });
            false
        }
        Err(message) => {
            span.in_scope(|| tracing::error!("command panicked: {message}"));
            emit(Payload::Failed {
                job,
                error: RepoError::Crashed(message),
            });
            true
        }
    }
}

/// Test-only fault injection: make the next command an actor runs for a
/// repository panic, so the recovery path can be exercised end to end.
#[cfg(feature = "fault-injection")]
pub mod fault {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    static ARMED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

    /// Arm a panic for the next command run against `root`.
    pub fn panic_next_command(root: &Path) {
        ARMED.lock().unwrap().push(root.to_owned());
    }

    pub(crate) fn trip(root: &Path) {
        let mut armed = ARMED.lock().unwrap();
        if let Some(index) = armed.iter().position(|armed| armed == root) {
            armed.remove(index);
            drop(armed);
            panic!("injected fault for {}", root.display());
        }
    }
}

/// What travels down the command channel. `Watch` and `Shutdown` are the
/// actor's own control traffic and never leave this module — the protocol
/// proper is [`Command`].
pub(crate) enum Envelope {
    Run {
        repository: Repository,
        /// Boxed: a mutation's command is far larger than the control traffic.
        command: Box<Command>,
        /// The job's place in the cancel registry, taken by
        /// [`route_commands`] when it accepts the command. `None` until then.
        ticket: Option<JobTicket>,
    },
    Watch(WatchBatch),
    Shutdown,
}

/// The live cancel flags of one actor, shared between the future reading its
/// command channel and the one running its commands.
pub(crate) type Jobs = Arc<Mutex<CancelRegistry>>;

/// Read the command channel while the actor is busy running something.
///
/// A `Cancel` names a job that is, by definition, already running or already
/// queued. On one FIFO channel it would only be dequeued once that job had
/// finished, which is no cancellation at all — so cancels are applied here, as
/// they arrive, and everything else is forwarded in order to the dispatch loop.
///
/// Each job's ticket is taken here, as its command is accepted, and travels
/// with it. A cancel always comes in behind its command, so it finds the flag
/// live whether the job is running, still queued, or waiting its turn out of
/// order behind some other job.
///
/// `on_cancel` hears each cancel once its flag is up, for an actor that can
/// answer a job still in its queue without waiting for it to come up.
///
/// Returns when the command channel closes or the dispatch loop is gone, so
/// the two always end together.
pub(crate) async fn route_commands(
    mut commands: mpsc::UnboundedReceiver<Envelope>,
    work: mpsc::UnboundedSender<Envelope>,
    jobs: Jobs,
    mut on_cancel: impl FnMut(JobId),
) {
    while let Some(mut envelope) = commands.recv().await {
        if let Envelope::Run {
            command, ticket, ..
        } = &mut envelope
        {
            if let Command::Cancel { job } = command.as_ref() {
                if let Ok(mut jobs) = jobs.lock() {
                    jobs.cancel(*job);
                }
                on_cancel(*job);
                continue;
            }
            if let Some(job) = command.job() {
                *ticket = Some(JobTicket::begin(&jobs, job));
            }
        }
        let shutdown = matches!(envelope, Envelope::Shutdown);
        if work.send(envelope).is_err() || shutdown {
            return;
        }
    }
}

/// The command sender for one open repository. Cheap to clone; a tab holds one
/// for as long as it is open.
#[derive(Clone)]
pub struct RepoHandle {
    id: RepoId,
    repository: Repository,
    capabilities: Capabilities,
    tx: mpsc::UnboundedSender<Envelope>,
    remote: Option<Arc<RemoteRepository>>,
}

/// What the app knows about a repository on another machine, from the
/// server's answer to opening it.
#[derive(Debug)]
pub struct RemoteRepository {
    pub host: crate::remote::HostId,
    pub info: Arc<crate::remote::HostInfo>,
    /// The root, kind and scope there, and what the app can't read from
    /// here: jj's default revset and the git remotes.
    pub opened: crate::remote::Opened,
    /// Kept so the stream stays up while a tab holds the handle.
    pub link: crate::remote::HostLink,
}

impl std::fmt::Debug for RepoHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RepoHandle")
            .field("id", &self.id)
            .field("capabilities", &self.capabilities)
            .finish_non_exhaustive()
    }
}

impl RepoHandle {
    pub fn id(&self) -> &RepoId {
        &self.id
    }

    pub fn capabilities(&self) -> Capabilities {
        self.capabilities
    }

    /// The repository's root, kind and scope. For one on another machine
    /// ([`Self::remote`]) the root is a path *there*: nothing on this disk.
    pub fn repository(&self) -> &Repository {
        &self.repository
    }

    /// Where the repository is, when it isn't on this machine.
    pub fn remote(&self) -> Option<&RemoteRepository> {
        self.remote.as_deref()
    }

    /// The same actor, addressed with a different path scope. Two tabs can
    /// open one repository narrowed to different subdirectories; the scope
    /// rides on each command rather than being baked into the actor.
    pub fn with_scope(&self, scope: PathBuf) -> Self {
        let mut handle = self.clone();
        handle.repository.scope = scope;
        handle
    }

    /// Queue `command`. A send to a stopped actor is dropped: the actor only
    /// stops when its event stream is gone, so there is no one left to tell.
    pub fn send(&self, command: Command) {
        let _ = self.tx.send(Envelope::Run {
            repository: self.repository.clone(),
            command: Box::new(command),
            ticket: None,
        });
    }
}

/// The event stream of one open repository. Dropping it shuts the actor down —
/// which is the point of spawning the actor *inside* the frontend's
/// subscription: the last tab on a repository closing ends the subscription,
/// which ends the stream, which ends the actor.
pub struct RepoEvents {
    rx: mpsc::UnboundedReceiver<Event>,
    shutdown: mpsc::UnboundedSender<Envelope>,
}

impl Stream for RepoEvents {
    type Item = Event;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Event>> {
        self.rx.poll_recv(cx)
    }
}

impl Drop for RepoEvents {
    fn drop(&mut self) {
        let _ = self.shutdown.send(Envelope::Shutdown);
    }
}

/// The identity of one actor: the workspace root for a local repository, the
/// pull-request reference for a PR.
///
/// Per *workspace*, not per `.jj/repo`, so two workspaces of one repository get
/// an actor each. Sharing one would need the frontend's subscription keyed on
/// the repository rather than on what it opened, and a watcher per workspace
/// root instead of the one the actor starts with. They contend on nothing but
/// the operation store in the meantime, since jj's working-copy lock is per
/// workspace, so this costs a thread rather than correctness.
pub fn repo_id(spec: &OpenSpec) -> RepoId {
    match spec {
        OpenSpec::Local { root, .. } => RepoId(root.to_string_lossy().into_owned()),
        OpenSpec::ForgePr(pr) => RepoId(pr.key()),
        OpenSpec::Diff(input) => RepoId(input.key()),
        OpenSpec::Remote { host, path } => RepoId(format!("{host}:{path}")),
    }
}

/// The capabilities of a repository opened as `spec`, decided once here so no
/// call site has to ask "does this source support X" by downcasting.
fn capabilities_for(spec: &OpenSpec) -> Capabilities {
    match spec {
        OpenSpec::Local { root, .. } if is_jj(root) => Capabilities {
            graph: true,
            mutate: true,
            fetch: true,
            browse: true,
            details: true,
            compare: true,
            range_diff: true,
        },
        OpenSpec::Local { .. } => Capabilities {
            graph: true,
            fetch: true,
            ..Capabilities::default()
        },
        // A remote repository's come with the server's answer.
        OpenSpec::ForgePr(_) | OpenSpec::Diff(_) | OpenSpec::Remote { .. } => {
            Capabilities::default()
        }
    }
}

fn is_jj(root: &Path) -> bool {
    root.join(".jj").is_dir()
}

/// Where a jj actor's configuration comes from.
///
/// The actor loads jj's layered config on its own thread, from the process
/// environment. That is what the app wants and what a test must not get: a
/// developer with `signing.behavior = "own"` and an SSH agent had every commit
/// a fixture wrote through the actor block on a signing prompt, because the
/// fixture's own settings stopped at the jj-lib calls it made directly and
/// never reached the actor. A test hands its settings over instead.
#[derive(Clone, Default)]
pub enum SettingsSource {
    /// jj's real config: defaults, the user's files, the repo's, `JJ_*`.
    #[default]
    Layered,
    /// Exactly these settings; nothing is read from the environment.
    Fixed(Box<jj_lib::settings::UserSettings>),
}

impl std::fmt::Debug for SettingsSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Layered => f.write_str("Layered"),
            Self::Fixed(_) => f.write_str("Fixed(..)"),
        }
    }
}

/// Spawn the actor for `spec` and return its event stream. The first event is
/// [`Payload::Ready`], which carries the command sender — everything else the
/// frontend needs travels as protocol data.
/// A pull request is served by its forge's provider among `forges`, a
/// repository on another machine over that host's link among `hosts`. Such a
/// repository's `Ready` comes once its server has answered, not at once.
pub fn open(
    spec: OpenSpec,
    forges: &crate::forge::Forges,
    hosts: &crate::remote::Hosts,
) -> RepoEvents {
    open_with(spec, SettingsSource::Layered, forges, hosts)
}

/// [`open`], with the jj configuration named rather than discovered. Only a
/// test needs this; see [`SettingsSource`].
pub fn open_with(
    spec: OpenSpec,
    settings: SettingsSource,
    forges: &crate::forge::Forges,
    hosts: &crate::remote::Hosts,
) -> RepoEvents {
    let id = repo_id(&spec);
    let capabilities = capabilities_for(&spec);
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<Envelope>();
    let (event_tx, event_rx) = mpsc::unbounded_channel::<Event>();

    let spec = match spec {
        OpenSpec::Remote { host, path } => {
            let link = hosts.link(&host);
            remote_actor::spawn(id, link, path, cmd_rx, cmd_tx.clone(), event_tx);
            return RepoEvents {
                rx: event_rx,
                shutdown: cmd_tx,
            };
        }
        local => local,
    };

    let repository = match &spec {
        OpenSpec::Local { root, scope } => Repository {
            root: root.clone(),
            vcs: if is_jj(root) { Vcs::Jj } else { Vcs::Git },
            scope: scope.clone(),
        },
        // A PR or a patch has no local checkout; the placeholder keeps
        // `RepoHandle` one shape across every kind of source.
        OpenSpec::ForgePr(_) | OpenSpec::Diff(_) | OpenSpec::Remote { .. } => Repository {
            root: PathBuf::new(),
            vcs: Vcs::Git,
            scope: PathBuf::new(),
        },
    };

    let handle = RepoHandle {
        id: id.clone(),
        repository,
        capabilities,
        tx: cmd_tx.clone(),
        remote: None,
    };
    let _ = event_tx.send(Event::new(
        id.clone(),
        Payload::Ready {
            handle,
            capabilities,
        },
    ));

    match spec {
        OpenSpec::Local { root, .. } if is_jj(&root) => {
            jj_actor::spawn(id, root, settings, cmd_rx, cmd_tx.clone(), event_tx);
        }
        OpenSpec::Local { root, .. } => {
            git_actor::spawn(id, root, cmd_rx, cmd_tx.clone(), event_tx)
        }
        OpenSpec::ForgePr(pr) => {
            let provider = forges.provider(pr.kind);
            pr_actor::spawn(id, pr, provider, cmd_rx, event_tx)
        }
        OpenSpec::Diff(input) => diff_actor::spawn(id, input, cmd_rx, cmd_tx.clone(), event_tx),
        OpenSpec::Remote { .. } => unreachable!("opened above"),
    }

    RepoEvents {
        rx: event_rx,
        shutdown: cmd_tx,
    }
}
