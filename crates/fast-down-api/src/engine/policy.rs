//! How a resolved download chooses between resuming and starting fresh.
//!
//! These are pure value types: the run loop ([`super::runner`]) resolves a
//! [`StartPolicy`] against the probed [`crate::ResumeOutcome`], but nothing here
//! depends on the runner, so the policy can be reasoned about on its own.

/// A shorthanded preset for how a resolved download should be started.
///
/// Each variant maps onto a [`StartPolicy`] (see [`From<StartMode>`]); use
/// [`StartPolicy`] directly when you need per-dimension control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartMode {
    /// Resume when possible, otherwise download the whole file.
    ///
    /// An unanswered range probe is the one exception: the state may still be
    /// resumable, so resuming is refused instead of replaced. Use
    /// [`StartPolicy`] with `probe_unknown: Recovery::Fresh` to download
    /// anyway.
    Auto,
    /// Resume only: refuse (via [`Event::ResumeError`](crate::Event::ResumeError))
    /// when the recorded state exists but can no longer be trusted — it cannot
    /// be read, the remote's size or identity changed, the server serves no
    /// ranges, or the range probe did not answer.
    ///
    /// A missing `.part`, or one shorter than the recorded progress, has nothing
    /// safe to continue and is downloaded whole instead.
    Resume,
    /// Ignore any recorded progress and download the whole file.
    Fresh,
    /// Continue from a mismatched state when the size still matches.
    ///
    /// An unanswered range probe is not forced: the run stays on the single-stream
    /// path, which always starts from byte zero, so the preset re-downloads the
    /// file ([`Recovery::Fresh`](crate::Recovery::Fresh)) instead of
    /// announcing a resume it cannot perform.
    ///
    /// Soundness of a forced identity change is decided by
    /// [`StateError::force_safe`](crate::StateError::force_safe); when the
    /// mismatch is not force-safe, `start` reports the failure instead of
    /// continuing.
    Forced,
}

impl From<StartMode> for StartPolicy {
    fn from(mode: StartMode) -> Self {
        match mode {
            StartMode::Auto => Self::auto(),
            StartMode::Resume => Self::resume(),
            StartMode::Fresh => Self::fresh(),
            StartMode::Forced => Self::forced(),
        }
    }
}

/// What to do when recorded state exists but cannot be resumed cleanly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Recovery {
    /// Ignore the recorded state and download the whole file.
    #[default]
    Fresh,
    /// Report [`Event::ResumeError`](crate::Event::ResumeError) and stop.
    Fail,
}

/// What to do when the remote's identity headers changed but its **size** still
/// matches, so the recorded byte ranges still describe the same bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IdentityRecovery {
    /// Ignore the recorded state and download the whole file.
    #[default]
    Fresh,
    /// Report [`Event::ResumeError`](crate::Event::ResumeError) and stop.
    Fail,
    /// Continue from the recorded state despite the identity change. Sound only
    /// because the size matches — the byte layout is unchanged.
    Force,
}

/// Per-dimension policy for how [`Ready::start`](crate::Ready::start) handles a
/// recorded `.fd`/`.part` that cannot be resumed cleanly.
///
/// Each field covers one independent reason a resume might not be possible; set
/// exactly the ones you care about and take the rest from [`Default`] (which is
/// [`StartPolicy::auto`]). The common combinations are available as presets via
/// [`StartMode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartPolicy {
    /// Use recorded progress when it is valid. `false` ignores any recorded
    /// progress and downloads the whole file, reusing a pinned `.fd`/`.part`
    /// location when one is set.
    pub use_recorded: bool,
    /// No `.fd`, or a `.fd` whose `.part` is gone — nothing to continue.
    pub no_state: Recovery,
    /// The `.part` is shorter than the recorded progress.
    pub truncated: Recovery,
    /// The `.fd` exists but cannot be read or decoded.
    pub unreadable: Recovery,
    /// The remote file's size changed, so the recorded ranges describe
    /// different bytes. Only [`Recovery`] is offered: continuing across a size
    /// change would splice two different files together, so there is no safe
    /// "force" option (unlike [`StartPolicy::identity_changed`]).
    pub size_changed: Recovery,
    /// The server does not support ranged requests.
    pub not_resumable: Recovery,
    /// The range probe never answered, so whether the remote can resume is
    /// unknown.
    ///
    /// Only [`Recovery`] is offered: a plan the probe could not classify stays on
    /// the single-stream path, which starts from byte zero, so there is nothing to
    /// force — the choice is between keeping the state and refusing the run, and
    /// replacing it with a whole-file download.
    pub probe_unknown: Recovery,
    /// The remote's identity headers changed but the size still matches.
    pub identity_changed: IdentityRecovery,
}

impl Default for StartPolicy {
    fn default() -> Self {
        Self::auto()
    }
}

impl StartPolicy {
    /// Resume when possible, otherwise download the whole file.
    ///
    /// The one mismatch this does not resolve is an unanswered range probe: the
    /// state is probably still resumable, and a whole-file download would
    /// replace it. Set [`probe_unknown`](Self::probe_unknown) to
    /// [`Recovery::Fresh`] to download anyway.
    #[must_use]
    pub const fn auto() -> Self {
        Self {
            use_recorded: true,
            no_state: Recovery::Fresh,
            truncated: Recovery::Fresh,
            unreadable: Recovery::Fresh,
            size_changed: Recovery::Fresh,
            not_resumable: Recovery::Fresh,
            probe_unknown: Recovery::Fail,
            identity_changed: IdentityRecovery::Fresh,
        }
    }

    /// Resume this specific state, refusing (via
    /// [`Event::ResumeError`](crate::Event::ResumeError)) when it can no longer
    /// be continued; only "nothing safe to continue" falls back: a missing
    /// `.part`, or one shorter than the recorded progress.
    #[must_use]
    pub const fn resume() -> Self {
        Self {
            use_recorded: true,
            no_state: Recovery::Fresh,
            truncated: Recovery::Fresh,
            unreadable: Recovery::Fail,
            size_changed: Recovery::Fail,
            not_resumable: Recovery::Fail,
            probe_unknown: Recovery::Fail,
            identity_changed: IdentityRecovery::Fail,
        }
    }

    /// Ignore any recorded progress and download the whole file.
    #[must_use]
    pub const fn fresh() -> Self {
        Self {
            use_recorded: false,
            no_state: Recovery::Fresh,
            truncated: Recovery::Fresh,
            unreadable: Recovery::Fresh,
            size_changed: Recovery::Fresh,
            not_resumable: Recovery::Fresh,
            probe_unknown: Recovery::Fresh,
            identity_changed: IdentityRecovery::Fresh,
        }
    }

    /// Continue from a mismatched state when the size still matches.
    #[must_use]
    pub const fn forced() -> Self {
        Self {
            use_recorded: true,
            no_state: Recovery::Fresh,
            truncated: Recovery::Fail,
            unreadable: Recovery::Fail,
            size_changed: Recovery::Fail,
            not_resumable: Recovery::Fail,
            probe_unknown: Recovery::Fresh,
            identity_changed: IdentityRecovery::Force,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The presets are what the docs and README promise, so a change to one has
    /// to be a change to them too.
    #[test]
    fn presets_match_their_documentation() {
        let auto = StartPolicy::auto();
        assert_eq!(
            auto.probe_unknown,
            Recovery::Fail,
            "Auto refuses an unanswered probe"
        );
        assert_eq!(auto.truncated, Recovery::Fresh);

        let resume = StartPolicy::resume();
        assert_eq!(
            resume.truncated,
            Recovery::Fresh,
            "nothing safe to continue"
        );
        assert_eq!(resume.probe_unknown, Recovery::Fail);
        assert_eq!(resume.unreadable, Recovery::Fail);
        assert_eq!(resume.identity_changed, IdentityRecovery::Fail);

        let forced = StartPolicy::forced();
        assert_eq!(forced.identity_changed, IdentityRecovery::Force);
        assert_eq!(forced.probe_unknown, Recovery::Fresh);
        assert_eq!(forced.truncated, Recovery::Fail);

        assert!(!StartPolicy::fresh().use_recorded);
    }
}
