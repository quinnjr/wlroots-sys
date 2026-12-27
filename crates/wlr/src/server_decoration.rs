//! The KDE protocol for window chrome, `org_kde_kwin_server_decoration`.
//!
//! It is older than xdg-decoration and obsolete, but GTK 3 and GTK 4 know no
//! other. Without it they draw a title bar of their own and say nothing.
//!
//! It differs from xdg-decoration (see [`crate::DecorationMode`]) in three ways:
//!
//! - The client decides. wlroots puts whatever mode the client asks for in
//!   force and tells it so, and has no call to answer with another one. The
//!   compositor only chooses what holds until the client asks.
//! - An object belongs to a `wl_surface`, which may not be a toplevel yet, or
//!   never. GTK makes one before it makes the `xdg_surface`. Modes are told by
//!   toplevel here, as soon as there is one.
//! - A surface may have several objects. The one that was made last counts, and
//!   the one before it again once that is gone.

use std::collections::BTreeMap;
use std::ptr::NonNull;

use crate::id::next_id;
use crate::sys;

/// Which side draws a toplevel's window chrome, by the KDE protocol.
///
/// Unlike in [`DecorationMode`](crate::DecorationMode), nobody drawing any is
/// one of the modes. See
/// [`server_decoration_changed`](crate::ToplevelHandler::server_decoration_changed).
///
/// Deliberately **not** `#[non_exhaustive]`, for the reason that
/// [`DecorationMode`](crate::DecorationMode) gives: these are all the modes that
/// the protocol has. It is obsolete and has never had a second version, and what
/// a client sends beyond it is read as `Undecorated`. So a `_ =>` arm would never
/// be reached.
///
/// Added in 0.20.44.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ServerDecorationMode {
    /// Nobody draws any.
    Undecorated,
    /// The client draws its own title bar and borders.
    ClientSide,
    /// The compositor draws the window chrome.
    ServerSide,
}

impl ServerDecorationMode {
    pub(crate) fn to_raw(self) -> u32 {
        use sys::wlr_server_decoration_manager_mode as Wire;
        match self {
            Self::Undecorated => Wire::WLR_SERVER_DECORATION_MANAGER_MODE_NONE.0,
            Self::ClientSide => Wire::WLR_SERVER_DECORATION_MANAGER_MODE_CLIENT.0,
            Self::ServerSide => Wire::WLR_SERVER_DECORATION_MANAGER_MODE_SERVER.0,
        }
    }

    /// wlroots does not check what a client asks for. By a value that the
    /// protocol does not have, nobody is known to draw anything.
    pub(crate) fn from_raw(raw: u32) -> Self {
        [Self::ClientSide, Self::ServerSide]
            .into_iter()
            .find(|mode| mode.to_raw() == raw)
            .unwrap_or(Self::Undecorated)
    }
}

/// The live objects of all clients, by the address of the surface that each was
/// made for, which lives as long, and a number that grows with each. So the one
/// that counts is the last of its surface, and none has to be searched for: a
/// client may make as many as it likes.
#[derive(Default)]
pub(crate) struct ServerDecorations(
    BTreeMap<ServerDecorationKey, NonNull<sys::wlr_server_decoration>>,
);

pub(crate) type ServerDecorationKey = (usize, u64);

impl ServerDecorations {
    pub(crate) fn insert(
        &mut self,
        surface: *mut sys::wlr_surface,
        raw: NonNull<sys::wlr_server_decoration>,
    ) -> ServerDecorationKey {
        let key = (surface.addr(), next_id());
        self.0.insert(key, raw);
        key
    }

    pub(crate) fn remove(&mut self, key: ServerDecorationKey) {
        self.0.remove(&key);
    }

    pub(crate) fn newest(
        &self,
        surface: *mut sys::wlr_surface,
    ) -> Option<NonNull<sys::wlr_server_decoration>> {
        let all = (surface.addr(), 0)..=(surface.addr(), u64::MAX);
        self.0.range(all).next_back().map(|(_, raw)| *raw)
    }

    pub(crate) fn clear(&mut self) {
        self.0.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::ServerDecorationMode;

    #[test]
    fn a_mode_is_what_the_protocol_says() {
        let modes = [
            ServerDecorationMode::Undecorated,
            ServerDecorationMode::ClientSide,
            ServerDecorationMode::ServerSide,
        ];
        for (mode, raw) in modes.into_iter().zip(0..) {
            assert_eq!(mode.to_raw(), raw);
            assert_eq!(ServerDecorationMode::from_raw(raw), mode);
        }
        for raw in [3, u32::MAX] {
            let mode = ServerDecorationMode::from_raw(raw);
            assert_eq!(mode, ServerDecorationMode::Undecorated);
        }
    }
}
