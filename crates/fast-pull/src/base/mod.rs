//! Core abstractions shared by every download engine in `fast-pull`.
//!
//! This module defines the two central traits — [`Puller`](crate::Puller) and
//! [`Pusher`](crate::Pusher) — plus the supporting types used to describe
//! progress and events: [`ProgressEntry`](crate::ProgressEntry),
//! [`Event`](crate::Event), [`WorkerId`](crate::WorkerId), and helpers for
//! merging and inverting progress ranges.

pub mod event;
pub mod invert;
pub mod merge;
pub mod progress;
pub mod puller;
pub mod pusher;
