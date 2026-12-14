//! The Wayland backend, through `ext-data-control` or `wlr-data-control`.

use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use wayland_client::backend::{ObjectId, WaylandError};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_callback::{self, WlCallback};
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, event_created_child};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1::{self, ExtDataControlDeviceV1},
    ext_data_control_manager_v1::ExtDataControlManagerV1,
    ext_data_control_offer_v1::{self, ExtDataControlOfferV1},
    ext_data_control_source_v1::{self, ExtDataControlSourceV1},
};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1::{self, ZwlrDataControlDeviceV1},
    zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
    zwlr_data_control_offer_v1::{self, ZwlrDataControlOfferV1},
    zwlr_data_control_source_v1::{self, ZwlrDataControlSourceV1},
};

use super::unix::{
    FILES, HTML, Items, PNG, RTF, TEXT, TIMEOUT, Waker, Wakeup, image, image_names, native_items,
    os, poll, waker,
};
use super::{Backend, Failure, Kind};
use crate::error::{Error, ErrorKind, Result};
use crate::{Image, Options, Selection};

const WRITERS: usize = 4;

/// One object of `ext-data-control`, or the same object of `wlr-data-control`.
enum Family<E, W> {
    Ext(E),
    Wlr(W),
}

/// Runs `$body` on the inner object, whichever protocol it belongs to.
/// In the second form, `$wrap` wraps a value of the same protocol in `Family`.
macro_rules! both {
    ($value:expr, $inner:pat => $body:expr) => {
        match $value {
            Family::Ext($inner) => $body,
            Family::Wlr($inner) => $body,
        }
    };
    ($value:expr, $inner:pat, $wrap:ident => $body:expr) => {
        match $value {
            Family::Ext($inner) => {
                let $wrap = Family::Ext;
                $body
            }
            Family::Wlr($inner) => {
                let $wrap = Family::Wlr;
                $body
            }
        }
    };
}

type Control = Family<
    (ExtDataControlManagerV1, ExtDataControlDeviceV1),
    (ZwlrDataControlManagerV1, ZwlrDataControlDeviceV1),
>;
type Source = Family<ExtDataControlSourceV1, ZwlrDataControlSourceV1>;
type Offer = Family<ExtDataControlOfferV1, ZwlrDataControlOfferV1>;
/// The MIME types of an offer, in the order the compositor sent them.
type Mimes = Mutex<Vec<String>>;

impl Offer {
    fn mimes(&self) -> Vec<String> {
        both!(self, offer => offer.data::<Mimes>().map(|mimes| {
            mimes.lock().unwrap_or_else(PoisonError::into_inner).clone()
        }))
        .unwrap_or_default()
    }

    fn destroy(&self) {
        both!(self, offer => offer.destroy());
    }
}

pub(crate) struct Wayland {
    sensitive: bool,
    commands: Sender<Command>,
    waker: Waker,
    thread: Mutex<Option<JoinHandle<()>>>,
    failure: Failure,
}

enum Command {
    Formats(Sender<Vec<String>>),
    /// Receive this MIME type, if the offer has it.
    Get(String, Sender<Result<Option<io::PipeReader>>>),
    /// Replace the selection with these MIME types. None clears it.
    Set(Items<String>, Sender<()>),
    Exit,
}

impl Wayland {
    pub(crate) fn new(options: &Options, failure: Failure) -> Result<Wayland> {
        let no_backend =
            |e: &dyn std::fmt::Display| Error::new(ErrorKind::NoBackend, e.to_string());
        let conn = Connection::connect_to_env().map_err(|e| no_backend(&e))?;
        Self::from_connection(conn, options, failure)
    }

    fn from_connection(conn: Connection, options: &Options, failure: Failure) -> Result<Wayland> {
        let no_backend =
            |e: &dyn std::fmt::Display| Error::new(ErrorKind::NoBackend, e.to_string());
        let (globals, mut queue) =
            registry_queue_init::<State>(&conn).map_err(|e| no_backend(&e))?;
        let qh = queue.handle();
        let manager: Family<ExtDataControlManagerV1, ZwlrDataControlManagerV1> =
            match globals.bind(&qh, 1..=1, ()) {
                Ok(manager) => Family::Ext(manager),
                Err(_) => Family::Wlr(
                    globals
                        .bind(&qh, 1..=2, ())
                        .map_err(|_| no_backend(&"the compositor has no data control protocol"))?,
                ),
            };
        if options.selection == Selection::Secondary {
            return Err(Error::new(
                ErrorKind::Unsupported,
                "Wayland has no secondary selection",
            ));
        }
        let seat: WlSeat = globals
            .bind(&qh, 1..=1, ())
            .map_err(|_| no_backend(&"the compositor has no seat"))?;
        let control: Control = both!(manager, manager, wrap => {
            let device = manager.get_data_device(&seat, &qh, ());
            wrap((manager, device))
        });
        let primary = options.selection == Selection::Primary;
        let mut state = State {
            primary,
            has_primary: false,
            offer: None,
            source: None,
            retired: Vec::new(),
            synced: true,
            finished: false,
            writers: Writers::spawn()?,
        };
        queue.roundtrip(&mut state).map_err(os)?;
        if primary && !state.has_primary {
            return Err(Error::new(
                ErrorKind::Unsupported,
                "the compositor has no primary selection",
            ));
        }
        let (waker, wakeup) = waker().map_err(os)?;
        let (commands, receiver) = mpsc::channel();
        let event_thread = EventThread {
            conn,
            queue,
            qh,
            control,
            state,
            pending: None,
        };
        let thread_failure = Arc::clone(&failure);
        let thread = thread::Builder::new()
            .name("rclipboard-wayland".to_owned())
            .spawn(move || event_thread.run(&receiver, &wakeup, &thread_failure))
            .map_err(os)?;
        Ok(Wayland {
            sensitive: options.sensitive,
            commands,
            waker,
            thread: Mutex::new(Some(thread)),
            failure,
        })
    }

    fn request<T>(&self, command: impl FnOnce(Sender<T>) -> Command) -> Result<T> {
        let (reply, result) = mpsc::channel();
        self.commands
            .send(command(reply))
            .map_err(|_| self.stopped())?;
        self.waker.wake();
        result.recv().map_err(|_| self.stopped())
    }

    /// The index and bytes of the first of `mimes` in the current offer.
    /// Each name is checked against the offer at the time of its request.
    fn get_first(&self, mimes: &[&str]) -> Result<Option<(usize, Vec<u8>)>> {
        for (index, &mime) in mimes.iter().enumerate() {
            if let Some(pipe) = self.request(|reply| Command::Get(mime.to_owned(), reply))?? {
                return read_all(pipe).map(|data| Some((index, data)));
            }
        }
        Ok(None)
    }

    /// The error after the event thread stopped. It waits for the thread,
    /// which can drop a reply before it stores its error.
    fn stopped(&self) -> Error {
        let mut thread = self.thread.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(thread) = thread.take() {
            let _ = thread.join();
        }
        let message = self
            .failure
            .get_or_init(|| "the Wayland event thread stopped".to_owned());
        Error::new(ErrorKind::Disconnected, message.clone())
    }
}

impl Backend for Wayland {
    fn formats(&self) -> Result<Vec<String>> {
        self.request(Command::Formats)
    }

    fn get(&self, kind: Kind<'_>) -> Result<Option<Vec<u8>>> {
        let mimes: &[&str] = match kind {
            Kind::Text => &[TEXT, "UTF8_STRING", "text/plain"],
            Kind::Html => &[HTML],
            Kind::Rtf => &RTF,
            Kind::Png => &[PNG],
            Kind::Files => &FILES,
            // `formats()` can return a peer's name grown by U+FFFD replacements.
            Kind::Raw(name) if !fits(name) => return Ok(None),
            Kind::Raw(ref name) => std::slice::from_ref(name),
        };
        Ok(self.get_first(mimes)?.map(|(_, data)| data))
    }

    fn get_image(&self) -> Result<Option<Image>> {
        Ok(self.get_first(&image_names())?.map(image))
    }

    fn set(&self, items: &[(Kind<'_>, &[u8])]) -> Result<()> {
        for (kind, _) in items {
            // libwayland-server drops a client whose requests overflow its
            // 4096-byte buffer, and `set` sends one `offer` per name back to back.
            // RFC 6838 limits a type and a subtype to 127 characters each.
            if let Kind::Raw(name) = kind
                && (!fits(name) || name.len() > 255)
            {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "a Wayland MIME type has a NUL or is longer than 255 bytes",
                ));
            }
        }
        let items = native_items(items, &[TEXT], self.sensitive);
        // The compositor sends every reader the whole offer at once, and
        // libwayland-server drops a client it cannot write that burst to
        // (about 190 KB in testing). Each `offer` event is 12 bytes plus the
        // padded name.
        let burst: usize = items
            .iter()
            .map(|(mime, _)| 12 + (mime.len() + 1).next_multiple_of(4))
            .sum();
        if burst > 64 * 1024 {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "the Wayland MIME types add up to more than 64 KiB",
            ));
        }
        self.request(|reply| Command::Set(items, reply))
    }
}

impl Drop for Wayland {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Exit);
        self.waker.wake();
        let thread = self
            .thread
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(thread) = thread.take() {
            let _ = thread.join();
        }
    }
}

/// Sends the queued requests. A full socket is not an error: wait until the
/// compositor reads, with the no-progress limit.
fn flush(conn: &Connection) -> Result<()> {
    loop {
        match conn.flush() {
            Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {
                let backend = conn.backend();
                let [ready] = poll(
                    [backend.poll_fd()],
                    libc::POLLOUT,
                    Some(Instant::now() + TIMEOUT),
                )
                .map_err(os)?;
                if !ready {
                    return Err(Error::new(
                        ErrorKind::Timeout,
                        "the compositor stopped reading requests",
                    ));
                }
            }
            result => return result.map_err(os),
        }
    }
}

/// Whether a MIME type can go in a request. The protocol code panics on a NUL,
/// and a message holds at most 4096 bytes: an 8-byte header, a 4-byte length,
/// the name and its NUL.
fn fits(mime: &str) -> bool {
    !mime.contains('\0') && mime.len() < 4096 - 12
}

/// Reads a pipe to its end, with the no-progress limit.
fn read_all(pipe: io::PipeReader) -> Result<Vec<u8>> {
    set_nonblocking(&pipe).map_err(os)?;
    let mut pipe = pipe;
    let mut data = Vec::new();
    let mut buf = vec![0; 64 * 1024];
    loop {
        match pipe.read(&mut buf) {
            Ok(0) => return Ok(data),
            Ok(n) => data.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                let [ready] = poll([pipe.as_fd()], libc::POLLIN, Some(Instant::now() + TIMEOUT))
                    .map_err(os)?;
                if !ready {
                    return Err(Error::new(
                        ErrorKind::Timeout,
                        "the Wayland selection owner sent no data",
                    ));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(os(e)),
        }
    }
}

fn set_nonblocking(fd: &impl AsRawFd) -> io::Result<()> {
    let fd = fd.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The fixed pool of threads that write our data to `send` fds.
struct Writers {
    jobs: Sender<(OwnedFd, Arc<[u8]>)>,
    idle: Arc<AtomicUsize>,
}

impl Writers {
    fn spawn() -> Result<Writers> {
        let (jobs, receiver) = mpsc::channel::<(OwnedFd, Arc<[u8]>)>();
        let receiver = Arc::new(Mutex::new(receiver));
        let idle = Arc::new(AtomicUsize::new(0));
        let (ready, workers_ready) = mpsc::channel();
        for _ in 0..WRITERS {
            let receiver = Arc::clone(&receiver);
            let idle = Arc::clone(&idle);
            let ready = ready.clone();
            thread::Builder::new()
                .name("rclipboard-wayland-writer".to_owned())
                .spawn(move || {
                    block_sigpipe();
                    idle.fetch_add(1, Ordering::SeqCst);
                    let _ = ready.send(());
                    loop {
                        let job = receiver
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .recv();
                        let Ok((fd, data)) = job else {
                            return;
                        };
                        write_all(fd, &data);
                        idle.fetch_add(1, Ordering::SeqCst);
                    }
                })
                .map_err(os)?;
        }
        drop(ready);
        for _ in 0..WRITERS {
            workers_ready.recv().map_err(os)?;
        }
        Ok(Writers { jobs, idle })
    }

    /// Hands the fd to an idle writer. If all are busy, the fd closes here.
    fn write(&self, fd: OwnedFd, data: Arc<[u8]>) {
        let mut idle = self.idle.load(Ordering::SeqCst);
        while idle > 0 {
            match self.idle.compare_exchange_weak(
                idle,
                idle - 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => {
                    let _ = self.jobs.send((fd, data));
                    return;
                }
                Err(now) => idle = now,
            }
        }
    }
}

fn block_sigpipe() {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGPIPE);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    }
}

/// Writes the data to a `send` fd. A failure or a stall only ends this transfer.
fn write_all(fd: OwnedFd, data: &[u8]) {
    // NetBSD sends SIGPIPE for a pipe write to the process, not the thread.
    #[cfg(target_os = "netbsd")]
    unsafe {
        libc::fcntl(fd.as_raw_fd(), libc::F_SETNOSIGPIPE, 1);
    }
    if set_nonblocking(&fd).is_err() {
        return;
    }
    let mut file = std::fs::File::from(fd);
    let mut rest = data;
    while !rest.is_empty() {
        match file.write(rest) {
            Ok(n) => rest = &rest[n..],
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                let deadline = Some(Instant::now() + TIMEOUT);
                if !matches!(poll([file.as_fd()], libc::POLLOUT, deadline), Ok([true])) {
                    return;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

struct State {
    primary: bool,
    /// The compositor sent a primary selection event, so it supports it.
    has_primary: bool,
    /// The current offer of the configured selection.
    offer: Option<Offer>,
    source: Option<(Source, Items<String>)>,
    /// Replaced sources stay alive until the compositor cancels them.
    retired: Vec<(Source, Items<String>)>,
    synced: bool,
    finished: bool,
    writers: Writers,
}

impl State {
    fn selection(&mut self, primary: bool, offer: Option<Offer>) {
        self.has_primary |= primary;
        if primary == self.primary {
            if let Some(old) = std::mem::replace(&mut self.offer, offer) {
                old.destroy();
            }
        } else if let Some(offer) = offer {
            offer.destroy();
        }
    }

    fn send(&mut self, id: &ObjectId, mime: &str, fd: OwnedFd) {
        let data = self
            .source
            .iter()
            .chain(&self.retired)
            .find(|(source, _)| both!(source, source => source.id()) == *id)
            .and_then(|(_, items)| items.iter().find(|(name, _)| name == mime))
            .map(|(_, data)| Arc::clone(data));
        if let Some(data) = data {
            self.writers.write(fd, data);
        }
    }

    fn cancelled(&mut self, id: &ObjectId) {
        let matches =
            |(source, _): &(Source, Items<String>)| both!(source, source => source.id()) == *id;
        if self.source.as_ref().is_some_and(matches) {
            let (source, _) = self.source.take().unwrap();
            both!(source, source => source.destroy());
        } else if let Some(index) = self.retired.iter().position(matches) {
            let (source, _) = self.retired.remove(index);
            both!(source, source => source.destroy());
        }
    }

    fn replace_source(&mut self, source: Option<Source>, items: Items<String>) {
        if let Some(old) = self.source.take() {
            self.retired.push(old);
        }
        self.source = source.map(|source| (source, items));
    }
}

struct EventThread {
    conn: Connection,
    queue: EventQueue<State>,
    qh: QueueHandle<State>,
    control: Control,
    state: State,
    /// The reply of a write that waits for its sync.
    pending: Option<Sender<()>>,
}

impl EventThread {
    fn run(mut self, commands: &Receiver<Command>, wakeup: &Wakeup, failure: &Failure) {
        if let Err(error) = self.serve(commands, wakeup) {
            let _ = failure.set(format!("Wayland connection failed: {error}"));
        }
    }

    fn serve(&mut self, commands: &Receiver<Command>, wakeup: &Wakeup) -> Result<()> {
        loop {
            self.queue.dispatch_pending(&mut self.state).map_err(os)?;
            if self.state.finished {
                return Err(os("the compositor ended the data control device"));
            }
            if self.state.synced
                && let Some(reply) = self.pending.take()
            {
                let _ = reply.send(());
            }
            if self.pending.is_none() {
                match commands.try_recv() {
                    Ok(Command::Exit) | Err(TryRecvError::Disconnected) => return Ok(()),
                    Ok(command) => {
                        self.command(command)?;
                        continue;
                    }
                    Err(TryRecvError::Empty) => {}
                }
            }
            flush(&self.conn)?;
            let Some(guard) = self.queue.prepare_read() else {
                continue;
            };
            let [events, _] =
                poll([guard.connection_fd(), wakeup.fd()], libc::POLLIN, None).map_err(os)?;
            if events {
                match guard.read() {
                    Ok(_) => {}
                    Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(os(e)),
                }
            }
            wakeup.drain();
        }
    }

    fn command(&mut self, command: Command) -> Result<()> {
        match command {
            Command::Formats(reply) => {
                let _ = reply.send(
                    self.state
                        .offer
                        .as_ref()
                        .map(Offer::mimes)
                        .unwrap_or_default(),
                );
            }
            Command::Get(mime, reply) => {
                let pipe = self.receive(mime);
                // A flush error means that the connection failed, so it stops the thread.
                flush(&self.conn)?;
                let _ = reply.send(pipe.map(|pipe| pipe.map(|(reader, _writer)| reader)));
            }
            Command::Set(items, reply) => {
                let mimes = (!items.is_empty()).then_some(&items);
                let primary = self.state.primary;
                let source: Option<Source> = both!(&self.control, (manager, device), wrap => {
                    let source = mimes.map(|mimes| {
                        let source = manager.create_data_source(&self.qh, ());
                        for (mime, _) in mimes {
                            source.offer(mime.clone());
                        }
                        source
                    });
                    if primary {
                        device.set_primary_selection(source.as_ref());
                    } else {
                        device.set_selection(source.as_ref());
                    }
                    source.map(wrap)
                });
                self.state.replace_source(source, items);
                self.conn.display().sync(&self.qh, ());
                self.state.synced = false;
                self.pending = Some(reply);
            }
            Command::Exit => {}
        }
        Ok(())
    }

    /// Requests this MIME type into a new pipe. Keep the write end until the
    /// request is flushed.
    fn receive(&self, mime: String) -> Result<Option<(io::PipeReader, io::PipeWriter)>> {
        let Some(offer) = &self.state.offer else {
            return Ok(None);
        };
        if !offer.mimes().contains(&mime) {
            return Ok(None);
        }
        let (reader, writer) = io::pipe().map_err(os)?;
        both!(offer, offer => offer.receive(mime, writer.as_fd()));
        Ok(Some((reader, writer)))
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut State,
        _: &WlRegistry,
        _: <WlRegistry as Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(
        _: &mut State,
        _: &WlSeat,
        _: <WlSeat as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
    }
}

impl Dispatch<WlCallback, ()> for State {
    fn event(
        state: &mut State,
        _: &WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.synced = true;
        }
    }
}

/// The `Dispatch` implementations for one data control protocol.
macro_rules! dispatch {
    ($variant:ident, $manager:ty, $device:ident::$Device:ident, $source:ident::$Source:ident, $offer:ident::$Offer:ident) => {
        impl Dispatch<$manager, ()> for State {
            fn event(
                _: &mut State,
                _: &$manager,
                _: <$manager as Proxy>::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<State>,
            ) {
            }
        }

        impl Dispatch<$Device, ()> for State {
            fn event(
                state: &mut State,
                _: &$Device,
                event: $device::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<State>,
            ) {
                match event {
                    $device::Event::Selection { id } => {
                        state.selection(false, id.map(Family::$variant))
                    }
                    $device::Event::PrimarySelection { id } => {
                        state.selection(true, id.map(Family::$variant))
                    }
                    $device::Event::Finished => state.finished = true,
                    _ => {}
                }
            }

            event_created_child!(State, $Device, [
                $device::EVT_DATA_OFFER_OPCODE => ($Offer, Mimes::default()),
            ]);
        }

        impl Dispatch<$Source, ()> for State {
            fn event(
                state: &mut State,
                source: &$Source,
                event: $source::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<State>,
            ) {
                match event {
                    $source::Event::Send { mime_type, fd } => {
                        state.send(&source.id(), &mime_type, fd)
                    }
                    $source::Event::Cancelled => state.cancelled(&source.id()),
                    _ => {}
                }
            }
        }

        impl Dispatch<$Offer, Mimes> for State {
            fn event(
                _: &mut State,
                _: &$Offer,
                event: $offer::Event,
                mimes: &Mimes,
                _: &Connection,
                _: &QueueHandle<State>,
            ) {
                if let $offer::Event::Offer { mime_type } = event {
                    mimes
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(mime_type);
                }
            }
        }
    };
}

dispatch!(
    Ext,
    ExtDataControlManagerV1,
    ext_data_control_device_v1::ExtDataControlDeviceV1,
    ext_data_control_source_v1::ExtDataControlSourceV1,
    ext_data_control_offer_v1::ExtDataControlOfferV1
);
dispatch!(
    Wlr,
    ZwlrDataControlManagerV1,
    zwlr_data_control_device_v1::ZwlrDataControlDeviceV1,
    zwlr_data_control_source_v1::ZwlrDataControlSourceV1,
    zwlr_data_control_offer_v1::ZwlrDataControlOfferV1
);

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc::Receiver;

    use wayland_protocols_wlr::data_control::v1::server::{
        zwlr_data_control_device_v1::{self, ZwlrDataControlDeviceV1},
        zwlr_data_control_manager_v1::{self, ZwlrDataControlManagerV1},
        zwlr_data_control_offer_v1::ZwlrDataControlOfferV1,
        zwlr_data_control_source_v1::ZwlrDataControlSourceV1,
    };
    use wayland_server::{
        Client, DataInit, Dispatch, Display, DisplayHandle, GlobalDispatch, New, Resource,
        backend::{ClientData as ServerClientData, ClientId, DisconnectReason},
        protocol::wl_seat::WlSeat as ServerSeat,
    };

    #[test]
    fn pending_send_survives_source_replacement() {
        let (server_socket, client_socket) = UnixStream::pair().unwrap();
        let mut compositor = Compositor::new(server_socket);
        let conn = Connection::from_socket(client_socket).unwrap();
        let wayland = Wayland::from_connection(
            conn,
            &Options::default(),
            Arc::new(std::sync::OnceLock::new()),
        )
        .unwrap();

        wayland.set(&[(Kind::Text, b"alpha")]).unwrap();
        wayland.set(&[(Kind::Text, b"beta")]).unwrap();
        wayland.set(&[(Kind::Text, b"gamma")]).unwrap();

        for expected in [b"alpha".as_slice(), b"beta".as_slice()] {
            let mut reader = compositor.transfers.recv().unwrap();
            let mut data = Vec::new();
            reader.read_to_end(&mut data).unwrap();
            assert_eq!(data, expected);
        }
        drop(wayland);
        compositor.stop().unwrap();
    }

    #[test]
    fn dead_compositor_disconnects_the_clipboard() {
        let (server_socket, client_socket) = UnixStream::pair().unwrap();
        let mut compositor = Compositor::new(server_socket);
        let failure = Failure::default();
        let conn = Connection::from_socket(client_socket).unwrap();
        let wayland =
            Wayland::from_connection(conn, &Options::default(), Arc::clone(&failure)).unwrap();
        let clipboard = crate::Clipboard {
            backend: Box::new(wayland),
            failure,
        };
        clipboard.set_text("alpha").unwrap();

        // The compositor thread drops its display, which closes the client socket.
        compositor.stop().unwrap();
        let error = clipboard.set_text("beta").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Disconnected, "{error}");
        let error = clipboard.get_text().unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Disconnected, "{error}");
        assert!(
            error
                .to_string()
                .starts_with("disconnected: Wayland connection failed:"),
            "{error}"
        );

        let (server_socket, client_socket) = UnixStream::pair().unwrap();
        let mut compositor = Compositor::new(server_socket);
        let conn = Connection::from_socket(client_socket).unwrap();
        let wayland =
            Wayland::from_connection(conn, &Options::default(), Failure::default()).unwrap();
        wayland.set(&[(Kind::Text, b"gamma")]).unwrap();
        drop(wayland);
        compositor.stop().unwrap();
    }

    // On Linux, a peer's `shutdown(SHUT_RD)` makes the client's writes fail
    // with EPIPE. The BSDs accept the writes.
    #[cfg(target_os = "linux")]
    #[test]
    fn failed_read_request_disconnects_the_clipboard() {
        use std::net::Shutdown;

        let (server_socket, client_socket) = UnixStream::pair().unwrap();
        // This copy keeps the socket open after the compositor closes its own.
        let server_copy = server_socket.try_clone().unwrap();
        let mut compositor = Compositor::new(server_socket);
        let failure = Failure::default();
        let conn = Connection::from_socket(client_socket).unwrap();
        let wayland =
            Wayland::from_connection(conn, &Options::default(), Arc::clone(&failure)).unwrap();
        let clipboard = crate::Clipboard {
            backend: Box::new(wayland),
            failure,
        };
        assert_eq!(clipboard.formats().unwrap(), [TEXT]);

        // The client sees no hangup, so only the flush of its next request fails.
        compositor.stop().unwrap();
        server_copy.shutdown(Shutdown::Read).unwrap();
        let error = clipboard.get_text().unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Disconnected, "{error}");
        let error = clipboard.formats().unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Disconnected, "{error}");
    }

    type ServerSource = ZwlrDataControlSourceV1;

    struct ServerState {
        source: Option<ServerSource>,
        transfers: mpsc::Sender<io::PipeReader>,
    }

    struct Compositor {
        stop: UnixStream,
        thread: Option<JoinHandle<io::Result<()>>>,
        transfers: Receiver<io::PipeReader>,
    }

    impl Compositor {
        fn new(socket: UnixStream) -> Compositor {
            let mut display = Display::<ServerState>::new().unwrap();
            let mut handle = display.handle();
            let _ = handle.create_global::<ServerState, ServerSeat, _>(1, ());
            let _ = handle.create_global::<ServerState, ZwlrDataControlManagerV1, _>(1, ());
            handle
                .insert_client(socket, Arc::new(TestClientData))
                .unwrap();

            let (transfer_sender, transfers) = mpsc::channel();
            let mut state = ServerState {
                source: None,
                transfers: transfer_sender,
            };
            let (stop, wake) = UnixStream::pair().unwrap();
            let thread = thread::spawn(move || {
                loop {
                    let mut fds = [
                        libc::pollfd {
                            fd: display.as_fd().as_raw_fd(),
                            events: libc::POLLIN,
                            revents: 0,
                        },
                        libc::pollfd {
                            fd: wake.as_raw_fd(),
                            events: libc::POLLIN,
                            revents: 0,
                        },
                    ];
                    let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, -1) };
                    if ready < 0 {
                        let error = io::Error::last_os_error();
                        if error.kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        return Err(error);
                    }
                    if fds[1].revents & libc::POLLIN != 0 {
                        return Ok(());
                    }
                    if fds[0].revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP) != 0 {
                        display.dispatch_clients(&mut state)?;
                        display.flush_clients()?;
                    }
                }
            });
            Compositor {
                stop,
                thread: Some(thread),
                transfers,
            }
        }

        fn stop(&mut self) -> io::Result<()> {
            self.stop.write_all(&[1])?;
            if let Some(thread) = self.thread.take() {
                thread
                    .join()
                    .map_err(|_| io::Error::other("the test compositor thread panicked"))??;
            }
            Ok(())
        }
    }

    impl Drop for Compositor {
        fn drop(&mut self) {
            if self.thread.is_some() {
                let _ = self.stop.write_all(&[1]);
                if let Some(thread) = self.thread.take() {
                    let _ = thread.join();
                }
            }
        }
    }

    struct TestClientData;

    impl ServerClientData for TestClientData {
        fn initialized(&self, _: ClientId) {}

        fn disconnected(&self, _: ClientId, _: DisconnectReason) {}
    }

    impl GlobalDispatch<ServerSeat, ()> for ServerState {
        fn bind(
            _: &mut ServerState,
            _: &DisplayHandle,
            _: &Client,
            resource: New<ServerSeat>,
            _: &(),
            data_init: &mut DataInit<'_, ServerState>,
        ) {
            data_init.init(resource, ());
        }
    }

    impl Dispatch<ServerSeat, ()> for ServerState {
        fn request(
            _: &mut ServerState,
            _: &Client,
            _: &ServerSeat,
            _: <ServerSeat as Resource>::Request,
            _: &(),
            _: &DisplayHandle,
            _: &mut DataInit<'_, ServerState>,
        ) {
        }
    }

    impl GlobalDispatch<ZwlrDataControlManagerV1, ()> for ServerState {
        fn bind(
            _: &mut ServerState,
            _: &DisplayHandle,
            _: &Client,
            resource: New<ZwlrDataControlManagerV1>,
            _: &(),
            data_init: &mut DataInit<'_, ServerState>,
        ) {
            data_init.init(resource, ());
        }
    }

    impl Dispatch<ZwlrDataControlManagerV1, ()> for ServerState {
        fn request(
            _: &mut ServerState,
            client: &Client,
            _: &ZwlrDataControlManagerV1,
            request: zwlr_data_control_manager_v1::Request,
            _: &(),
            handle: &DisplayHandle,
            data_init: &mut DataInit<'_, ServerState>,
        ) {
            match request {
                zwlr_data_control_manager_v1::Request::CreateDataSource { id } => {
                    data_init.init(id, ());
                }
                zwlr_data_control_manager_v1::Request::GetDataDevice { id, .. } => {
                    // Each new device starts with a text selection.
                    let device = data_init.init(id, ());
                    let offer = client
                        .create_resource::<ZwlrDataControlOfferV1, (), ServerState>(
                            handle,
                            device.version(),
                            (),
                        )
                        .unwrap();
                    device.data_offer(&offer);
                    offer.offer(TEXT.to_owned());
                    device.selection(Some(&offer));
                }
                _ => {}
            }
        }
    }

    impl Dispatch<ZwlrDataControlDeviceV1, ()> for ServerState {
        fn request(
            state: &mut ServerState,
            _: &Client,
            _: &ZwlrDataControlDeviceV1,
            request: zwlr_data_control_device_v1::Request,
            _: &(),
            _: &DisplayHandle,
            _: &mut DataInit<'_, ServerState>,
        ) {
            if let zwlr_data_control_device_v1::Request::SetSelection { source, .. } = request
                && let Some(old) = std::mem::replace(&mut state.source, source)
            {
                let (reader, writer) = io::pipe().unwrap();
                old.send(TEXT.to_owned(), writer.as_fd());
                old.cancelled();
                state.transfers.send(reader).unwrap();
            }
        }
    }

    impl Dispatch<ServerSource, ()> for ServerState {
        fn request(
            _: &mut ServerState,
            _: &Client,
            _: &ServerSource,
            _: <ServerSource as Resource>::Request,
            _: &(),
            _: &DisplayHandle,
            _: &mut DataInit<'_, ServerState>,
        ) {
        }
    }

    impl Dispatch<ZwlrDataControlOfferV1, ()> for ServerState {
        fn request(
            _: &mut ServerState,
            _: &Client,
            _: &ZwlrDataControlOfferV1,
            _: <ZwlrDataControlOfferV1 as Resource>::Request,
            _: &(),
            _: &DisplayHandle,
            _: &mut DataInit<'_, ServerState>,
        ) {
        }
    }
}
