// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Unix datagram socket transport.
use alloc::{sync::Arc, vec::Vec};

use async_channel::{TryRecvError, TrySendError};
use kerrno::{KError, KResult};
use kio::{IoBufMut, Read, Write};
use kpoll::{IoEvents, PollContext, PollRegisterError, PollSet, Pollable};
use ksync::{Mutex, RwLock};

use crate::{
    AncillaryData, ConnectOptions, RecvFlags, RecvOptions, SendOptions, SocketAddrEx,
    general::GeneralOptions,
    options::{Configurable, GetSocketOption, OptionHandled, PeerCredentials, SetSocketOption},
    unix::{UnixAddr, UnixTransport, UnixTransportOps, lookup_bind_entry},
};

/// Minimum receive-queue depth (messages) for a datagram socket.
const DGRAM_QUEUE_MIN: usize = 16;
/// Maximum receive-queue depth (messages) for a datagram socket.
const DGRAM_QUEUE_MAX: usize = 4096;
/// Nominal datagram truesize used to translate `SO_RCVBUF` bytes into a queue
/// depth.
///
/// Linux bounds `unix_dgram` receive queues by `sk_rcvbuf` bytes; this transport
/// approximates that with a message-count bound on the `async_channel`, assuming
/// a nominal 2 KiB datagram. Bring-up limitation: the bound is count-based, not
/// byte-based, and is fixed when the queue is created (a later `SO_RCVBUF` change
/// does not resize it). It still caps the memory an undrained socket can pin,
/// which an unbounded queue could not.
const DGRAM_NOMINAL_TRUESIZE: u64 = 2048;

/// Translates a receive-buffer size in bytes into a bounded queue depth.
fn dgram_queue_capacity(receive_buffer_bytes: u64) -> usize {
    ((receive_buffer_bytes / DGRAM_NOMINAL_TRUESIZE) as usize)
        .clamp(DGRAM_QUEUE_MIN, DGRAM_QUEUE_MAX)
}

pub(crate) struct Datagram {
    pub(crate) data: Vec<u8>,
    pub(crate) ancillary: Vec<AncillaryData>,
    pub(crate) sender: UnixAddr,
    pub(crate) sender_credentials: Option<crate::SenderCredentials>,
}

pub(crate) struct Channel {
    pub(crate) tx: async_channel::Sender<Datagram>,
    pub(crate) poll: Arc<PollSet>,
    /// Established only for socketpair peers; datagram `bind` and `connect`
    /// leave Linux `sk_peer_pid` unset.
    pub(crate) peer_credentials: PeerCredentials,
}

pub(crate) struct Bind {
    tx: async_channel::Sender<Datagram>,
    poll: Arc<PollSet>,
}
impl Bind {
    fn connect(&self) -> Channel {
        let tx = self.tx.clone();
        Channel {
            tx,
            poll: self.poll.clone(),
            peer_credentials: PeerCredentials::none(),
        }
    }
}

pub struct DgramTransport {
    rx: Mutex<Option<(async_channel::Receiver<Datagram>, Arc<PollSet>)>>,
    peer: RwLock<Option<Channel>>,
    local_addr: RwLock<UnixAddr>,
    bind_slot: Mutex<Option<Arc<Mutex<Option<Bind>>>>>,
    poll_state: Arc<PollSet>,
    /// Poll set of the destination a blocking `send` last found full. `register`
    /// waits on it for transmit readiness so a sender blocks on the receiver's
    /// queue (which `recv` wakes) rather than spinning on its own readiness.
    send_wait: Mutex<Option<Arc<PollSet>>>,
    options: GeneralOptions,
}
impl Default for DgramTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl DgramTransport {
    /// Returns InvalidInput when polled: datagram sockets cannot accept.
    pub async fn accept(&self, _nonblocking: bool) -> KResult<(UnixTransport, UnixAddr)> {
        Err(KError::InvalidInput)
    }

    pub fn new() -> Self {
        DgramTransport {
            rx: Mutex::new(None),
            peer: RwLock::new(None),
            local_addr: RwLock::new(UnixAddr::Unbound),
            bind_slot: Mutex::new(None),
            poll_state: Arc::default(),
            send_wait: Mutex::new(None),
            options: GeneralOptions::default(),
        }
    }

    fn new_connected(rx: (async_channel::Receiver<Datagram>, Arc<PollSet>), peer: Channel) -> Self {
        DgramTransport {
            rx: Mutex::new(Some(rx)),
            peer: RwLock::new(Some(peer)),
            local_addr: RwLock::new(UnixAddr::Unbound),
            bind_slot: Mutex::new(None),
            poll_state: Arc::default(),
            send_wait: Mutex::new(None),
            options: GeneralOptions::default(),
        }
    }

    /// Creates a connected datagram pair whose endpoints both report the
    /// creator's peer credentials, matching Linux socketpair.
    pub fn new_pair(credentials: PeerCredentials) -> (Self, Self) {
        let capacity = dgram_queue_capacity(GeneralOptions::default().receive_buffer_bytes());
        let (tx1, rx1) = async_channel::bounded(capacity);
        let (tx2, rx2) = async_channel::bounded(capacity);
        let poll1 = Arc::new(PollSet::new());
        let poll2 = Arc::new(PollSet::new());
        let transport1 = DgramTransport::new_connected(
            (rx1, poll1.clone()),
            Channel {
                tx: tx2,
                poll: poll2.clone(),
                peer_credentials: credentials.clone(),
            },
        );
        let transport2 = DgramTransport::new_connected(
            (rx2, poll2.clone()),
            Channel {
                tx: tx1,
                poll: poll1.clone(),
                peer_credentials: credentials,
            },
        );
        (transport1, transport2)
    }
}

impl Configurable for DgramTransport {
    fn get_option_inner(&self, opt: &mut GetSocketOption) -> KResult<OptionHandled> {
        use GetSocketOption as O;

        if self.options.get_option_inner(opt)?.is_yes() {
            return Ok(OptionHandled::Yes);
        }

        match opt {
            O::PassCredentials(_) => {}
            O::PeerCredentials(cred) => {
                **cred = self
                    .peer
                    .read()
                    .as_ref()
                    .map(|channel| channel.peer_credentials.clone())
                    .unwrap_or_default();
            }
            _ => return Ok(OptionHandled::No),
        }
        Ok(OptionHandled::Yes)
    }

    fn set_option_inner(&self, opt: SetSocketOption) -> KResult<OptionHandled> {
        use SetSocketOption as O;

        if self.options.set_option_inner(opt)?.is_yes() {
            return Ok(OptionHandled::Yes);
        }

        match opt {
            O::PassCredentials(_) => {}
            _ => return Ok(OptionHandled::No),
        }
        Ok(OptionHandled::Yes)
    }
}
impl UnixTransportOps for DgramTransport {
    // No `queue_lengths`: `unix_inq_len` reports the head datagram's length for
    // SOCK_DGRAM, but this transport keeps its messages in an
    // `async_channel::Receiver`, which has no peek, so the length is not
    // readable without consuming the message the caller has not asked for. The
    // ioctl answers ENOTTY instead of a zero that a caller would read as an
    // empty queue; reaching the head length needs a peekable queue, which is a
    // separate change (see `docs/design.md`).

    fn bind(&self, slot: &super::BindEntry, local_addr: &UnixAddr) -> KResult {
        let bind_slot_handle = slot.dgram.clone();
        let mut slot = slot.dgram.lock();
        if slot.is_some() {
            return Err(KError::AddrInUse);
        }
        let mut guard = self.rx.lock();
        if guard.is_some() {
            return Err(KError::InvalidInput);
        }
        let (tx, rx) =
            async_channel::bounded(dgram_queue_capacity(self.options.receive_buffer_bytes()));
        let poll = Arc::new(PollSet::new());
        *slot = Some(Bind {
            tx,
            poll: poll.clone(),
        });
        drop(slot);
        *guard = Some((rx, poll));
        self.local_addr.write().clone_from(local_addr);
        *self.bind_slot.lock() = Some(bind_slot_handle);
        self.poll_state.wake();
        Ok(())
    }

    fn connect(
        &self,
        slot: &super::BindEntry,
        _local_addr: &UnixAddr,
        _options: ConnectOptions,
        _credentials: &PeerCredentials,
    ) -> KResult {
        let mut guard = self.peer.write();
        if guard.is_some() {
            return Err(KError::AlreadyConnected);
        }
        *guard = Some(
            slot.dgram
                .lock()
                .as_ref()
                .ok_or(KError::NotConnected)?
                .connect(),
        );
        self.poll_state.wake();
        Ok(())
    }

    fn send(&self, mut src: impl Read, options: SendOptions) -> KResult<usize> {
        let mut message = Vec::new();
        src.read_to_end(&mut message)?;
        let len = message.len();
        let packet = Datagram {
            data: message,
            ancillary: options.ancillary,
            sender: self.local_addr.read().clone(),
            sender_credentials: options.sender_credentials,
        };

        // Resolve the destination queue once. A datagram is delivered whole to a
        // single receiver, so the target cannot change across the poll rounds a
        // blocking send may take while the receiver drains its queue.
        let (tx, poll) = if let Some(addr) = options.to {
            let addr = addr.into_unix()?;
            let cred = kprocess::current_cred();
            lookup_bind_entry(&addr, &cred, |slot| {
                slot.dgram
                    .lock()
                    .as_ref()
                    .map(|bind| (bind.tx.clone(), bind.poll.clone()))
                    .ok_or(KError::NotConnected)
            })?
        } else if let Some(chan) = self.peer.read().as_ref() {
            (chan.tx.clone(), chan.poll.clone())
        } else {
            return Err(KError::NotConnected);
        };

        let nonblocking = self.options.nonblocking() || options.flags.nonblocking();
        let mut packet = Some(packet);
        self.options
            .send_poller_with_nonblocking(self, nonblocking, || {
                // The poller replays this closure until it stops reporting
                // `WouldBlock`; keep the datagram across rounds rather than
                // re-reading the caller's buffer.
                let pkt = packet.take().ok_or(KError::InvalidInput)?;
                match tx.try_send(pkt) {
                    Ok(()) => {
                        *self.send_wait.lock() = None;
                        poll.wake();
                        Ok(len)
                    }
                    Err(TrySendError::Full(pkt)) => {
                        // Linux `unix_dgram_sendmsg` returns EAGAIN (or waits)
                        // when the receiver's queue is full instead of growing
                        // it without bound. Record the receiver's poll set so a
                        // blocking send waits for `recv` to free space.
                        packet = Some(pkt);
                        *self.send_wait.lock() = Some(poll.clone());
                        Err(KError::WouldBlock)
                    }
                    Err(TrySendError::Closed(_)) => Err(KError::BrokenPipe),
                }
            })
    }

    fn recv(&self, mut dst: impl Write + IoBufMut, mut options: RecvOptions) -> KResult<usize> {
        self.options
            .recv_poller_with_nonblocking(self, options.flags.nonblocking(), move || {
                let mut guard = self.rx.lock();
                let Some((rx, poll)) = guard.as_mut() else {
                    return Err(KError::NotConnected);
                };

                let Datagram {
                    data,
                    ancillary,
                    sender,
                    sender_credentials,
                } = match rx.try_recv() {
                    Ok(packet) => packet,
                    Err(TryRecvError::Empty) => {
                        return Err(KError::WouldBlock);
                    }
                    Err(TryRecvError::Closed) => {
                        return Ok(0);
                    }
                };
                // Consuming a record frees receive-queue space; wake senders
                // blocked on this queue's poll set (Linux `sock_def_readable`
                // wakes the peer's write waiters when an skb is pulled).
                poll.wake();
                let count = dst.write(&data)?;
                if count < data.len() {
                    warn!("UDP message truncated: {} -> {} bytes", data.len(), count);
                }

                if let Some(from) = options.from.as_mut() {
                    **from = SocketAddrEx::Unix(sender);
                }
                match options.ancillary.as_mut() {
                    Some(dst) => {
                        // Deliver identity before passed files so a short control
                        // buffer cannot spend the credential space on descriptors.
                        if self.options.pass_credentials()
                            && let Some(credentials) = sender_credentials
                        {
                            dst.push(Arc::new(crate::KernelAncillaryData::Credentials(
                                credentials,
                            )));
                        }
                        dst.extend(ancillary);
                    }
                    // The receive gave no control buffer: the datagram is consumed
                    // either way, but its control data cannot be delivered. Report
                    // the loss so the caller sets `MSG_CTRUNC`, like Linux
                    // `__scm_recv_common`, which also covers `SO_PASSCRED` sender
                    // credentials and not only passed file descriptions.
                    None => {
                        let exposes_credentials =
                            self.options.pass_credentials() && sender_credentials.is_some();
                        if (!ancillary.is_empty() || exposes_credentials)
                            && let Some(discarded) = options.ancillary_discarded.as_deref_mut()
                        {
                            *discarded = true;
                        }
                    }
                }

                Ok(if options.flags.contains(RecvFlags::TRUNCATE) {
                    data.len()
                } else {
                    count
                })
            })
    }
}

impl Pollable for DgramTransport {
    fn poll(&self) -> IoEvents {
        let mut events = IoEvents::empty();
        if let Some((rx, _)) = self.rx.lock().as_ref() {
            events.set(IoEvents::IN, !rx.is_empty());
        }
        // A connected datagram socket is writable while the peer's receive queue
        // has room (Linux `unix_dgram_poll` checks `unix_recvq_full`). An
        // unconnected socket reports writable; `send` resolves and re-checks the
        // `sendto` destination queue each round.
        let writable = self
            .peer
            .read()
            .as_ref()
            .is_none_or(|chan| !chan.tx.is_full());
        events.set(IoEvents::OUT, writable);
        events
    }

    fn register(
        &self,
        context: &mut PollContext<'_>,
        events: IoEvents,
    ) -> Result<(), PollRegisterError> {
        if events.contains(IoEvents::IN)
            && let Some((_, poll)) = self.rx.lock().as_ref()
        {
            context.register(poll)?;
        }
        if events.contains(IoEvents::OUT) {
            // Wait on the destination queue a full `send` recorded, falling back
            // to the connected peer. `recv` wakes this same poll set when it
            // frees space, so a blocking sender sleeps instead of spinning.
            let wait = self.send_wait.lock().clone();
            if let Some(poll) = wait {
                context.register(&poll)?;
            } else if let Some(chan) = self.peer.read().as_ref() {
                context.register(&chan.poll)?;
            }
        }
        Ok(())
    }
}

impl Drop for DgramTransport {
    fn drop(&mut self) {
        if let Some(slot) = self.bind_slot.lock().take() {
            *slot.lock() = None;
        }
        if let Some(chan) = self.peer.write().take() {
            chan.poll.wake();
        }
    }
}

unittest::path_mod_test!(tests, "../../ut-tests/unix/dgram/tests.rs");
