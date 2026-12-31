//! The events of the X server, with the answers that are needed to handle them
//!
//! A thread reads the events and asks the X server what the window manager needs to know for each of them. The
//! compositor's loop gets both together and in the order of the events, and never waits for an answer: with an
//! X server that hangs, or one that is busy, the thread waits.
//!
//! The answers may be newer than their event, like those to questions the loop would ask while it handles it.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Condvar, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

use calloop::{EventSource, Poll, PostAction, Readiness, Token, TokenFactory, ping};
use tracing::{debug, warn};
use x11rb::{
    connection::{Connection as _, RequestConnection, SequenceNumber},
    cookie::Cookie,
    errors::{ConnectionError, ReplyError},
    protocol::{
        Event,
        randr::{ConnectionExt as _, Notify},
        sync::{ConnectionExt as _, Counter, Int64},
        xproto::{
            Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, EventMask, GetGeometryReply,
            GetPropertyReply, GetWindowAttributesReply, Property, Window as X11Window, WindowClass,
        },
    },
    x11_utils::TryParse,
};

use super::{
    Atoms,
    connection::RustConnection,
    emulation::{EmulatedModes, MAX_EMULATED_MODES, Monitor, Monitors},
};

/// Most events the loop has not handled yet, or whose consequences the X server did not work off yet.
///
/// A client can cause events faster than the X server can do what the compositor wants done for them, like
/// resizing a window. More and more of that would wait for the X server otherwise.
const MAX_PENDING: u32 = 16;

/// Most types of a drag that are looked at. Every X11 client can offer as many as it likes, and each is asked for.
const MAX_DRAG_TYPES: u32 = 1024;

/// How long the loop handles events before all its other sources get their turn
const MAX_TURN: Duration = Duration::from_millis(4);

/// What the window manager is told
#[derive(Debug)]
pub(super) enum Message {
    /// What is known of this property of a window is no longer true. The event with the new value follows.
    Outdated(X11Window, Atom),
    /// An event has the number of the last request the X server handled before it.
    Event(SequenceNumber, Event, Answer),
    /// The connection to the X server is closed.
    Closed,
}

/// What the X server answered for an event
#[derive(Debug)]
pub(super) enum Answer {
    /// Nothing was asked, or what the event is about is gone.
    None,
    /// `CreateNotify`
    Window(GetGeometryReply, Properties),
    /// `MapRequest`
    Map(GetWindowAttributesReply, GetGeometryReply, Properties),
    /// `PropertyNotify`
    Properties(Properties),
    /// `PropertyNotify` for a change, that an earlier answer had already
    Known,
    /// `PropertyNotify` for the emulated RandR modes of a client
    Modes(PickedModes),
    /// `SelectionNotify`, and `PropertyNotify` for the next part of an incremental transfer
    Selection(GetPropertyReply),
    /// The types `SelectionNotify` or `XdndEnter` offer, or the one `SelectionRequest` asks for
    MimeTypes(Vec<String>),
    /// `RandrNotify`
    PrimaryOutput(PrimaryOutput),
    /// `RandrScreenChangeNotify`
    Monitors(Vec<Monitor>),
}

/// The emulated RandR modes of a client
#[derive(Debug)]
pub(super) struct PickedModes {
    /// The request they were asked with
    pub(super) asked: SequenceNumber,
    pub(super) modes: EmulatedModes,
}

#[derive(Debug)]
pub(super) struct PrimaryOutput {
    /// The request it was asked with
    pub(super) asked: SequenceNumber,
    pub(super) output: u32,
    /// `None` without a primary output
    pub(super) name: Option<String>,
}

/// Properties of a window
#[derive(Debug, Default)]
pub(super) struct Properties {
    /// The first request they were asked with
    asked: SequenceNumber,
    values: Vec<(Atom, GetPropertyReply)>,
    /// The value of the counter `_NET_WM_SYNC_REQUEST_COUNTER` names
    pub(super) counter: Option<(SyncRequestCounter, Int64)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SyncRequestCounter {
    Basic(Counter),
    Extended(Counter),
}

impl Properties {
    pub(super) fn get(&self, atom: impl Into<Atom>) -> Option<&GetPropertyReply> {
        let atom = atom.into();
        self.values
            .iter()
            .find(|(of, _)| *of == atom)
            .map(|(_, value)| value)
    }
}

/// A property to ask for: its name, its type, and its largest length
type Wanted = (Atom, Atom, u32);

/// What to ask for of a property the window manager follows
fn followed(atoms: &Atoms, atom: Atom) -> Option<Wanted> {
    let (type_, length) = match atom {
        x if x == atoms._NET_WM_NAME => (AtomEnum::ANY.into(), 2048),
        x if x == AtomEnum::WM_NAME.into() => (AtomEnum::ANY.into(), 2048),
        x if x == AtomEnum::WM_CLASS.into() => (AtomEnum::STRING.into(), 2048),
        x if x == atoms.WM_PROTOCOLS => (AtomEnum::ATOM.into(), 2048),
        x if x == atoms._NET_WM_SYNC_REQUEST_COUNTER => (AtomEnum::CARDINAL.into(), 2),
        x if x == AtomEnum::WM_HINTS.into() => (AtomEnum::WM_HINTS.into(), 9),
        x if x == AtomEnum::WM_NORMAL_HINTS.into() => (AtomEnum::WM_SIZE_HINTS.into(), 18),
        x if x == AtomEnum::WM_TRANSIENT_FOR.into() => (AtomEnum::WINDOW.into(), 2048),
        x if x == atoms._NET_WM_WINDOW_TYPE => (AtomEnum::ATOM.into(), 1024),
        x if x == atoms._MOTIF_WM_HINTS => (AtomEnum::ANY.into(), 2048),
        x if x == atoms._NET_STARTUP_ID => (AtomEnum::ANY.into(), 2048),
        x if x == atoms._NET_WM_PID => (AtomEnum::CARDINAL.into(), 1),
        x if x == atoms._NET_WM_WINDOW_OPACITY => (AtomEnum::CARDINAL.into(), 1),
        x if x == atoms._NET_WM_OPAQUE_REGION => (AtomEnum::CARDINAL.into(), u32::MAX),
        x if x == atoms._GTK_FRAME_EXTENTS => (AtomEnum::CARDINAL.into(), 4),
        _ => return None,
    };
    Some((atom, type_, length))
}

/// The properties a new window is asked for
fn of_a_new_window(atoms: &Atoms) -> [Atom; 15] {
    [
        atoms._NET_WM_NAME,
        AtomEnum::WM_NAME.into(),
        AtomEnum::WM_CLASS.into(),
        atoms.WM_PROTOCOLS,
        atoms._NET_WM_SYNC_REQUEST_COUNTER,
        AtomEnum::WM_HINTS.into(),
        AtomEnum::WM_NORMAL_HINTS.into(),
        AtomEnum::WM_TRANSIENT_FOR.into(),
        // _NET_WM_STATE is managed by the window manager, so only its value when the window is mapped matters
        atoms._NET_WM_WINDOW_TYPE,
        atoms._MOTIF_WM_HINTS,
        atoms._NET_STARTUP_ID,
        atoms._NET_WM_PID,
        atoms._NET_WM_WINDOW_OPACITY,
        atoms._NET_WM_OPAQUE_REGION,
        atoms._GTK_FRAME_EXTENTS,
    ]
}

/// The properties that are read when one of them changes: what they say together matters.
fn read_together(atoms: &Atoms, atom: Atom) -> Vec<Wanted> {
    let title = [atoms._NET_WM_NAME, AtomEnum::WM_NAME.into()];
    let sync = [atoms.WM_PROTOCOLS, atoms._NET_WM_SYNC_REQUEST_COUNTER];
    let together = [title, sync]
        .into_iter()
        .find(|together| together.contains(&atom));
    let together = together.map_or_else(|| vec![atom], Vec::from);
    together
        .into_iter()
        .filter_map(|atom| followed(atoms, atom))
        .collect()
}

/// An answer, or `None` if the X server had an error for it, mostly because the window is gone.
fn answer<C: RequestConnection, R: TryParse>(
    cookie: Result<Cookie<'_, C, R>, ConnectionError>,
) -> Result<Option<R>, ConnectionError> {
    match cookie?.reply() {
        Ok(reply) => Ok(Some(reply)),
        Err(ReplyError::X11Error(err)) => {
            debug!(?err, "No answer for an X11 event");
            Ok(None)
        }
        Err(ReplyError::ConnectionError(ConnectionError::ParseError(err))) => {
            warn!(?err, "Unable to parse the answer for an X11 event");
            Ok(None)
        }
        Err(ReplyError::ConnectionError(err)) => Err(err),
    }
}

/// Fetches the emulated RandR modes of the client of a window.
pub(super) fn fetch_modes(
    conn: &RustConnection,
    atoms: &Atoms,
    window: X11Window,
    monitors: &Monitors,
) -> Result<PickedModes, ConnectionError> {
    let property = atoms._XWAYLAND_RANDR_EMU_MONITOR_RECTS;
    let length = 4 * MAX_EMULATED_MODES;
    let rects = conn.get_property(false, window, property, AtomEnum::CARDINAL, 0, length)?;
    let asked = rects.sequence_number();
    let modes = match answer(Ok(rects))?.and_then(|reply| EmulatedModes::listed(&reply)) {
        Some(rects) => EmulatedModes::parse(&rects, &monitors.get(conn)?),
        None => EmulatedModes::default(),
    };
    Ok(PickedModes { asked, modes })
}

pub(super) fn fetch_primary_output(
    conn: &RustConnection,
    root: X11Window,
) -> Result<Option<PrimaryOutput>, ConnectionError> {
    let primary = conn.randr_get_output_primary(root)?;
    let asked = primary.sequence_number();
    let Some(output) = answer(Ok(primary))?.map(|reply| reply.output) else {
        return Ok(None);
    };
    let primary = |name| PrimaryOutput { asked, output, name };
    if output == x11rb::NONE {
        return Ok(Some(primary(None)));
    }
    let Some(resources) = answer(conn.randr_get_screen_resources_current(root))? else {
        return Ok(None);
    };
    let info = answer(conn.randr_get_output_info(output, resources.config_timestamp))?;
    Ok(info.map(|info| primary(Some(String::from_utf8_lossy(&info.name).into_owned()))))
}

/// Reads the events, and what is needed to handle them.
struct Reader {
    conn: Arc<RustConnection>,
    atoms: Atoms,
    root: X11Window,
    has_sync: bool,
    monitors: Monitors,
    /// The request each followed property of a window was last read with
    read: HashMap<X11Window, HashMap<Atom, SequenceNumber>>,
    /// Our windows that stay, and are offered the types of the selections
    selection_windows: [X11Window; 3],
    /// Our other windows with an incremental transfer to them
    incremental: HashSet<X11Window>,
}

impl Reader {
    /// Whether this client created the window
    fn is_ours(&self, window: X11Window) -> bool {
        let setup = self.conn.setup();
        window & !setup.resource_id_mask == setup.resource_id_base
    }

    /// Reads properties of a window, all with one round trip.
    fn properties(
        &self,
        window: X11Window,
        wanted: impl IntoIterator<Item = Wanted>,
    ) -> Result<Option<Properties>, ConnectionError> {
        let conn = &self.conn;
        let mut cookies = Vec::new();
        for (atom, type_, length) in wanted {
            cookies.push((atom, conn.get_property(false, window, atom, type_, 0, length)?));
        }

        let mut properties = Properties {
            asked: cookies.first().map_or(0, |(_, cookie)| cookie.sequence_number()),
            ..Default::default()
        };
        let mut gone = false;
        for (atom, cookie) in cookies {
            match answer(Ok(cookie))? {
                Some(value) => properties.values.push((atom, value)),
                None => gone = true,
            }
        }
        if gone {
            return Ok(None);
        }

        let counters = properties.get(self.atoms._NET_WM_SYNC_REQUEST_COUNTER);
        let counters = counters.and_then(|reply| Some(reply.value32()?.collect::<Vec<_>>()));
        let counter = match counters.as_deref() {
            Some([_, extended, ..]) => Some((*extended, SyncRequestCounter::Extended(*extended))),
            Some([basic]) => Some((*basic, SyncRequestCounter::Basic(*basic))),
            _ => None,
        };
        if let Some((id, counter)) = counter.filter(|_| self.has_sync) {
            // One that does not exist is none
            let value = answer(conn.sync_query_counter(id))?;
            properties.counter = value.map(|value| (counter, value.counter_value));
        }
        Ok(Some(properties))
    }

    /// Reads properties of a window. The loop takes all of them, so their changes until now are known then.
    fn follow(
        &mut self,
        window: X11Window,
        wanted: impl IntoIterator<Item = Wanted>,
    ) -> Result<Option<Properties>, ConnectionError> {
        let properties = self.properties(window, wanted)?;
        if let Some(properties) = &properties {
            let read = self.read.entry(window).or_default();
            read.extend(
                properties
                    .values
                    .iter()
                    .map(|(atom, _)| (*atom, properties.asked)),
            );
        }
        Ok(properties)
    }

    /// Whether the property was read after a change the event with this sequence number tells
    fn is_known(&self, window: X11Window, atom: Atom, event: SequenceNumber) -> bool {
        self.read
            .get(&window)
            .and_then(|read| read.get(&atom))
            .is_some_and(|request| event < *request)
    }

    /// The mime types of atoms. Those without a name are left out.
    fn mime_types(&self, atoms: impl Iterator<Item = Atom>) -> Result<Vec<String>, ConnectionError> {
        let mut names = Vec::new();
        for atom in atoms {
            names.push(match atom {
                x if x == self.atoms.TEXT => Ok("text/plain".to_string()),
                x if x == self.atoms.UTF8_STRING => Ok("text/plain;charset=utf-8".to_string()),
                x => Err(self.conn.get_atom_name(x)?),
            });
        }
        let mut mime_types = Vec::new();
        for name in names {
            match name {
                Ok(name) => mime_types.push(name),
                Err(cookie) => mime_types
                    .extend(answer(Ok(cookie))?.and_then(|reply| String::from_utf8(reply.name).ok())),
            }
        }
        Ok(mime_types)
    }

    fn new_window(&mut self, window: X11Window) -> Result<Answer, ConnectionError> {
        let conn = self.conn.clone();
        let class = answer(conn.get_window_attributes(window))?.map(|attributes| attributes.class);
        if class != Some(WindowClass::INPUT_OUTPUT) {
            return Ok(Answer::None);
        }
        // Before the properties are read, so that no change of them is missed
        let events = EventMask::PROPERTY_CHANGE | EventMask::FOCUS_CHANGE;
        conn.change_window_attributes(window, &ChangeWindowAttributesAux::new().event_mask(events))?
            .ignore_error();
        let geometry = conn.get_geometry(window);
        let atoms = self.atoms;
        let wanted = of_a_new_window(&atoms).into_iter();
        let properties = self.follow(window, wanted.filter_map(|atom| followed(&atoms, atom)))?;
        Ok(match (answer(geometry)?, properties) {
            (Some(geometry), Some(properties)) => Answer::Window(geometry, properties),
            _ => Answer::None,
        })
    }

    /// The window manager changes most of this itself. So it is asked once the loop handled all events before.
    fn map_request(&self, window: X11Window) -> Result<Answer, ConnectionError> {
        let conn = &self.conn;
        let attributes = conn.get_window_attributes(window);
        let geometry = conn.get_geometry(window);
        let wanted = [
            (self.atoms._NET_WM_STATE, AtomEnum::ATOM.into(), 1024),
            (self.atoms._NET_WM_DESKTOP, AtomEnum::CARDINAL.into(), 1),
        ];
        let hints = followed(&self.atoms, AtomEnum::WM_HINTS.into());
        // The loop takes nothing of a window that is mapped already, so this does not `follow` them
        let properties = self.properties(window, wanted.into_iter().chain(hints))?;
        Ok(match (answer(attributes)?, answer(geometry)?, properties) {
            (Some(attributes), Some(geometry), Some(properties)) => {
                Answer::Map(attributes, geometry, properties)
            }
            _ => Answer::None,
        })
    }

    fn selection(&self, window: X11Window, length: u32) -> Result<Option<GetPropertyReply>, ConnectionError> {
        let property = self.atoms._WL_SELECTION;
        answer(
            self.conn
                .get_property(true, window, property, AtomEnum::ANY, 0, length),
        )
    }

    /// Asks what is needed to handle an event. `announce` tells the loop something before that.
    fn answer(
        &mut self,
        event: &Event,
        sequence: SequenceNumber,
        announce: impl FnOnce(Message),
    ) -> Result<Answer, ConnectionError> {
        let conn = self.conn.clone();
        Ok(match event {
            Event::CreateNotify(n) if !self.is_ours(n.window) => self.new_window(n.window)?,
            Event::MapRequest(n) => self.map_request(n.window)?,
            Event::DestroyNotify(n) => {
                self.read.remove(&n.window);
                self.incremental.remove(&n.window);
                Answer::None
            }
            Event::PropertyNotify(n) if self.is_ours(n.window) => {
                let next_part = n.state == Property::NEW_VALUE
                    && n.atom == self.atoms._WL_SELECTION
                    && self.incremental.contains(&n.window);
                match next_part {
                    true => match self.selection(n.window, 0x1fffffff)? {
                        Some(part) => {
                            if part.value_len == 0 {
                                self.incremental.remove(&n.window);
                            }
                            Answer::Selection(part)
                        }
                        None => Answer::None,
                    },
                    false => Answer::None,
                }
            }
            Event::PropertyNotify(n) if n.window != self.root => {
                if self.is_known(n.window, n.atom, sequence) {
                    return Ok(Answer::Known);
                }
                let modes = self.atoms._XWAYLAND_RANDR_EMU_MONITOR_RECTS;
                if [modes, self.atoms._NET_WM_OPAQUE_REGION].contains(&n.atom) {
                    announce(Message::Outdated(n.window, n.atom));
                }
                if n.atom == modes {
                    let modes = fetch_modes(&conn, &self.atoms, n.window, &self.monitors)?;
                    let read = self.read.entry(n.window).or_default();
                    read.insert(n.atom, modes.asked);
                    return Ok(Answer::Modes(modes));
                }
                if followed(&self.atoms, n.atom).is_none() {
                    return Ok(Answer::None);
                }
                self.follow(n.window, read_together(&self.atoms, n.atom))?
                    .map_or(Answer::None, Answer::Properties)
            }
            Event::SelectionNotify(n) if self.is_ours(n.requestor) => {
                if n.target == self.atoms.TARGETS {
                    let targets = self.selection(n.requestor, 4096)?;
                    let targets = targets.filter(|reply| reply.type_ == AtomEnum::ATOM.into());
                    match targets.as_ref().and_then(|reply| reply.value32()) {
                        Some(targets) => {
                            let not_types = [self.atoms.TARGETS, self.atoms.TIMESTAMP];
                            Answer::MimeTypes(
                                self.mime_types(targets.filter(|atom| !not_types.contains(atom)))?,
                            )
                        }
                        None => Answer::None,
                    }
                } else if n.target != AtomEnum::NONE.into() {
                    match self.selection(n.requestor, 0x1fffffff)? {
                        Some(data) => {
                            if data.type_ == self.atoms.INCR && !self.selection_windows.contains(&n.requestor)
                            {
                                self.incremental.insert(n.requestor);
                            }
                            Answer::Selection(data)
                        }
                        None => Answer::None,
                    }
                } else {
                    Answer::None
                }
            }
            Event::SelectionRequest(n) => {
                let not_types = [self.atoms.TARGETS, self.atoms.TIMESTAMP, self.atoms.DELETE];
                Answer::MimeTypes(
                    self.mime_types([n.target].into_iter().filter(|atom| !not_types.contains(atom)))?,
                )
            }
            Event::ClientMessage(msg) if msg.type_ == self.atoms.XdndEnter && msg.format == 32 => {
                let data = msg.data.as_data32();
                if data[1] & 1 == 0 {
                    let types = data[2..].iter().copied().filter(|atom| *atom != x11rb::NONE);
                    return Ok(Answer::MimeTypes(self.mime_types(types)?));
                }
                let property = self.atoms.XdndTypeList;
                let list = conn.get_property(false, data[0], property, AtomEnum::ANY, 0, MAX_DRAG_TYPES);
                match answer(list)?.as_ref().and_then(|reply| reply.value32()) {
                    Some(types) => Answer::MimeTypes(self.mime_types(types)?),
                    None => Answer::None,
                }
            }
            Event::RandrNotify(n) if n.sub_code == Notify::OUTPUT_CHANGE => {
                fetch_primary_output(&conn, self.root)?.map_or(Answer::None, Answer::PrimaryOutput)
            }
            Event::RandrScreenChangeNotify(_) => {
                self.monitors.changed();
                Answer::Monitors(self.monitors.get(&conn)?)
            }
            _ => Answer::None,
        })
    }

    fn run(mut self, mut sender: Sender) {
        loop {
            let result = self
                .conn
                .wait_for_event_with_sequence()
                .and_then(|(event, sequence)| {
                    if matches!(event, Event::MapRequest(_)) && !sender.wait_until_handled() {
                        return Ok(false);
                    }
                    let answers = self.answer(&event, sequence, |message| sender.send(message))?;
                    sender.send(Message::Event(sequence, event, answers));
                    if sender.sent < MAX_PENDING {
                        return Ok(true);
                    }
                    // Go on when the X server did all the loop wanted done for the events so far
                    if !sender.wait_until_handled() {
                        return Ok(false);
                    }
                    answer(self.conn.get_input_focus())?;
                    Ok(true)
                });
            match result {
                Ok(true) => {}
                Ok(false) => break,
                // An event that cannot be parsed is lost, all else is permanent
                Err(ConnectionError::ParseError(err)) => warn!(?err, "Unable to parse an X11 event"),
                Err(err) => {
                    debug!(?err, "The connection to Xwayland ended");
                    break;
                }
            }
        }
    }
}

/// The events the loop did not handle yet, or `None` when it no longer wants any
#[derive(Debug)]
struct Unhandled {
    events: Mutex<Option<u32>>,
    changed: Condvar,
}

struct Sender {
    messages: mpsc::Sender<Message>,
    wake: ping::Ping,
    unhandled: Arc<Unhandled>,
    /// Sent since the X server last caught up
    sent: u32,
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.send(Message::Closed);
    }
}

impl Sender {
    fn send(&mut self, message: Message) {
        if let Some(events) = self.unhandled.events.lock().unwrap().as_mut() {
            *events += 1;
        }
        self.sent += 1;
        let _ = self.messages.send(message);
        self.wake.ping();
    }

    /// Waits until the loop handled everything. Returns false, if it no longer does.
    fn wait_until_handled(&mut self) -> bool {
        self.sent = 0;
        let events = self.unhandled.events.lock().unwrap();
        let waiting = |events: &mut Option<u32>| events.is_some_and(|events| events > 0);
        self.unhandled
            .changed
            .wait_while(events, waiting)
            .unwrap()
            .is_some()
    }
}

/// The events of the X server, for the compositor's loop
#[derive(Debug)]
pub(super) struct XwmEvents {
    conn: Arc<RustConnection>,
    messages: mpsc::Receiver<Message>,
    wake: ping::Ping,
    source: ping::PingSource,
    unhandled: Arc<Unhandled>,
}

impl XwmEvents {
    pub(super) fn new(
        conn: &Arc<RustConnection>,
        atoms: Atoms,
        root: X11Window,
        has_sync: bool,
        monitors: Monitors,
        selection_windows: [X11Window; 3],
    ) -> std::io::Result<Self> {
        let (sender, messages) = mpsc::channel();
        let (wake, source) = ping::make_ping()?;
        let unhandled = Arc::new(Unhandled {
            events: Mutex::new(Some(0)),
            changed: Condvar::new(),
        });
        let sender = Sender {
            messages: sender,
            wake: wake.clone(),
            unhandled: unhandled.clone(),
            sent: 0,
        };
        let reader = Reader {
            conn: conn.clone(),
            atoms,
            root,
            has_sync,
            monitors,
            read: HashMap::new(),
            selection_windows,
            incremental: HashSet::new(),
        };
        thread::Builder::new()
            .name("xwm-events".into())
            .spawn(move || reader.run(sender))?;
        Ok(XwmEvents {
            conn: conn.clone(),
            messages,
            wake,
            source,
            unhandled,
        })
    }
}

impl Drop for XwmEvents {
    fn drop(&mut self) {
        // The thread ends with either of them
        *self.unhandled.events.lock().unwrap() = None;
        self.unhandled.changed.notify_all();
        self.conn.stream().close();
    }
}

impl EventSource for XwmEvents {
    type Event = Message;
    type Metadata = ();
    type Ret = ();
    type Error = ping::PingError;

    fn process_events<C>(
        &mut self,
        readiness: Readiness,
        token: Token,
        mut callback: C,
    ) -> Result<PostAction, Self::Error>
    where
        C: FnMut(Self::Event, &mut Self::Metadata) -> Self::Ret,
    {
        let mut closed = false;
        let action = self.source.process_events(readiness, token, |_, _| {
            let start = Instant::now();
            while let Ok(message) = self.messages.try_recv() {
                closed |= matches!(message, Message::Closed);
                callback(message, &mut ());
                if let Some(events) = self.unhandled.events.lock().unwrap().as_mut() {
                    *events -= 1;
                }
                self.unhandled.changed.notify_all();
                if start.elapsed() > MAX_TURN {
                    self.wake.ping();
                    break;
                }
            }
        })?;
        Ok(if closed { PostAction::Remove } else { action })
    }

    fn register(&mut self, poll: &mut Poll, factory: &mut TokenFactory) -> calloop::Result<()> {
        self.source.register(poll, factory)
    }

    fn reregister(&mut self, poll: &mut Poll, factory: &mut TokenFactory) -> calloop::Result<()> {
        self.source.reregister(poll, factory)
    }

    fn unregister(&mut self, poll: &mut Poll) -> calloop::Result<()> {
        self.source.unregister(poll)
    }
}
