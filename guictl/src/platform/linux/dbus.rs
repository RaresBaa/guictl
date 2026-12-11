//! A blocking face for zbus, which since version 6 is async only.
//!
//! The futures here are polled by [`block_on`] below, not by
//! `zbus::block_on`. A connection built inside `zbus::block_on` only makes
//! progress while its thread is inside that call, so an object this process
//! serves (KWin's script reply, the idle tracker) would go unanswered while
//! the thread waits on a channel or the Wayland socket. A connection built
//! outside it runs on zbus's own helper thread instead, the way zbus 5's
//! blocking API did.

use crate::output::CmdError;
use std::future::Future;
use std::num::NonZeroUsize;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use zbus::export::futures_core::Stream;
use zbus::message::Message;
use zbus::names::{BusName, InterfaceName, MemberName, OwnedUniqueName};
use zbus::ObjectPath;
use zbus::zvariant::DynamicType;
use zbus::{MatchRule, Result};

struct Unpark(Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

/// Runs a future to completion on this thread, parking it in between.
pub fn block_on<F: Future>(future: F) -> F::Output {
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut future = pin!(future);
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            return output;
        }
        // A spurious wake-up only costs one more poll.
        thread::park();
    }
}

#[derive(Clone)]
pub struct Connection(zbus::Connection);

impl Connection {
    pub fn session() -> Result<Self> {
        block_on(zbus::Connection::session()).map(Self)
    }

    pub fn system() -> Result<Self> {
        block_on(zbus::Connection::system()).map(Self)
    }

    /// Builds a connection from a zbus builder, such as one for a private
    /// bus address, or one that takes a name and serves objects.
    pub fn build(builder: zbus::connection::Builder<'_>) -> Result<Self> {
        block_on(builder.build()).map(Self)
    }

    pub fn call_method<'d, 'p, 'i, 'm, D, P, I, M, B>(
        &self,
        destination: Option<D>,
        path: P,
        interface: Option<I>,
        method_name: M,
        body: &B,
    ) -> Result<Message>
    where
        D: TryInto<BusName<'d>>,
        P: TryInto<ObjectPath<'p>>,
        I: TryInto<InterfaceName<'i>>,
        M: TryInto<MemberName<'m>>,
        D::Error: Into<zbus::Error>,
        P::Error: Into<zbus::Error>,
        I::Error: Into<zbus::Error>,
        M::Error: Into<zbus::Error>,
        B: serde::Serialize + DynamicType,
    {
        block_on(self.0.call_method(destination, path, interface, method_name, body))
    }

    pub fn emit_signal<'d, 'p, 'i, 'm, D, P, I, M, B>(
        &self,
        destination: Option<D>,
        path: P,
        interface: I,
        signal_name: M,
        body: &B,
    ) -> Result<()>
    where
        D: TryInto<BusName<'d>>,
        P: TryInto<ObjectPath<'p>>,
        I: TryInto<InterfaceName<'i>>,
        M: TryInto<MemberName<'m>>,
        D::Error: Into<zbus::Error>,
        P::Error: Into<zbus::Error>,
        I::Error: Into<zbus::Error>,
        M::Error: Into<zbus::Error>,
        B: serde::Serialize + DynamicType,
    {
        block_on(self.0.emit_signal(destination, path, interface, signal_name, body))
    }

    pub fn unique_name(&self) -> Option<&OwnedUniqueName> {
        self.0.unique_name()
    }

    /// Serves `iface` at `path` for as long as the connection lives.
    pub fn serve_at<'p, P, I>(&self, path: P, iface: I) -> Result<bool>
    where
        I: zbus::object_server::Interface,
        P: TryInto<ObjectPath<'p>>,
        P::Error: Into<zbus::Error>,
    {
        block_on(self.0.object_server().at(path, iface)).map(|replaced| replaced.is_none())
    }
}

/// The messages that match a rule, one at a time, waiting for each.
pub struct MessageIterator(zbus::MessageStream);

impl MessageIterator {
    pub fn for_match_rule(rule: MatchRule<'_>, conn: &Connection, max_queued: Option<usize>) -> Result<Self> {
        let max_queued = max_queued.and_then(NonZeroUsize::new);
        block_on(zbus::MessageStream::for_match_rule(rule, &conn.0, max_queued)).map(Self)
    }
}

impl Iterator for MessageIterator {
    type Item = Result<Message>;

    fn next(&mut self) -> Option<Self::Item> {
        block_on(std::future::poll_fn(|cx| std::pin::Pin::new(&mut self.0).poll_next(cx)))
    }
}

/// A proxy for reading an object's properties.
pub struct Proxy<'a>(zbus::Proxy<'a>);

impl<'a> Proxy<'a> {
    pub fn new(conn: &Connection, destination: &'a str, path: &'a str, interface: &'a str) -> Result<Self> {
        block_on(zbus::Proxy::new(&conn.0, destination, path, interface)).map(Self)
    }

    pub fn get_property<T>(&self, name: &str) -> Result<T>
    where
        T: serde::de::DeserializeOwned + zbus::Type,
    {
        block_on(self.0.get_property(name))
    }
}

pub fn session() -> std::result::Result<Connection, CmdError> {
    Connection::session()
        .map_err(|e| CmdError::os(format!("could not connect to the D-Bus session bus: {e}")))
}

pub fn system() -> std::result::Result<Connection, CmdError> {
    Connection::system()
        .map_err(|e| CmdError::os(format!("could not connect to the D-Bus system bus: {e}")))
}

pub fn err(e: zbus::Error) -> CmdError {
    CmdError::os(e.to_string())
}
