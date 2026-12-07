//! An isolated workaround for a rustc limitation, kept apart from the session
//! logic on purpose.
//!
//! ## What this is
//!
//! [`ForceSend`] is a transparent wrapper that is `Send`/`Sync` exactly when the
//! wrapped type is. It is used in exactly one place — around the
//! `Arc<DownloadResultInner<..>>` inside
//! [`DownloadResult`](crate::DownloadResult) — to work around rustc's
//! `async fn` auto-trait leak check.
//!
//! ## Why it is needed
//!
//! `download_multi` and `download_single` are synchronous, but downstream code
//! naturally constructs their result inside an `async` block and holds it
//! across an `await`:
//!
//! ```ignore
//! tokio::spawn(async move {
//!     let result = download_multi(puller, None, pusher, options);
//!     while result.recv().await.is_ok() {}
//! });
//! ```
//!
//! rustc's `async fn` auto-trait leak check rejects this with a spurious
//! `higher-ranked lifetime error`, even though the handle really is `Send`.
//! There are two independent triggers, and this file addresses the first:
//!
//! 1. **Constructing the handle.** The leak check gives up when it has to
//!    normalize an associated-type projection (`E::Handle`, named by the
//!    session's task queue) from inside an `async` context. `ForceSend` erases
//!    the projection from the handle's fields, which discharges the check.
//! 2. **Awaiting the event stream.** `crossfire::RecvFuture` is only `Send`
//!    through a hand-written impl the check does not see through; that is why
//!    [`DownloadResult::recv`](crate::DownloadResult::recv) exists — use it
//!    instead of `event_chain().recv()` in a spawned driver.
//!
//! Both are false negatives of the same class, tracked in
//! <https://github.com/rust-lang/rust/issues/110338> (metabug: "incorrect
//! lifetime bound errors in async"); the fix lives behind the upcoming
//! "assumptions on binders" work and is not available yet.
//!
//! ## Why it is sound
//!
//! The payload is only reachable through [`ForceSend::new`], which requires
//! `T: Send + Sync`; the field is private and `Clone` can only duplicate a value
//! that already came through it. So every `ForceSend<T>` that safe code can
//! build really is `Send + Sync`, and the impls below only restate that. They
//! stay unconditional on purpose: writing the bound on the impls makes rustc's
//! leak check normalize the wrapped type's auto-traits, which is exactly the
//! projection it gives up on (`fast-down-api`'s spawned run future then fails
//! with `could not prove {async block}: Send`).
//!
//! `T` here is `Arc<DownloadResultInner<..>>`, and `DownloadResultInner` is
//! genuinely `Send + Sync` because its where-clause requires
//! `E: Executor + Send + Sync` **and** `E::Handle: Send` (the task queue's
//! handle is stored inside the shared `TaskQueue`), the event chain
//! (`crossfire::MAsyncRx`) is unconditionally `Send + Sync`, and the
//! cancellation token is `Send + Sync`.
//!
//! Once the leak check is fixed upstream, this type can be deleted and the
//! field can go back to a bare `Arc<DownloadResultInner<..>>`.

use std::ops::Deref;

/// A transparent holder for a value that is known to be `Send + Sync`, used to
/// keep that value's *type* out of rustc's `async` auto-trait leak check.
///
/// See the module docs for why this exists. It derefs to the wrapped value, so
/// code that goes through it reads exactly like code that holds the value
/// directly.
#[repr(transparent)]
pub struct ForceSend<T>(T);

impl<T: Send + Sync> ForceSend<T> {
    /// Wrap a value that really is `Send + Sync`.
    ///
    /// The bound is the entire safety argument for the impls below: with the
    /// field private, every `ForceSend<T>` that safe code can build (or clone)
    /// came through here, so `T: Send + Sync` always holds. That is what lets
    /// the impls stay unconditional, which in turn keeps the wrapped type out of
    /// rustc's auto-trait leak check (rust-lang/rust#110338) — the reason this
    /// wrapper exists at all. Writing the bound on the impls instead
    /// re-introduces the projection the check gives up on, and downstream
    /// `tokio::spawn`ed drivers stop compiling.
    #[must_use]
    pub const fn new(value: T) -> Self {
        Self(value)
    }
}

// SAFETY: `ForceSend` is `#[repr(transparent)]` over `T`, so it is `Send`/`Sync`
// exactly when `T` is. The impls are unconditional only because the field is
// private and the sole constructor (`ForceSend::new`) requires `T: Send + Sync`,
// so no value with a `!Send`/`!Sync` payload can be built in safe code, and
// `Clone` can only duplicate such a value. This is the crate's one auto-trait
// assertion; it asserts a property the value genuinely has, which the leak check
// simply cannot prove through the associated type projection named by the
// session's task queue.
#[allow(clippy::non_send_fields_in_send_ty)]
unsafe impl<T> Send for ForceSend<T> {}
unsafe impl<T> Sync for ForceSend<T> {}

impl<T> Deref for ForceSend<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T: Clone> Clone for ForceSend<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deref_forwards_to_inner() {
        let wrapped = ForceSend::new(41u32);
        assert_eq!(*wrapped, 41);
    }

    #[test]
    fn clone_forwards_to_inner() {
        let wrapped = ForceSend::new(String::from("hi"));
        let cloned: ForceSend<String> = Clone::clone(&wrapped);
        assert_eq!(*cloned, "hi");
        assert_eq!(*wrapped, "hi", "the source must remain usable");
    }
}
