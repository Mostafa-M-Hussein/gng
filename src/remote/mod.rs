//! Remote console — opt-in remote shell agent for `gng`.
//!
//! Lives behind two independent off-by-default gates:
//!
//! 1. Server side (`GL_REMOTE_ENABLED=true`) — every `/remote/*` route is 404
//!    when the flag is unset.
//! 2. Client side (`~/.gng/remote/enrolled.json`) — the WebSocket agent in
//!    [`agent`] refuses to start without this marker file. There is **no**
//!    env variable that overrides this; only `gng remote enable` (after an
//!    interactive "yes") writes it.
//!
//! New installs and upgrades never create the marker. Upgrading `gng` to a
//! version that contains this code does NOT enroll a machine — that is the
//! single most important property of this feature.
//!
//! See `REMOTE_CONSOLE_DESIGN.md` at the repo root for the full contract.

pub mod actions;
pub mod agent;
pub mod enroll;
pub mod task_runner;
pub mod template_engine;
