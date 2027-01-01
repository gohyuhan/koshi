//! A relay between `koshi join --remote` and the router's remote listener, which
//! delays, holds or drops the bytes of the link.

use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// The most bytes one read of a relay pump takes: 16 KiB.
const RELAY_READ_BYTE_COUNT: usize = 16 * 1024;

/// Whether the relay keeps back the bytes that go to the client.
#[derive(Default)]
struct ClientByteHold {
    is_holding: Mutex<bool>,
    /// Signalled when `is_holding` changes.
    hold_changed: Condvar,
}

impl ClientByteHold {
    fn set_holding(&self, is_holding: bool) {
        *self
            .is_holding
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = is_holding;
        self.hold_changed.notify_all();
    }

    fn wait_until_released(&self) {
        let is_holding = self
            .is_holding
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        drop(
            self.hold_changed
                .wait_while(is_holding, |is_holding| *is_holding)
                .unwrap_or_else(PoisonError::into_inner),
        );
    }
}

/// A relay in front of the router's remote listener.
///
/// Each connection the relay accepts gets its own connection to the listener.
/// Each byte arrives on the other side `one_way_delay` after the relay read it.
/// Dropping the relay shuts every connection it holds and ends its accept
/// thread.
pub struct LinkRelay {
    /// Where a client connects to reach the listener.
    pub relay_address: SocketAddr,
    /// Set by [`LinkRelay::drop_every_byte`].
    is_dropping_bytes: Arc<AtomicBool>,
    /// Set by [`LinkRelay::take_link_down`].
    is_link_down: Arc<AtomicBool>,
    client_byte_hold: Arc<ClientByteHold>,
    /// Set when the relay is dropped. The accept thread ends at the next
    /// connection it accepts.
    is_stopped: Arc<AtomicBool>,
    /// One handle of each connection the relay accepted or opened.
    relayed_streams: Arc<Mutex<Vec<TcpStream>>>,
    /// How many connections the relay took to the listener.
    relayed_connection_count: Arc<AtomicUsize>,
}

impl LinkRelay {
    /// How many connections clients opened through the relay so far.
    pub fn count_relayed_connections(&self) -> usize {
        self.relayed_connection_count.load(Ordering::SeqCst)
    }

    /// Drop every byte read from here on, in both directions, and keep every
    /// connection open. The end of one side then leaves the other side open.
    pub fn drop_every_byte(&self) {
        self.is_dropping_bytes.store(true, Ordering::SeqCst);
    }

    /// Pass bytes again after [`LinkRelay::drop_every_byte`], and shut every
    /// connection the relay holds.
    pub fn restore_every_byte(&self) {
        self.is_dropping_bytes.store(false, Ordering::SeqCst);
        self.cut_every_connection();
    }

    /// Shut every connection the relay holds. The next connection a client opens
    /// passes.
    pub fn cut_every_connection(&self) {
        for relayed_stream in self
            .relayed_streams
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain(..)
        {
            let _ = relayed_stream.shutdown(Shutdown::Both);
        }
    }

    /// Shut every connection the relay holds, and end each new one at once until
    /// [`LinkRelay::bring_link_up`].
    pub fn take_link_down(&self) {
        self.is_link_down.store(true, Ordering::SeqCst);
        self.cut_every_connection();
    }

    /// Pass the next connection a client opens.
    pub fn bring_link_up(&self) {
        self.is_link_down.store(false, Ordering::SeqCst);
    }

    /// Keep back every byte that goes to the client, until
    /// [`LinkRelay::release_client_bytes`]. The bytes of the client pass.
    pub fn hold_client_bytes(&self) {
        self.client_byte_hold.set_holding(true);
    }

    /// Send the client every byte kept back, and pass every byte after them.
    pub fn release_client_bytes(&self) {
        self.client_byte_hold.set_holding(false);
    }
}

impl Drop for LinkRelay {
    fn drop(&mut self) {
        self.release_client_bytes();
        self.is_stopped.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.relay_address);
        self.cut_every_connection();
    }
}

/// Start a [`LinkRelay`] on a loopback port, in front of the listener at
/// `listener_address`.
pub fn start_link_relay(listener_address: SocketAddr, one_way_delay: Duration) -> LinkRelay {
    let relay_listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port for the relay");
    let relay_address = relay_listener
        .local_addr()
        .expect("the relay's address can be read");
    let link_relay = LinkRelay {
        relay_address,
        is_dropping_bytes: Arc::default(),
        is_link_down: Arc::default(),
        client_byte_hold: Arc::default(),
        is_stopped: Arc::default(),
        relayed_streams: Arc::default(),
        relayed_connection_count: Arc::default(),
    };
    let is_dropping_bytes = Arc::clone(&link_relay.is_dropping_bytes);
    let is_link_down = Arc::clone(&link_relay.is_link_down);
    let client_byte_hold = Arc::clone(&link_relay.client_byte_hold);
    let is_stopped = Arc::clone(&link_relay.is_stopped);
    let relayed_streams = Arc::clone(&link_relay.relayed_streams);
    let relayed_connection_count = Arc::clone(&link_relay.relayed_connection_count);
    thread::spawn(move || {
        for accepted_stream in relay_listener.incoming() {
            if is_stopped.load(Ordering::SeqCst) {
                return;
            }
            let Ok(client_stream) = accepted_stream else {
                return;
            };
            if is_link_down.load(Ordering::SeqCst) {
                continue;
            }
            let Ok(listener_stream) = TcpStream::connect(listener_address) else {
                return;
            };
            relayed_connection_count.fetch_add(1, Ordering::SeqCst);
            for relayed_stream in [&client_stream, &listener_stream] {
                relayed_stream
                    .set_nodelay(true)
                    .expect("the relay's sockets take TCP_NODELAY");
            }
            let (Ok(client_source), Ok(listener_destination)) =
                (client_stream.try_clone(), listener_stream.try_clone())
            else {
                return;
            };
            let (Ok(listener_source), Ok(client_destination)) =
                (listener_stream.try_clone(), client_stream.try_clone())
            else {
                return;
            };
            relayed_streams
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend([client_stream, listener_stream]);
            start_relay_pump(
                client_source,
                listener_destination,
                one_way_delay,
                Arc::clone(&is_dropping_bytes),
                None,
            );
            start_relay_pump(
                listener_source,
                client_destination,
                one_way_delay,
                Arc::clone(&is_dropping_bytes),
                Some(Arc::clone(&client_byte_hold)),
            );
        }
    });
    link_relay
}

/// Copy the bytes read from `source_stream` to `destination_stream`, each one
/// `one_way_delay` after it was read, and not while `byte_hold` holds. One
/// thread reads and one writes, until a read or a write fails, or
/// `source_stream` ends.
///
/// While `is_dropping_bytes` is set, each byte read is dropped, and the end of
/// `source_stream` leaves `destination_stream` open. While it is clear, the end
/// of `source_stream` shuts the writing side of `destination_stream`.
fn start_relay_pump(
    mut source_stream: TcpStream,
    mut destination_stream: TcpStream,
    one_way_delay: Duration,
    is_dropping_bytes: Arc<AtomicBool>,
    byte_hold: Option<Arc<ClientByteHold>>,
) {
    let (chunk_sender, chunk_receiver) = mpsc::channel::<(Instant, Vec<u8>)>();
    let reader_is_dropping_bytes = Arc::clone(&is_dropping_bytes);
    thread::spawn(move || {
        let mut read_bytes = vec![0_u8; RELAY_READ_BYTE_COUNT];
        while let Ok(read_byte_count) = source_stream.read(&mut read_bytes) {
            if read_byte_count == 0 {
                return;
            }
            if reader_is_dropping_bytes.load(Ordering::SeqCst) {
                continue;
            }
            let chunk = (
                Instant::now() + one_way_delay,
                read_bytes[..read_byte_count].to_vec(),
            );
            if chunk_sender.send(chunk).is_err() {
                return;
            }
        }
    });
    thread::spawn(move || {
        for (arrives_at, chunk_bytes) in chunk_receiver {
            thread::sleep(arrives_at.saturating_duration_since(Instant::now()));
            if let Some(byte_hold) = &byte_hold {
                byte_hold.wait_until_released();
            }
            if destination_stream.write_all(&chunk_bytes).is_err() {
                return;
            }
        }
        if !is_dropping_bytes.load(Ordering::SeqCst) {
            let _ = destination_stream.shutdown(Shutdown::Write);
        }
    });
}
