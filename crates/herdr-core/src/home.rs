//! Home enrollment, membership and transport. The Home and terminal core
//! have separate state and run in separate processes.

mod book;
mod member;
mod net;
mod service;

pub(crate) use member::{
    Enrollment, Home, Peer, colliding_ssh_machine, identity_available, is_target, leave, reload, status,
};
pub use service::{HomeCmd, Join, join, join_client, run};
pub(crate) use service::{restart_with, running_version};

pub(crate) const FEATURE: &str = "home";

pub(crate) async fn peer_closed(peer: Option<&Peer>) {
    match peer {
        Some(peer) => peer.closed().await,
        None => std::future::pending().await,
    }
}

pub(crate) fn invite_secret(payload: &str) -> Option<String> {
    book::Invite::decode(payload).ok().map(|inv| inv.token)
}

fn removed_error() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::PermissionDenied, "Home membership removed")
}

pub(crate) fn was_removed(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::PermissionDenied && err.to_string() == "Home membership removed"
}
