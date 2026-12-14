//! The X11 backend.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, IoSlice};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use x11rb::connection::{Connection as _, RequestConnection as _, SequenceNumber};
use x11rb::errors::{ConnectionError, ReplyError, ReplyOrIdError};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, CreateWindowAux, EventMask,
    PropMode, Property, SELECTION_NOTIFY_EVENT, SelectionNotifyEvent, SelectionRequestEvent,
    Timestamp, Window, WindowClass,
};
use x11rb::protocol::{ErrorKind as X11ErrorKind, Event};
use x11rb::reexports::x11rb_protocol::parse_display::parse_display;
use x11rb::reexports::x11rb_protocol::xauth::get_auth;
use x11rb::rust_connection::{DefaultStream, PollMode, RustConnection, Stream};
use x11rb::utils::RawFdContainer;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{COPY_DEPTH_FROM_PARENT, COPY_FROM_PARENT, CURRENT_TIME, NONE};

use super::unix::{
    FILES, HTML, Items, PNG, RTF, TEXT, TIMEOUT, Waker, Wakeup, image, image_names, native_items,
    os, poll, waker,
};
use super::{Backend, Failure, Kind};
use crate::error::{Error, ErrorKind, Result};
use crate::{Image, Options, Selection};

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        CLIPBOARD,
        CLIPBOARD_MANAGER,
        TARGETS,
        TIMESTAMP,
        MULTIPLE,
        SAVE_TARGETS,
        INCR,
        NULL,
        RCLIPBOARD,
    }
}

/// Targets that the backend serves itself, so `formats()` hides them and `set_raw` rejects them.
const RESERVED: [&str; 5] = ["TARGETS", "TIMESTAMP", "MULTIPLE", "SAVE_TARGETS", "INCR"];

/// `InternAtom` carries the name length in 16 bits, and x11rb panics past it.
fn check_name(name: &str) -> Result<()> {
    if name.len() > usize::from(u16::MAX) {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "an X11 atom name is at most 65535 bytes",
        ));
    }
    Ok(())
}

type Conn = RustConnection<Socket>;

pub(crate) struct X11 {
    selection: Selection,
    sensitive: bool,
    commands: Sender<Command>,
    waker: Waker,
    thread: Mutex<Option<JoinHandle<()>>>,
    failure: Failure,
}

enum Command {
    /// Replace the selection with these targets. No targets clears it.
    Set(Items<String>, Sender<Result<()>>),
    Exit,
}

impl X11 {
    /// The index, type, and bytes of the first of `names` that the owner
    /// gives. If the owner does not answer `TARGETS`, each name is requested.
    fn get_first(&self, names: &[&str]) -> Result<Option<(usize, Atom, Vec<u8>)>> {
        let reader = Reader::open(self.selection)?;
        let mut targets: Vec<_> = reader.intern(names)?.into_iter().enumerate().collect();
        if let Some(offered) = reader.targets()? {
            targets.retain(|(_, target)| offered.contains(target));
        }
        for (index, target) in targets {
            if let Some((kind, data)) = reader.convert(target)? {
                return Ok(Some((index, kind, data)));
            }
        }
        Ok(None)
    }

    pub(crate) fn new(options: &Options, failure: Failure) -> Result<X11> {
        let (conn, screen) = connect().map_err(|e| Error::new(ErrorKind::NoBackend, e))?;
        let atoms = Atoms::new(&conn).map_err(os)?.reply().map_err(os)?;
        let window = create_window(&conn, screen).map_err(os)?;
        let selection = selection_atom(options.selection, &atoms);
        // ChangeProperty has a 24-byte header, or 28 bytes with BIG-REQUESTS.
        let chunk = conn.maximum_request_bytes() - 32;
        let (waker, wakeup) = waker().map_err(os)?;
        let (commands, receiver) = mpsc::channel();
        let owner = Owner {
            conn,
            window,
            atoms,
            selection,
            chunk,
            stored: None,
            claim: 0,
            pending: None,
            transfers: BTreeMap::new(),
            deadlines: BTreeSet::new(),
            handoff: None,
            exiting: false,
        };
        let thread_failure = Arc::clone(&failure);
        let thread = thread::Builder::new()
            .name("rclipboard-x11".to_owned())
            .spawn(move || owner.run(&receiver, &wakeup, &thread_failure))
            .map_err(os)?;
        Ok(X11 {
            selection: options.selection,
            sensitive: options.sensitive,
            commands,
            waker,
            thread: Mutex::new(Some(thread)),
            failure,
        })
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
            .get_or_init(|| "the X11 event thread stopped".to_owned());
        Error::new(ErrorKind::Disconnected, message.clone())
    }
}

impl Backend for X11 {
    fn formats(&self) -> Result<Vec<String>> {
        let reader = Reader::open(self.selection)?;
        let Some(targets) = reader.targets()? else {
            return Ok(Vec::new());
        };
        let a = &reader.atoms;
        let hidden = [a.TARGETS, a.TIMESTAMP, a.MULTIPLE, a.SAVE_TARGETS];
        let cookies = targets
            .into_iter()
            .filter(|target| !hidden.contains(target))
            .map(|target| reader.conn.get_atom_name(target))
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(os)?;
        cookies
            .into_iter()
            .map(|cookie| {
                let reply = cookie.reply().map_err(os)?;
                Ok(String::from_utf8_lossy(&reply.name).into_owned())
            })
            .collect()
    }

    fn get(&self, kind: Kind<'_>) -> Result<Option<Vec<u8>>> {
        let names: &[&str] = match kind {
            Kind::Text => &["UTF8_STRING", TEXT, "STRING", "TEXT"],
            Kind::Html => &[HTML],
            Kind::Rtf => &RTF,
            Kind::Png => &[PNG],
            Kind::Files => &FILES,
            Kind::Raw(name) => {
                check_name(name)?;
                let reader = Reader::open(self.selection)?;
                let target = reader.intern(&[name])?[0];
                return Ok(reader.convert(target)?.map(|(_, data)| data));
            }
        };
        let Some((_, kind_atom, data)) = self.get_first(names)? else {
            return Ok(None);
        };
        Ok(Some(
            if matches!(kind, Kind::Text) && kind_atom == u32::from(AtomEnum::STRING) {
                data.iter()
                    .map(|&byte| char::from(byte))
                    .collect::<String>()
                    .into_bytes()
            } else {
                data
            },
        ))
    }

    fn get_image(&self) -> Result<Option<Image>> {
        Ok(self
            .get_first(&image_names())?
            .map(|(index, _, data)| image((index, data))))
    }

    fn set(&self, items: &[(Kind<'_>, &[u8])]) -> Result<()> {
        for (kind, _) in items {
            if let Kind::Raw(name) = kind {
                check_name(name)?;
                if RESERVED.contains(name) {
                    return Err(Error::new(
                        ErrorKind::InvalidInput,
                        format!("the X11 backend serves {name} itself"),
                    ));
                }
            }
        }
        let items = native_items(items, &["UTF8_STRING", TEXT], self.sensitive);
        let (reply, result) = mpsc::channel();
        self.commands
            .send(Command::Set(items, reply))
            .map_err(|_| self.stopped())?;
        self.waker.wake();
        match result.recv_timeout(TIMEOUT) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => Err(Error::new(
                ErrorKind::Timeout,
                "the X11 event thread did not answer",
            )),
            Err(RecvTimeoutError::Disconnected) => Err(self.stopped()),
        }
    }
}

impl Drop for X11 {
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

fn selection_atom(selection: Selection, atoms: &Atoms) -> Atom {
    match selection {
        Selection::Clipboard => atoms.CLIPBOARD,
        Selection::Primary => AtomEnum::PRIMARY.into(),
        Selection::Secondary => AtomEnum::SECONDARY.into(),
    }
}

/// Connects like `RustConnection::connect`, but through [`Socket`].
fn connect() -> std::result::Result<(Conn, usize), String> {
    let display = parse_display(None).map_err(|e| e.to_string())?;
    let screen = usize::from(display.screen);
    let mut error = "no X11 server address".to_owned();
    for address in display.connect_instruction() {
        match DefaultStream::connect(&address) {
            Ok((stream, (family, peer))) => {
                let (name, data) = get_auth(family, &peer, display.display)
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                return RustConnection::connect_to_stream_with_auth_info(
                    Socket(stream),
                    screen,
                    name,
                    data,
                )
                .map(|conn| (conn, screen))
                .map_err(|e| e.to_string());
            }
            Err(e) => error = e.to_string(),
        }
    }
    Err(error)
}

fn create_window(conn: &Conn, screen: usize) -> std::result::Result<Window, ReplyOrIdError> {
    let window = conn.generate_id()?;
    let root = conn.setup().roots[screen].root;
    conn.create_window(
        COPY_DEPTH_FROM_PARENT,
        window,
        root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        COPY_FROM_PARENT,
        &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
    )?;
    Ok(window)
}

/// Splits a reply result into a fatal connection error and a recoverable X error.
fn checked<R>(
    result: std::result::Result<R, ReplyError>,
) -> std::result::Result<std::result::Result<R, ReplyError>, ConnectionError> {
    match result {
        Err(ReplyError::ConnectionError(error)) => Err(error),
        other => Ok(other),
    }
}

/// `DefaultStream`, but writes use `MSG_NOSIGNAL`, so a closed X socket gives
/// `EPIPE` instead of `SIGPIPE`.
struct Socket(DefaultStream);

impl AsFd for Socket {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

impl Stream for Socket {
    fn poll(&self, mode: PollMode) -> io::Result<()> {
        self.0.poll(mode)
    }

    fn read(&self, buf: &mut [u8], fd_storage: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        self.0.read(buf, fd_storage)
    }

    fn write(&self, buf: &[u8], fds: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        self.write_vectored(&[IoSlice::new(buf)], fds)
    }

    fn write_vectored(
        &self,
        bufs: &[IoSlice<'_>],
        fds: &mut Vec<RawFdContainer>,
    ) -> io::Result<usize> {
        if !fds.is_empty() {
            return Err(io::Error::other(
                "X11 file descriptor passing is not supported",
            ));
        }
        let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
        // IoSlice has the same layout as iovec on Unix.
        message.msg_iov = bufs.as_ptr().cast_mut().cast();
        message.msg_iovlen = bufs.len() as _;
        loop {
            let written =
                unsafe { libc::sendmsg(self.0.as_raw_fd(), &message, libc::MSG_NOSIGNAL) };
            if written >= 0 {
                return Ok(written as usize);
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
}

/// A private connection and window for one getter call.
struct Reader {
    conn: Conn,
    window: Window,
    atoms: Atoms,
    selection: Atom,
    time: Timestamp,
}

impl Reader {
    fn open(selection: Selection) -> Result<Reader> {
        let (conn, screen) = connect().map_err(os)?;
        let atoms = Atoms::new(&conn).map_err(os)?.reply().map_err(os)?;
        let window = create_window(&conn, screen).map_err(os)?;
        conn.change_property8(
            PropMode::REPLACE,
            window,
            atoms.RCLIPBOARD,
            AtomEnum::STRING,
            &[],
        )
        .map_err(os)?;
        let mut reader = Reader {
            selection: selection_atom(selection, &atoms),
            conn,
            window,
            atoms,
            time: CURRENT_TIME,
        };
        reader.time = match reader.wait(|event| reader.is_new_value(event))? {
            Event::PropertyNotify(event) => event.time,
            _ => unreachable!(),
        };
        Ok(reader)
    }

    fn is_new_value(&self, event: &Event) -> bool {
        matches!(event, Event::PropertyNotify(event)
            if event.window == self.window
                && event.atom == self.atoms.RCLIPBOARD
                && event.state == Property::NEW_VALUE)
    }

    fn intern(&self, names: &[&str]) -> Result<Vec<Atom>> {
        let cookies = names
            .iter()
            .map(|name| self.conn.intern_atom(false, name.as_bytes()))
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(os)?;
        cookies
            .into_iter()
            .map(|cookie| Ok(cookie.reply().map_err(os)?.atom))
            .collect()
    }

    /// The owner's `TARGETS`, or `None` if it refuses them.
    fn targets(&self) -> Result<Option<Vec<Atom>>> {
        Ok(self.convert(self.atoms.TARGETS)?.map(|(_, data)| {
            data.as_chunks::<4>()
                .0
                .iter()
                .map(|atom| u32::from_ne_bytes(*atom))
                .collect()
        }))
    }

    /// The type and bytes of one target, or `None` if the owner refuses it.
    fn convert(&self, target: Atom) -> Result<Option<(Atom, Vec<u8>)>> {
        let property = self.atoms.RCLIPBOARD;
        self.conn
            .convert_selection(self.window, self.selection, target, property, self.time)
            .map_err(os)?;
        let notify = self.wait(|event| {
            matches!(event, Event::SelectionNotify(event) if event.requestor == self.window)
        })?;
        let Event::SelectionNotify(notify) = notify else {
            unreachable!()
        };
        if notify.property == NONE {
            return Ok(None);
        }
        let reply = self.take_property()?;
        if reply.type_ != self.atoms.INCR {
            return Ok(Some((reply.type_, reply.value)));
        }
        let mut data = Vec::new();
        loop {
            self.wait(|event| self.is_new_value(event))?;
            let chunk = self.take_property()?;
            if chunk.value.is_empty() {
                return Ok(Some((chunk.type_, data)));
            }
            data.extend_from_slice(&chunk.value);
        }
    }

    fn take_property(&self) -> Result<x11rb::protocol::xproto::GetPropertyReply> {
        self.conn
            .get_property(
                true,
                self.window,
                self.atoms.RCLIPBOARD,
                AtomEnum::ANY,
                0,
                u32::MAX / 4,
            )
            .map_err(os)?
            .reply()
            .map_err(os)
    }

    /// Waits for the first event that matches, with the no-progress limit.
    fn wait(&self, mut matches: impl FnMut(&Event) -> bool) -> Result<Event> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            self.conn.flush().map_err(os)?;
            while let Some(event) = self.conn.poll_for_event().map_err(os)? {
                if matches(&event) {
                    return Ok(event);
                }
            }
            let [ready] =
                poll([self.conn.stream().as_fd()], libc::POLLIN, Some(deadline)).map_err(os)?;
            if !ready && Instant::now() >= deadline {
                return Err(Error::new(
                    ErrorKind::Timeout,
                    "the X11 selection owner did not answer",
                ));
            }
        }
    }
}

struct Stored {
    targets: Items<Atom>,
    time: Timestamp,
}

/// An INCR transfer to one requestor property.
struct Transfer {
    target: Atom,
    data: Arc<[u8]>,
    offset: usize,
    deadline: Instant,
}

/// The event thread's state. It owns the selection and serves requests.
struct Owner {
    conn: Conn,
    window: Window,
    atoms: Atoms,
    selection: Atom,
    chunk: usize,
    stored: Option<Stored>,
    /// The sequence number of the last `SetSelectionOwner` claim.
    claim: SequenceNumber,
    /// New targets that wait for a server time before the claim.
    pending: Option<(Items<Atom>, Sender<Result<()>>)>,
    transfers: BTreeMap<Window, BTreeMap<Atom, Transfer>>,
    deadlines: BTreeSet<(Instant, Window, Atom)>,
    /// The no-progress deadline of the clipboard-manager handoff.
    handoff: Option<Instant>,
    exiting: bool,
}

impl Owner {
    fn run(mut self, commands: &Receiver<Command>, wakeup: &Wakeup, failure: &Failure) {
        if let Err(error) = self.serve(commands, wakeup) {
            let _ = failure.set(format!("X11 connection failed: {error}"));
        }
    }

    fn serve(
        &mut self,
        commands: &Receiver<Command>,
        wakeup: &Wakeup,
    ) -> std::result::Result<(), ConnectionError> {
        loop {
            let mut busy = false;
            if self.pending.is_none() && !self.exiting {
                match commands.try_recv() {
                    Ok(command) => {
                        self.command(command)?;
                        busy = true;
                    }
                    Err(TryRecvError::Empty) => {}
                    Err(TryRecvError::Disconnected) => return Ok(()),
                }
            }
            self.conn.flush()?;
            while let Some((event, sequence)) = self.conn.poll_for_event_with_sequence()? {
                self.event(event, sequence)?;
                busy = true;
            }
            let now = Instant::now();
            self.expire_transfers(now);
            if self.handoff.is_some_and(|deadline| deadline <= now) {
                self.handoff = None;
            }
            if self.exiting && self.handoff.is_none() {
                return Ok(());
            }
            if busy {
                continue;
            }
            let deadline = self
                .deadlines
                .first()
                .map(|&(deadline, _, _)| deadline)
                .into_iter()
                .chain(self.handoff)
                .min();
            poll(
                [self.conn.stream().as_fd(), wakeup.fd()],
                libc::POLLIN,
                deadline,
            )
            .map_err(ConnectionError::IoError)?;
            wakeup.drain();
        }
    }

    fn command(&mut self, command: Command) -> std::result::Result<(), ConnectionError> {
        match command {
            Command::Set(items, reply) if items.is_empty() => {
                self.stored = None;
                self.claim = self
                    .conn
                    .set_selection_owner(self.window, self.selection, CURRENT_TIME)?
                    .sequence_number();
                self.conn
                    .set_selection_owner(NONE, self.selection, CURRENT_TIME)?;
                let result = checked(self.conn.get_selection_owner(self.selection)?.reply())?;
                let _ = reply.send(result.map(|_| ()).map_err(os));
            }
            Command::Set(items, reply) => {
                let cookies = items
                    .iter()
                    .map(|(name, _)| self.conn.intern_atom(false, name.as_bytes()))
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                let mut targets = Vec::with_capacity(items.len());
                for (cookie, (_, data)) in cookies.into_iter().zip(items) {
                    match checked(cookie.reply())? {
                        Ok(atom) => targets.push((atom.atom, data)),
                        Err(error) => {
                            let _ = reply.send(Err(os(error)));
                            return Ok(());
                        }
                    }
                }
                // The PropertyNotify for this change carries a server time for the claim.
                self.conn.change_property8(
                    PropMode::REPLACE,
                    self.window,
                    self.atoms.RCLIPBOARD,
                    AtomEnum::STRING,
                    &[],
                )?;
                self.pending = Some((targets, reply));
            }
            Command::Exit => {
                self.exiting = true;
                self.start_handoff()?;
            }
        }
        Ok(())
    }

    fn start_handoff(&mut self) -> std::result::Result<(), ConnectionError> {
        let Some(stored) = &self.stored else {
            return Ok(());
        };
        if self.selection != self.atoms.CLIPBOARD {
            return Ok(());
        }
        let owner = checked(self.conn.get_selection_owner(self.selection)?.reply())?;
        if !owner.is_ok_and(|owner| owner.owner == self.window) {
            return Ok(());
        }
        let targets: Vec<Atom> = stored.targets.iter().map(|(target, _)| *target).collect();
        self.conn.change_property32(
            PropMode::REPLACE,
            self.window,
            self.atoms.RCLIPBOARD,
            AtomEnum::ATOM,
            &targets,
        )?;
        self.conn.convert_selection(
            self.window,
            self.atoms.CLIPBOARD_MANAGER,
            self.atoms.SAVE_TARGETS,
            self.atoms.RCLIPBOARD,
            stored.time,
        )?;
        self.handoff = Some(Instant::now() + TIMEOUT);
        Ok(())
    }

    fn claim(
        &mut self,
        time: Timestamp,
        targets: Items<Atom>,
        reply: Sender<Result<()>>,
    ) -> std::result::Result<(), ConnectionError> {
        self.claim = self
            .conn
            .set_selection_owner(self.window, self.selection, time)?
            .sequence_number();
        self.stored = Some(Stored { targets, time });
        let result = match checked(self.conn.get_selection_owner(self.selection)?.reply())? {
            Ok(owner) if owner.owner == self.window => Ok(()),
            Ok(_) => Err(os("another X11 client owns the selection")),
            Err(error) => Err(os(error)),
        };
        if result.is_err() {
            self.stored = None;
        }
        let _ = reply.send(result);
        Ok(())
    }

    fn event(
        &mut self,
        event: Event,
        sequence: SequenceNumber,
    ) -> std::result::Result<(), ConnectionError> {
        match event {
            Event::SelectionRequest(request) => self.request(request)?,
            // A clear that the server made before our last claim is not a loss.
            Event::SelectionClear(clear)
                if clear.selection == self.selection && sequence >= self.claim =>
            {
                self.stored = None;
            }
            Event::PropertyNotify(notify)
                if notify.window == self.window
                    && notify.atom == self.atoms.RCLIPBOARD
                    && notify.state == Property::NEW_VALUE =>
            {
                if let Some((targets, reply)) = self.pending.take() {
                    self.claim(notify.time, targets, reply)?;
                }
            }
            Event::PropertyNotify(notify) if notify.state == Property::DELETE => {
                self.next_chunk(notify.window, notify.atom)?;
            }
            Event::SelectionNotify(notify)
                if notify.requestor == self.window
                    && notify.selection == self.atoms.CLIPBOARD_MANAGER =>
            {
                self.handoff = None;
            }
            Event::Error(error) if error.error_kind == X11ErrorKind::Window => {
                self.remove_window_transfers(error.bad_value);
            }
            _ => {}
        }
        Ok(())
    }

    fn request(
        &mut self,
        request: SelectionRequestEvent,
    ) -> std::result::Result<(), ConnectionError> {
        // Obsolete clients send no property and expect the target name.
        let property = if request.property == NONE {
            request.target
        } else {
            request.property
        };
        let current = self.stored.as_ref().is_some_and(|stored| {
            request.time == CURRENT_TIME || request.time.wrapping_sub(stored.time) as i32 >= 0
        });
        let converted = request.selection == self.selection
            && current
            && self.convert(request.requestor, request.target, property)?;
        self.conn.send_event(
            false,
            request.requestor,
            EventMask::NO_EVENT,
            SelectionNotifyEvent {
                response_type: SELECTION_NOTIFY_EVENT,
                sequence: 0,
                time: request.time,
                requestor: request.requestor,
                selection: request.selection,
                target: request.target,
                property: if converted { property } else { NONE },
            },
        )?;
        if converted {
            self.progress();
        }
        Ok(())
    }

    /// Writes one target to a requestor property. Returns `false` if it is refused.
    fn convert(
        &mut self,
        requestor: Window,
        target: Atom,
        property: Atom,
    ) -> std::result::Result<bool, ConnectionError> {
        if target == self.atoms.MULTIPLE {
            return self.multiple(requestor, property);
        }
        let Some(stored) = &self.stored else {
            return Ok(false);
        };
        let atoms = &self.atoms;
        if target == atoms.TARGETS {
            let mut targets = vec![
                atoms.TARGETS,
                atoms.TIMESTAMP,
                atoms.MULTIPLE,
                atoms.SAVE_TARGETS,
            ];
            targets.extend(stored.targets.iter().map(|(target, _)| *target));
            self.conn.change_property32(
                PropMode::REPLACE,
                requestor,
                property,
                AtomEnum::ATOM,
                &targets,
            )?;
        } else if target == atoms.TIMESTAMP {
            self.conn.change_property32(
                PropMode::REPLACE,
                requestor,
                property,
                AtomEnum::INTEGER,
                &[stored.time],
            )?;
        } else if target == atoms.SAVE_TARGETS {
            self.conn
                .change_property32(PropMode::REPLACE, requestor, property, atoms.NULL, &[])?;
        } else if let Some((_, data)) = stored.targets.iter().find(|(atom, _)| *atom == target) {
            if data.len() <= self.chunk {
                self.conn
                    .change_property8(PropMode::REPLACE, requestor, property, target, data)?;
                return Ok(true);
            }
            let data = Arc::clone(data);
            self.conn.change_window_attributes(
                requestor,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
            )?;
            self.conn.change_property32(
                PropMode::REPLACE,
                requestor,
                property,
                atoms.INCR,
                &[u32::try_from(data.len()).unwrap_or(u32::MAX)],
            )?;
            self.remove_transfer(requestor, property);
            let deadline = Instant::now() + TIMEOUT;
            self.transfers.entry(requestor).or_default().insert(
                property,
                Transfer {
                    target,
                    data,
                    offset: 0,
                    deadline,
                },
            );
            self.deadlines.insert((deadline, requestor, property));
        } else {
            return Ok(false);
        }
        Ok(true)
    }

    fn multiple(
        &mut self,
        requestor: Window,
        property: Atom,
    ) -> std::result::Result<bool, ConnectionError> {
        if self.stored.is_none() || property == NONE {
            return Ok(false);
        }
        // The pairs are written back in one request, so refuse a list too long for it.
        let units = u32::try_from(self.chunk / 4).unwrap_or(u32::MAX);
        let reply = self
            .conn
            .get_property(false, requestor, property, AtomEnum::ANY, 0, units)?
            .reply();
        let Ok(reply) = checked(reply)? else {
            return Ok(false);
        };
        if reply.bytes_after != 0 {
            return Ok(false);
        }
        let Some(pairs) = reply.value32() else {
            return Ok(false);
        };
        let mut pairs: Vec<u32> = pairs.collect();
        for pair in pairs.as_chunks_mut::<2>().0 {
            let (target, pair_property) = (pair[0], pair[1]);
            if target == self.atoms.MULTIPLE
                || pair_property == NONE
                || !self.convert(requestor, target, pair_property)?
            {
                pair[1] = NONE;
            }
        }
        self.conn
            .change_property32(PropMode::REPLACE, requestor, property, reply.type_, &pairs)?;
        Ok(true)
    }

    /// Sends the next INCR chunk after the requestor deletes the property.
    fn next_chunk(
        &mut self,
        window: Window,
        property: Atom,
    ) -> std::result::Result<(), ConnectionError> {
        let Some(transfer) = self
            .transfers
            .get_mut(&window)
            .and_then(|properties| properties.get_mut(&property))
        else {
            return Ok(());
        };
        let old_deadline = transfer.deadline;
        let end = (transfer.offset + self.chunk).min(transfer.data.len());
        let finished = transfer.offset == transfer.data.len();
        self.conn.change_property8(
            PropMode::APPEND,
            window,
            property,
            transfer.target,
            &transfer.data[transfer.offset..end],
        )?;
        if finished {
            self.remove_transfer(window, property);
        } else {
            transfer.offset = end;
            let deadline = Instant::now() + TIMEOUT;
            transfer.deadline = deadline;
            self.deadlines.remove(&(old_deadline, window, property));
            self.deadlines.insert((deadline, window, property));
        }
        self.progress();
        Ok(())
    }

    fn expire_transfers(&mut self, now: Instant) {
        while let Some(&(deadline, window, property)) = self.deadlines.first() {
            if deadline > now {
                break;
            }
            self.remove_transfer(window, property);
        }
    }

    fn remove_transfer(&mut self, window: Window, property: Atom) {
        let removed = self
            .transfers
            .get_mut(&window)
            .and_then(|properties| properties.remove(&property));
        if let Some(transfer) = removed {
            self.deadlines
                .remove(&(transfer.deadline, window, property));
            if self.transfers.get(&window).is_some_and(BTreeMap::is_empty) {
                self.transfers.remove(&window);
            }
        }
    }

    fn remove_window_transfers(&mut self, window: Window) {
        if let Some(properties) = self.transfers.remove(&window) {
            for (property, transfer) in properties {
                self.deadlines
                    .remove(&(transfer.deadline, window, property));
            }
        }
    }

    fn progress(&mut self) {
        if let Some(deadline) = &mut self.handoff {
            *deadline = Instant::now() + TIMEOUT;
        }
    }
}
