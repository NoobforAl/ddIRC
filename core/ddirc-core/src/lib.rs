#![cfg_attr(
    test,
    allow(
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        clippy::cast_sign_loss,
        reason = "tests count small things"
    )
)]
#![forbid(unsafe_code)]

pub mod api;
pub mod conn;
pub mod dcc;
pub mod media;
pub mod state;
pub mod store;
pub mod text;
pub mod xmpp;
