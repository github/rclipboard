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
use wayland_client::protocol::wl_registry::{self, WlRegistry};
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
    FILES, HTML, Items, MAX_TRANSFER_BYTES, PNG, RTF, TEXT, TIMEOUT, Waker, Wakeup, append_limited,
    image, image_names, native_items, os, poll, waker,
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

type Manager = Family<ExtDataControlManagerV1, ZwlrDataControlManagerV1>;
/// The data control device of one seat, with the manager that made it.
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
        let manager: Manager = match globals.bind(&qh, 1..=1, ()) {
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
        let seats: Vec<u32> = globals.contents().with_list(|list| {
            list.iter()
                .filter(|global| global.interface == WlSeat::interface().name)
                .map(|global| global.name)
                .collect()
        });
        if seats.is_empty() {
            return Err(no_backend(&"the compositor has no seat"));
        }
        let primary = options.selection == Selection::Primary;
        let mut state = State {
            primary,
            has_primary: false,
            manager,
            seats: Vec::new(),
            sources: Vec::new(),
            synced: true,
            writers: Writers::spawn()?,
        };
        for name in seats {
            state.add_seat(name, &globals.registry().bind(name, 1, &qh, ()), &qh);
        }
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
        let items = native_items(items, &[TEXT, "text/plain", "UTF8_STRING"], self.sensitive);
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
            Ok(n) => append_limited(&mut data, &buf[..n], MAX_TRANSFER_BYTES)?,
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
    manager: Manager,
    /// Writes go to every seat. Reads use the first seat.
    seats: Vec<Seat>,
    /// Our sources stay alive until the compositor cancels them.
    sources: Vec<(Source, Arc<Items<String>>)>,
    synced: bool,
    writers: Writers,
}

struct Seat {
    /// The registry name of the seat global.
    name: u32,
    control: Control,
    /// The current offer of the configured selection on this seat.
    offer: Option<Offer>,
}

impl Seat {
    fn id(&self) -> ObjectId {
        both!(&self.control, (_, device) => device.id())
    }
}

impl State {
    fn add_seat(&mut self, name: u32, seat: &WlSeat, qh: &QueueHandle<State>) {
        let control = both!(&self.manager, manager, wrap => {
            wrap((manager.clone(), manager.get_data_device(seat, qh, ())))
        });
        self.seats.push(Seat {
            name,
            control,
            offer: None,
        });
    }

    /// The current offer of the configured selection, from the first seat.
    fn offer(&self) -> Option<&Offer> {
        self.seats.first()?.offer.as_ref()
    }

    fn selection(&mut self, device: &ObjectId, primary: bool, offer: Option<Offer>) {
        self.has_primary |= primary;
        let seat = self.seats.iter_mut().find(|seat| seat.id() == *device);
        match seat {
            Some(seat) if primary == self.primary => {
                if let Some(old) = std::mem::replace(&mut seat.offer, offer) {
                    old.destroy();
                }
            }
            _ => {
                if let Some(offer) = offer {
                    offer.destroy();
                }
            }
        }
    }

    /// Drops the first seat that matches. A seat goes away with a `finished`
    /// event on its device, a `global_remove` for its name, or both.
    fn remove_seat(&mut self, matches: impl Fn(&Seat) -> bool) {
        if let Some(index) = self.seats.iter().position(matches) {
            let seat = self.seats.remove(index);
            if let Some(offer) = seat.offer {
                offer.destroy();
            }
            both!(seat.control, (_, device) => device.destroy());
        }
    }

    /// Replaces the selection on every seat. Empty items clear it.
    fn set(&mut self, items: Items<String>, qh: &QueueHandle<State>) {
        let items = Arc::new(items);
        let primary = self.primary;
        for seat in &self.seats {
            // A source can serve only one seat.
            let source: Option<Source> = both!(&seat.control, (manager, device), wrap => {
                let source = (!items.is_empty()).then(|| {
                    let source = manager.create_data_source(qh, ());
                    for (mime, _) in items.iter() {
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
            if let Some(source) = source {
                self.sources.push((source, Arc::clone(&items)));
            }
        }
    }

    fn send(&mut self, id: &ObjectId, mime: &str, fd: OwnedFd) {
        let data = self
            .sources
            .iter()
            .find(|(source, _)| both!(source, source => source.id()) == *id)
            .and_then(|(_, items)| items.iter().find(|(name, _)| name == mime))
            .map(|(_, data)| Arc::clone(data));
        if let Some(data) = data {
            self.writers.write(fd, data);
        }
    }

    fn cancelled(&mut self, id: &ObjectId) {
        if let Some(index) = self
            .sources
            .iter()
            .position(|(source, _)| both!(source, source => source.id()) == *id)
        {
            let (source, _) = self.sources.remove(index);
            both!(source, source => source.destroy());
        }
    }
}

struct EventThread {
    conn: Connection,
    queue: EventQueue<State>,
    qh: QueueHandle<State>,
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
            if self.state.seats.is_empty() {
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
                let _ = reply.send(self.state.offer().map(Offer::mimes).unwrap_or_default());
            }
            Command::Get(mime, reply) => {
                let pipe = self.receive(mime);
                // A flush error means that the connection failed, so it stops the thread.
                flush(&self.conn)?;
                let _ = reply.send(pipe.map(|pipe| pipe.map(|(reader, _writer)| reader)));
            }
            Command::Set(items, reply) => {
                self.state.set(items, &self.qh);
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
        let Some(offer) = self.state.offer() else {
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
        state: &mut State,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        qh: &QueueHandle<State>,
    ) {
        match event {
            wl_registry::Event::Global {
                name, interface, ..
            } if interface == WlSeat::interface().name => {
                state.add_seat(name, &registry.bind(name, 1, qh, ()), qh);
            }
            wl_registry::Event::GlobalRemove { name } => {
                state.remove_seat(|seat| seat.name == name);
            }
            _ => {}
        }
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
                device: &$Device,
                event: $device::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<State>,
            ) {
                match event {
                    $device::Event::Selection { id } => {
                        state.selection(&device.id(), false, id.map(Family::$variant))
                    }
                    $device::Event::PrimarySelection { id } => {
                        state.selection(&device.id(), true, id.map(Family::$variant))
                    }
                    $device::Event::Finished => {
                        state.remove_seat(|seat| seat.id() == device.id())
                    }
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
        zwlr_data_control_source_v1::{self, ZwlrDataControlSourceV1},
    };
    use wayland_server::{
        Client, DataInit, Dispatch, Display, DisplayHandle, GlobalDispatch, New, Resource,
        backend::{ClientData as ServerClientData, ClientId, DisconnectReason, GlobalId},
        protocol::wl_seat::WlSeat as ServerSeat,
    };

    fn connect(compositor_seats: usize) -> (Compositor, Wayland) {
        let (server_socket, client_socket) = UnixStream::pair().unwrap();
        let compositor = Compositor::new(server_socket, compositor_seats);
        let conn = Connection::from_socket(client_socket).unwrap();
        let wayland = Wayland::from_connection(
            conn,
            &Options::default(),
            Arc::new(std::sync::OnceLock::new()),
        )
        .unwrap();
        (compositor, wayland)
    }

    #[test]
    fn pending_send_survives_source_replacement() {
        let (mut compositor, wayland) = connect(1);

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
        let mut compositor = Compositor::new(server_socket, 1);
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

        let (mut compositor, wayland) = connect(1);
        wayland.set(&[(Kind::Text, b"gamma")]).unwrap();
        drop(wayland);
        compositor.stop().unwrap();
    }

    #[test]
    fn write_offers_text_aliases_on_every_seat() {
        let (mut compositor, wayland) = connect(2);

        wayland
            .set(&[(Kind::Html, b"<b>hi</b>"), (Kind::Text, b"hi")])
            .unwrap();

        // `set` returns after a roundtrip, so the compositor has seen every request.
        let mimes = [HTML, TEXT, "text/plain", "UTF8_STRING"].map(str::to_owned);
        let selections: Vec<_> = compositor.selections.try_iter().collect();
        assert_eq!(selections, [(0, mimes.to_vec()), (1, mimes.to_vec())]);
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
        let mut compositor = Compositor::new(server_socket, 1);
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

    #[test]
    fn write_follows_added_and_removed_seats() {
        let (mut compositor, wayland) = connect(1);
        let seats = |compositor: &Compositor| -> Vec<usize> {
            compositor
                .selections
                .try_iter()
                .map(|(seat, _)| seat)
                .collect()
        };

        compositor.command(ServerCommand::AddSeat);
        // The first write can miss the new seat: the client may not have seen it yet.
        wayland.set(&[(Kind::Text, b"one")]).unwrap();
        seats(&compositor);
        wayland.set(&[(Kind::Text, b"two")]).unwrap();
        assert_eq!(seats(&compositor), [0, 1]);

        compositor.command(ServerCommand::RemoveSeat(0));
        wayland.set(&[(Kind::Text, b"three")]).unwrap();
        seats(&compositor);
        wayland.set(&[(Kind::Text, b"four")]).unwrap();
        assert_eq!(seats(&compositor), [1]);
        drop(wayland);
        compositor.stop().unwrap();
    }

    #[test]
    fn write_survives_replacing_the_last_seat() {
        let (mut compositor, wayland) = connect(1);
        let seats = |compositor: &Compositor| -> Vec<usize> {
            compositor
                .selections
                .try_iter()
                .map(|(seat, _)| seat)
                .collect()
        };

        // One flush sends `finished` for the last device and the new seat's
        // global, so the client dispatches them together.
        compositor.command(ServerCommand::ReplaceSeat(0));
        wayland.set(&[(Kind::Text, b"one")]).unwrap();
        seats(&compositor);
        wayland.set(&[(Kind::Text, b"two")]).unwrap();
        assert_eq!(seats(&compositor), [1]);
        drop(wayland);
        compositor.stop().unwrap();
    }

    #[test]
    fn seat_goes_away_with_its_global() {
        let (mut compositor, wayland) = connect(2);
        let seats = |compositor: &Compositor| -> Vec<usize> {
            compositor
                .selections
                .try_iter()
                .map(|(seat, _)| seat)
                .collect()
        };
        compositor.command(ServerCommand::Offer(0, "zero"));
        compositor.command(ServerCommand::Offer(1, "one"));
        // `set` waits for a roundtrip, so the client has seen both offers.
        wayland.set(&[(Kind::Text, b"a")]).unwrap();
        assert_eq!(wayland.formats().unwrap(), ["zero"]);

        // Some compositors remove a seat's global without `finished`.
        compositor.command(ServerCommand::RemoveGlobal(0));
        wayland.set(&[(Kind::Text, b"b")]).unwrap();
        seats(&compositor);
        wayland.set(&[(Kind::Text, b"c")]).unwrap();
        assert_eq!(seats(&compositor), [1]);
        assert_eq!(wayland.formats().unwrap(), ["one"]);
        drop(wayland);
        compositor.stop().unwrap();
    }

    type ServerSource = ZwlrDataControlSourceV1;
    type ServerOffer = ZwlrDataControlOfferV1;

    struct ServerState {
        handle: DisplayHandle,
        /// The global of each seat, by index. None after its removal.
        seats: Vec<Option<GlobalId>>,
        devices: Vec<(usize, ZwlrDataControlDeviceV1)>,
        /// The current source of each seat.
        sources: Vec<(usize, ServerSource)>,
        transfers: mpsc::Sender<io::PipeReader>,
        /// The seat and the offered MIME types of each `set_selection`.
        selections: mpsc::Sender<(usize, Vec<String>)>,
    }

    impl ServerState {
        fn add_seat(&mut self) {
            let index = self.seats.len();
            let global = self
                .handle
                .create_global::<ServerState, ServerSeat, _>(1, index);
            self.seats.push(Some(global));
        }

        /// Ends the seat's devices, then removes its global, as wlroots does.
        fn remove_seat(&mut self, index: usize) {
            for (_, device) in self.devices.iter().filter(|(seat, _)| *seat == index) {
                device.finished();
            }
            self.devices.retain(|(seat, _)| *seat != index);
            self.remove_global(index);
        }

        /// Removes the seat's global and leaves its devices alone, as Smithay does.
        fn remove_global(&mut self, index: usize) {
            if let Some(global) = self.seats[index].take() {
                self.handle.remove_global::<ServerState>(global);
            }
        }

        /// Sends the seat's devices a selection that offers `mime`.
        fn offer(&mut self, index: usize, mime: &str) {
            for (_, device) in self.devices.iter().filter(|(seat, _)| *seat == index) {
                let offer = device
                    .client()
                    .unwrap()
                    .create_resource::<ServerOffer, _, ServerState>(
                        &self.handle,
                        device.version(),
                        (),
                    )
                    .unwrap();
                device.data_offer(&offer);
                offer.offer(mime.to_owned());
                device.selection(Some(&offer));
            }
        }
    }

    enum ServerCommand {
        AddSeat,
        RemoveSeat(usize),
        RemoveGlobal(usize),
        /// Sets the seat's selection to an offer of this MIME type.
        Offer(usize, &'static str),
        /// Removes the seat and adds a new one.
        ReplaceSeat(usize),
        Stop,
    }

    struct Compositor {
        commands: mpsc::Sender<ServerCommand>,
        wake: UnixStream,
        done: Receiver<()>,
        thread: Option<JoinHandle<io::Result<()>>>,
        transfers: Receiver<io::PipeReader>,
        selections: Receiver<(usize, Vec<String>)>,
    }

    impl Compositor {
        fn new(socket: UnixStream, seats: usize) -> Compositor {
            let mut display = Display::<ServerState>::new().unwrap();
            let mut handle = display.handle();
            let _ = handle.create_global::<ServerState, ZwlrDataControlManagerV1, _>(1, ());
            handle
                .insert_client(socket, Arc::new(TestClientData))
                .unwrap();

            let (transfer_sender, transfers) = mpsc::channel();
            let (selection_sender, selections) = mpsc::channel();
            let mut state = ServerState {
                handle,
                seats: Vec::new(),
                devices: Vec::new(),
                sources: Vec::new(),
                transfers: transfer_sender,
                selections: selection_sender,
            };
            for _ in 0..seats {
                state.add_seat();
            }
            let (commands, command_receiver) = mpsc::channel();
            let (done_sender, done) = mpsc::channel();
            let (wake, wakeup) = UnixStream::pair().unwrap();
            let thread = thread::spawn(move || {
                loop {
                    let mut fds = [
                        libc::pollfd {
                            fd: display.as_fd().as_raw_fd(),
                            events: libc::POLLIN,
                            revents: 0,
                        },
                        libc::pollfd {
                            fd: wakeup.as_raw_fd(),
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
                        (&wakeup).read_exact(&mut [0])?;
                        match command_receiver.recv() {
                            Ok(ServerCommand::AddSeat) => state.add_seat(),
                            Ok(ServerCommand::RemoveSeat(index)) => state.remove_seat(index),
                            Ok(ServerCommand::RemoveGlobal(index)) => state.remove_global(index),
                            Ok(ServerCommand::Offer(index, mime)) => state.offer(index, mime),
                            Ok(ServerCommand::ReplaceSeat(index)) => {
                                state.remove_seat(index);
                                state.add_seat();
                            }
                            Ok(ServerCommand::Stop) | Err(_) => return Ok(()),
                        }
                        display.flush_clients()?;
                        let _ = done_sender.send(());
                    }
                    if fds[0].revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP) != 0 {
                        display.dispatch_clients(&mut state)?;
                        display.flush_clients()?;
                    }
                }
            });
            Compositor {
                commands,
                wake,
                done,
                thread: Some(thread),
                transfers,
                selections,
            }
        }

        /// Runs the command on the compositor thread. Returns after the
        /// compositor sends its events, except for `Stop`.
        fn command(&mut self, command: ServerCommand) {
            let stop = matches!(command, ServerCommand::Stop);
            self.commands.send(command).unwrap();
            self.wake.write_all(&[1]).unwrap();
            if !stop {
                self.done.recv().unwrap();
            }
        }

        fn stop(&mut self) -> io::Result<()> {
            self.command(ServerCommand::Stop);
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
            if let Some(thread) = self.thread.take() {
                let _ = self.commands.send(ServerCommand::Stop);
                let _ = self.wake.write_all(&[1]);
                let _ = thread.join();
            }
        }
    }

    struct TestClientData;

    impl ServerClientData for TestClientData {
        fn initialized(&self, _: ClientId) {}

        fn disconnected(&self, _: ClientId, _: DisconnectReason) {}
    }

    impl GlobalDispatch<ServerSeat, usize> for ServerState {
        fn bind(
            _: &mut ServerState,
            _: &DisplayHandle,
            _: &Client,
            resource: New<ServerSeat>,
            index: &usize,
            data_init: &mut DataInit<'_, ServerState>,
        ) {
            data_init.init(resource, *index);
        }
    }

    impl Dispatch<ServerSeat, usize> for ServerState {
        fn request(
            _: &mut ServerState,
            _: &Client,
            _: &ServerSeat,
            _: <ServerSeat as Resource>::Request,
            _: &usize,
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
            state: &mut ServerState,
            _: &Client,
            _: &ZwlrDataControlManagerV1,
            request: zwlr_data_control_manager_v1::Request,
            _: &(),
            _: &DisplayHandle,
            data_init: &mut DataInit<'_, ServerState>,
        ) {
            match request {
                zwlr_data_control_manager_v1::Request::CreateDataSource { id } => {
                    data_init.init(id, Mimes::default());
                }
                zwlr_data_control_manager_v1::Request::GetDataDevice { id, seat } => {
                    let index = *seat.data::<usize>().unwrap();
                    let device = data_init.init(id, index);
                    state.devices.push((index, device));
                    state.offer(index, TEXT);
                }
                _ => {}
            }
        }
    }

    impl Dispatch<ZwlrDataControlDeviceV1, usize> for ServerState {
        fn request(
            state: &mut ServerState,
            _: &Client,
            _: &ZwlrDataControlDeviceV1,
            request: zwlr_data_control_device_v1::Request,
            index: &usize,
            _: &DisplayHandle,
            _: &mut DataInit<'_, ServerState>,
        ) {
            let zwlr_data_control_device_v1::Request::SetSelection { source } = request else {
                return;
            };
            if let Some(source) = &source {
                let mimes = source.data::<Mimes>().unwrap().lock().unwrap().clone();
                state.selections.send((*index, mimes)).unwrap();
            }
            let position = state.sources.iter().position(|(seat, _)| seat == index);
            let old = position.map(|position| state.sources.remove(position).1);
            if let Some(source) = source {
                state.sources.push((*index, source));
            }
            if let Some(old) = old {
                let (reader, writer) = io::pipe().unwrap();
                old.send(TEXT.to_owned(), writer.as_fd());
                old.cancelled();
                state.transfers.send(reader).unwrap();
            }
        }
    }

    impl Dispatch<ServerSource, Mimes> for ServerState {
        fn request(
            _: &mut ServerState,
            _: &Client,
            _: &ServerSource,
            request: <ServerSource as Resource>::Request,
            mimes: &Mimes,
            _: &DisplayHandle,
            _: &mut DataInit<'_, ServerState>,
        ) {
            if let zwlr_data_control_source_v1::Request::Offer { mime_type } = request {
                mimes.lock().unwrap().push(mime_type);
            }
        }
    }

    impl Dispatch<ServerOffer, ()> for ServerState {
        fn request(
            _: &mut ServerState,
            _: &Client,
            _: &ServerOffer,
            _: <ServerOffer as Resource>::Request,
            _: &(),
            _: &DisplayHandle,
            _: &mut DataInit<'_, ServerState>,
        ) {
        }
    }
}
