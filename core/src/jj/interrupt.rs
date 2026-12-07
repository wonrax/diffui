//! Where a mutation or a fetch may stop when its job is cancelled.
//!
//! Up to the transaction's commit, a cancel throws the transaction away: no
//! operation is written and the working-copy lock is abandoned as for any
//! failure. The steps that can block for long (signing, `git push`, `git
//! fetch`) are killed through the [`JobShim`]; the rest only take a moment,
//! so the flag is looked at between them.
//!
//! From the commit on, a cancel is ignored: the operation exists, and the
//! checkout that follows has to bring the files on disk to it, or the working
//! copy is left half-updated. A push that went out is past that point too,
//! even before its commit: the remote has the refs, so the local record of
//! them has to be written.

use std::cell::Cell;

use jj_lib::git::GitSubprocessOptions;

use crate::job_shim::JobShim;
use crate::repo::CancelFlag;

/// The job was cancelled before anything was written.
#[derive(Debug)]
pub struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cancelled")
    }
}

impl std::error::Error for Cancelled {}

/// Whether `error` is a job stopping for its cancel.
pub(crate) fn is_cancelled(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.is::<Cancelled>())
}

/// One job's cancel, as the jj code sees it.
pub(crate) struct Interrupt<'a> {
    flag: &'a CancelFlag,
    shim: Option<&'a JobShim>,
    /// Past the point of no return: a cancel no longer counts.
    settled: Cell<bool>,
}

impl<'a> Interrupt<'a> {
    pub fn new(flag: &'a CancelFlag, shim: Option<&'a JobShim>) -> Self {
        Self {
            flag,
            shim,
            settled: Cell::new(false),
        }
    }

    fn cancelled(&self) -> bool {
        !self.settled.get() && self.flag.is_cancelled()
    }

    /// Stop here if the job was cancelled.
    pub fn check(&self) -> anyhow::Result<()> {
        if self.cancelled() {
            return Err(Cancelled.into());
        }
        Ok(())
    }

    /// `error`, or [`Cancelled`] when the job was cancelled: a killed signer
    /// or git fails like any other, and the cancel is the real reason.
    pub fn explain(&self, error: anyhow::Error) -> anyhow::Error {
        if self.cancelled() && !is_cancelled(&error) {
            tracing::debug!(error = format!("{error:#}"), "failed after its cancel");
            return Cancelled.into();
        }
        error
    }

    /// The last look before a transaction commits; after it, a cancel is
    /// ignored until [`Self::reopen`].
    pub fn commit_point(&self) -> anyhow::Result<()> {
        self.check()?;
        self.settled.set(true);
        Ok(())
    }

    /// Something irreversible happened outside the repo (a push went out):
    /// ignore a cancel from here on, whether or not one came.
    pub fn landed(&self) {
        self.settled.set(true);
    }

    /// The committed step is done (its checkout too) and another begins that
    /// a cancel may stop again: signing before a push, then the push.
    pub fn reopen(&self) {
        self.settled.set(false);
    }

    /// Run git under the job's shim, so a cancel kills it.
    pub fn wrap_git(&self, options: &mut GitSubprocessOptions) {
        if let Some(shim) = self.shim {
            shim.wrap_git(options);
        }
    }
}
