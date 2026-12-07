//! Per-job cancellation.
//!
//! A long job (a million-row walk, a pull-request download, an empty-status
//! sweep) polls its flag at a natural boundary — a batch, a file, a chunk — and
//! stops. It then reports [`Payload::Cancelled`](super::Payload::Cancelled),
//! never its success event, so a caller's inflight slot is cleared by exactly
//! one terminal event either way.
//!
//! For any of that to happen the cancel has to reach the flag *while* the job
//! is running. That is why an actor reads its command channel on a separate
//! future from the one dispatching commands (the jj actor: a separate thread,
//! since jj-lib blocks its own while git or a signer runs): a `Cancel` sitting
//! behind the command it names on a FIFO channel would only ever be seen after
//! that command had already finished.
//!
//! A job blocked inside jj-lib on a program it started (a push, a fetch, a
//! signature) can't poll anything; [`crate::job_shim`] kills the program
//! instead, and the job sees the flag once jj-lib hands back the failure.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::{JobId, Jobs};

/// A job's stop switch, shared between whoever sets it and the loop that polls
/// it. Cloning shares the flag.
#[derive(Debug, Clone, Default)]
pub struct CancelFlag(Arc<AtomicBool>);

impl CancelFlag {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// The live flags of an actor's accepted jobs (running or still queued: a
/// job is begun when its command is routed, not when it runs), plus the
/// cancels that arrived before the command they name.
#[derive(Debug, Default)]
pub struct CancelRegistry {
    flags: HashMap<JobId, CancelFlag>,
    /// Cancels for jobs not accepted yet. A cancel comes in behind its command
    /// on the same channel, so this is only for a command still in another
    /// hop's hands (a relay); it is applied when the job begins.
    early: HashSet<JobId>,
    /// The highest job this actor has accepted. Job ids are minted
    /// process-wide and monotonic, and every accepted job holds a flag until
    /// it finishes, so a cancel at or below this without a flag names a job
    /// that has already finished, whatever order the jobs ran in.
    highest_begun: JobId,
}

impl CancelRegistry {
    /// Register `job` and hand back its flag, already raised if a cancel for it
    /// arrived first. The flag lives until [`finish`](Self::finish).
    pub fn begin(&mut self, job: JobId) -> CancelFlag {
        let flag = CancelFlag::default();
        if self.early.remove(&job) {
            flag.cancel();
        }
        self.highest_begun = self.highest_begun.max(job);
        self.flags.insert(job, flag.clone());
        flag
    }

    /// Raise `job`'s flag, or record it for when the job starts.
    pub fn cancel(&mut self, job: JobId) {
        match self.flags.get(&job) {
            Some(flag) => flag.cancel(),
            // Every accepted job up to the newest still holds its flag, so
            // a cancel down there is simply late.
            None if job > self.highest_begun => {
                self.early.insert(job);
            }
            None => {}
        }
    }

    /// Raise every running job's flag: the actor is shutting down.
    pub fn cancel_all(&mut self) {
        for flag in self.flags.values() {
            flag.cancel();
        }
    }

    pub fn finish(&mut self, job: JobId) {
        self.flags.remove(&job);
    }
}

/// An accepted job's place in its actor's [`CancelRegistry`]: a `Cancel` for
/// the job reaches [`flag`](Self::flag) for as long as the ticket lives, and
/// dropping it finishes the job. Taken when the command is routed and carried
/// with it, so a queued job is cancellable too; work handed to a thread of its
/// own takes the ticket along, so a cancel still lands after the actor has
/// moved on to the next command.
#[derive(Debug)]
pub(crate) struct JobTicket {
    jobs: Jobs,
    job: JobId,
    flag: CancelFlag,
}

impl JobTicket {
    pub fn begin(jobs: &Jobs, job: JobId) -> Self {
        let flag = match jobs.lock() {
            Ok(mut registry) => registry.begin(job),
            Err(_) => CancelFlag::default(),
        };
        Self {
            jobs: jobs.clone(),
            job,
            flag,
        }
    }

    pub fn flag(&self) -> &CancelFlag {
        &self.flag
    }
}

impl Drop for JobTicket {
    fn drop(&mut self) {
        if let Ok(mut registry) = self.jobs.lock() {
            registry.finish(self.job);
        }
    }
}
