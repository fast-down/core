//! Proxy selection for outgoing HTTP requests.
//!
//! This module defines the [`Proxy`] enum, which tells a `FastDownPuller`
//! how to route its connections: no proxy, the system proxy (honoring
//! platform/Environment settings), or a caller-supplied custom proxy URL.

use std::ops::Deref;

/// Proxy configuration for outgoing HTTP requests.
///
/// Supports no proxy, system-configured proxy, or a custom proxy URL.
/// The `Custom` variant is unconstrained but is typically used with string-like types.
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Proxy<T> {
    /// Never use a proxy.
    No,
    /// Use the platform-configured system proxy.
    ///
    /// Reading the platform settings is provided by the `reqwest`
    /// `system-proxy` feature, which the `fast-puller` feature enables. Without
    /// that feature the client still honours the proxy environment variables
    /// (`HTTP_PROXY` / `HTTPS_PROXY`), because `reqwest` reads them by default;
    /// only [`Proxy::No`] guarantees a direct connection.
    #[default]
    System,
    /// Use the given custom proxy URL.
    ///
    /// The URL may carry `user:password@` credentials. A scheme-less value is
    /// treated as `http://`, matching `reqwest`; `http`/`https` are always
    /// supported, and SOCKS (`socks4://`, `socks4a://`, `socks5://`,
    /// `socks5h://`) is understood only when the crate's `socks` feature
    /// (which also enables `fast-puller`) is enabled. Without that feature, and
    /// for any other scheme or a URL missing its host, client construction
    /// rejects the URL instead of letting the request fall back to a direct
    /// connection.
    Custom(T),
}

impl<T> std::fmt::Debug for Proxy<T> {
    /// A custom proxy is a URL, which routinely embeds `user:password@`. The
    /// value is not printed: a caller that derives `Debug` on a struct holding
    /// one (a merged config, a download record) would otherwise put the proxy
    /// credential into every log line that prints it. This is stricter than the
    /// log rendering elsewhere in the crate (`redacted_proxy` / `redacted_url`),
    /// which keeps scheme, host, port, path and query names but drops userinfo,
    /// fragment and query values; `Proxy` has no access to the inner value's
    /// `Display` in general, so it redacts the whole custom value instead of
    /// risking a leak.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::No => f.write_str("No"),
            Self::System => f.write_str("System"),
            Self::Custom(_) => f.write_str("Custom(<redacted>)"),
        }
    }
}

impl<T> Proxy<T> {
    /// Transform the inner custom value, leaving [`Proxy::No`] and
    /// [`Proxy::System`] unchanged.
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> Proxy<U> {
        match self {
            Self::No => Proxy::No,
            Self::System => Proxy::System,
            Self::Custom(t) => Proxy::Custom(f(t)),
        }
    }

    /// Borrow the inner custom value as a reference, leaving [`Proxy::No`] and
    /// [`Proxy::System`] unchanged. Requires `T: Deref`.
    pub fn as_deref(&self) -> Proxy<&T::Target>
    where
        T: Deref,
    {
        match self {
            Self::No => Proxy::No,
            Self::System => Proxy::System,
            Self::Custom(t) => Proxy::Custom(&**t),
        }
    }

    /// Borrow the inner custom value as a shared reference, leaving
    /// [`Proxy::No`] and [`Proxy::System`] unchanged.
    pub const fn as_ref(&self) -> Proxy<&T> {
        match self {
            Self::No => Proxy::No,
            Self::System => Proxy::System,
            Self::Custom(t) => Proxy::Custom(t),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_transforms_custom_only() {
        assert_eq!(Proxy::<i32>::No.map(|x| x + 1), Proxy::No);
        assert_eq!(Proxy::<i32>::System.map(|x| x + 1), Proxy::System);
        assert_eq!(Proxy::Custom(5).map(|x| x + 1), Proxy::Custom(6));
    }

    #[test]
    fn as_deref_borrows_custom() {
        let p: Proxy<String> = Proxy::Custom("http".to_string());
        assert_eq!(p.as_deref(), Proxy::Custom("http"));
        assert_eq!(Proxy::<String>::No.as_deref(), Proxy::No);
        assert_eq!(Proxy::<String>::System.as_deref(), Proxy::System);
    }

    #[test]
    fn as_ref_borrows_custom() {
        let p: Proxy<i32> = Proxy::Custom(7);
        assert_eq!(p.as_ref(), Proxy::Custom(&7));
        assert_eq!(Proxy::<i32>::No.as_ref(), Proxy::No);
        assert_eq!(Proxy::<i32>::System.as_ref(), Proxy::System);
    }

    #[test]
    fn default_is_system() {
        assert_eq!(Proxy::<String>::default(), Proxy::System);
    }

    #[test]
    fn copy_and_equality() {
        let p = Proxy::Custom(3);
        let q = p; // Proxy is Copy
        assert_eq!(p, q);
    }

    /// A custom proxy URL embeds `user:password@`, and the api crate derives
    /// `Debug` on structs that hold one, so the value must not be printable.
    #[test]
    fn debug_does_not_print_the_custom_value() {
        assert_eq!(format!("{:?}", Proxy::<&str>::No), "No");
        assert_eq!(format!("{:?}", Proxy::<&str>::System), "System");

        let proxy = Proxy::Custom("http://user:hunter2@127.0.0.1:1080");
        let shown = format!("{proxy:?}");
        assert!(
            !shown.contains("hunter2") && !shown.contains("user"),
            "Debug leaked the proxy credential: {shown}"
        );
        assert_eq!(shown, "Custom(<redacted>)");
        // The URL's scheme/host are hidden too: `Proxy<T>` cannot assume `T`
        // implements `Display`, and a raw custom value must never reach logs.
        assert!(!shown.contains("127.0.0.1") && !shown.contains("http"));
    }
}
