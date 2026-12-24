use std::sync::{Arc, Mutex, atomic::Ordering};

use portable_atomic::AtomicF64;
use wayland_protocols::wp::tablet::zv2::server::{
    zwp_tablet_seat_v2::ZwpTabletSeatV2,
    zwp_tablet_tool_v2::{self, ZwpTabletToolV2},
};
use wayland_server::{
    Client, Dispatch, DisplayHandle, Resource, Weak,
    backend::{ClientId, ObjectId},
    protocol::wl_surface::WlSurface,
};

use crate::{
    backend::input::{ButtonState, InputTime, TabletToolCapabilities, TabletToolDescriptor, TabletToolType},
    input::{
        pointer::{CursorImageAttributes, CursorImageStatus},
        tablet::{
            Tablet, TabletSeat, TabletSeatHandler, TabletSeatTrait,
            tool::{
                self, AxisFrame, ButtonEvent, DownEvent, MotionEvent, TabletToolGrab, TabletToolHandle,
                TabletToolInternal, TabletToolRc, TabletToolTarget, UpEvent, WeakTabletToolHandle,
            },
        },
    },
    utils::{Client as ClientCoords, Clock, Monotonic, Point, Serial, iter::new_locked_obj_iter_from_vec},
    wayland::{
        Dispatch2,
        compositor::{self, CompositorHandler},
        seat::{CURSOR_IMAGE_ROLE, WaylandFocus},
    },
};

impl<D: TabletSeatHandler + 'static> TabletToolHandle<D> {
    fn new_bound<F>(descriptor: TabletToolDescriptor, default_grab: F) -> Self
    where
        F: Fn() -> Box<dyn TabletToolGrab<D>> + Send + 'static,
    {
        Self {
            arc: Arc::new(TabletToolRc {
                descriptor,
                inner: Mutex::new(TabletToolInternal::new(default_grab)),
                grab: Mutex::new(None),
                wp_tablet_tool: WpTabletToolHandle {
                    bound: true,
                    last_proximity_in: Default::default(),
                    last_down: Default::default(),
                    entered: Default::default(),
                    known_instances: Default::default(),
                },
            }),
        }
    }

    /// Attempt to retrieve a [`TabletToolHandle`] from an existing resource
    pub fn from_resource(tool: &ZwpTabletToolV2) -> Option<Self> {
        tool.data::<TabletToolUserData<D>>()?.handle.upgrade()
    }

    /// Return the raw [`ZwpTabletToolV2`] instance for a particular [`Client`]
    pub fn client_tools<'a>(&'a self, client: &Client) -> impl Iterator<Item = ZwpTabletToolV2> + 'a {
        let guard = self.arc.wp_tablet_tool.known_instances.lock().unwrap();
        new_locked_obj_iter_from_vec(guard, client.id())
    }
}

impl<D: TabletSeatHandler + 'static> TabletSeat<D> {
    /// Add a new tool to a seat and exposes it to wayland clients.
    ///
    /// Tool are usually added on [TabletToolProximityEvent] event.
    ///
    /// Calling this method on a seat that already has the same tool will overwrite it, and will be
    /// seen by clients as if the tool was removed and a new one was added.
    ///
    /// [TabletToolProximityEvent]: crate::backend::input::InputEvent::TabletToolProximity
    pub fn add_wp_tool(
        &self,
        state: &mut D,
        dh: &DisplayHandle,
        tool_desc: &TabletToolDescriptor,
    ) -> TabletToolHandle<D>
    where
        D: Dispatch<ZwpTabletToolV2, TabletToolUserData<D>>,
        D: CompositorHandler,
        <D as TabletSeatHandler>::ToolFocus: WaylandFocus,
    {
        self.add_wp_tool_with_grab(state, dh, tool_desc, || Box::new(tool::grab::DefaultGrab))
    }

    /// Add a new tool to a seat and allows the use of a custom default [`TabletToolGrab`]
    ///
    /// The default ghrab is used in case no other grab is currently active. When using
    /// [`TabletSeat::add_wp_tool`], it will use [`tool::DefaultGrab`] which will install
    /// [`tool::DownGrab`] on a down event. [`tool::DownGrab`] makes sure all further event will use
    /// the same target until an up or physical proximity out event.
    ///
    /// See [`TabletSeat::add_wp_tool`] for more information.
    pub fn add_wp_tool_with_grab<F>(
        &self,
        state: &mut D,
        dh: &DisplayHandle,
        tool_desc: &TabletToolDescriptor,
        default_grab: F,
    ) -> TabletToolHandle<D>
    where
        D: Dispatch<ZwpTabletToolV2, TabletToolUserData<D>>,
        D: CompositorHandler,
        <D as TabletSeatHandler>::ToolFocus: WaylandFocus,
        F: Fn() -> Box<dyn TabletToolGrab<D>> + Send + 'static,
    {
        let inner = &mut self.arc.lock().unwrap();

        let tool = inner.add_tool(tool_desc, default_grab, TabletToolHandle::new_bound);
        let instances = &mut inner.instances;

        for seat in instances.iter() {
            let Ok(seat) = seat.upgrade() else {
                continue;
            };

            if let Ok(client) = dh.get_client(seat.id()) {
                tool.arc
                    .wp_tablet_tool
                    .new_instance(state, &client, dh, &seat, tool.clone(), tool_desc);
            }
        }

        tool
    }
}

/// User data for ZwpTabletToolV2 object
#[derive(Debug)]
pub struct TabletToolUserData<D: TabletSeatHandler> {
    pub(crate) handle: WeakTabletToolHandle<D>,
    seat_id: ObjectId,
    client_scale: Arc<AtomicF64>,
}

#[derive(Default, Debug)]
pub(crate) struct WpTabletToolHandle {
    pub(crate) bound: bool,
    pub(crate) last_proximity_in: Mutex<Option<Serial>>,
    pub(crate) last_down: Mutex<Option<Serial>>,
    /// The surface the tool is over, and the instances that were told so. Once destroyed the surface doesn't tell
    /// its client anymore, but these still have to hear the tool leave.
    entered: Mutex<Option<(ObjectId, Vec<Weak<ZwpTabletToolV2>>)>>,
    known_instances: Mutex<Vec<Weak<ZwpTabletToolV2>>>,
}

impl WpTabletToolHandle {
    pub(super) fn new_instance<D>(
        &self,
        state: &mut D,
        client: &Client,
        dh: &DisplayHandle,
        seat: &ZwpTabletSeatV2,
        handle: TabletToolHandle<D>,
        desc: &TabletToolDescriptor,
    ) where
        D: Dispatch<ZwpTabletToolV2, TabletToolUserData<D>>,
        D: CompositorHandler,
        D: TabletSeatHandler,
        <D as TabletSeatHandler>::ToolFocus: WaylandFocus,
        D: 'static,
    {
        if !self.bound {
            return;
        }

        let client_scale = state.client_compositor_state(client).clone_client_scale();
        let wp_tool = client
            .create_resource::<ZwpTabletToolV2, _, D>(
                dh,
                seat.version(),
                TabletToolUserData {
                    handle: handle.downgrade(),
                    seat_id: seat.id(),
                    client_scale,
                },
            )
            .unwrap();

        seat.tool_added(&wp_tool);

        wp_tool._type(desc.tool_type.into());

        let high: u32 = (desc.hardware_serial >> 32) as u32;
        let low: u32 = desc.hardware_serial as u32;
        wp_tool.hardware_serial(high, low);

        let high: u32 = (desc.hardware_id_wacom >> 32) as u32;
        let low: u32 = desc.hardware_id_wacom as u32;
        wp_tool.hardware_id_wacom(high, low);

        if desc.capabilities.contains(TabletToolCapabilities::PRESSURE) {
            wp_tool.capability(zwp_tablet_tool_v2::Capability::Pressure);
        }

        if desc.capabilities.contains(TabletToolCapabilities::DISTANCE) {
            wp_tool.capability(zwp_tablet_tool_v2::Capability::Distance);
        }

        if desc.capabilities.contains(TabletToolCapabilities::TILT) {
            wp_tool.capability(zwp_tablet_tool_v2::Capability::Tilt);
        }

        if desc.capabilities.contains(TabletToolCapabilities::SLIDER) {
            wp_tool.capability(zwp_tablet_tool_v2::Capability::Slider);
        }

        if desc.capabilities.contains(TabletToolCapabilities::ROTATION) {
            wp_tool.capability(zwp_tablet_tool_v2::Capability::Rotation);
        }

        if desc.capabilities.contains(TabletToolCapabilities::WHEEL) {
            wp_tool.capability(zwp_tablet_tool_v2::Capability::Wheel);
        }

        wp_tool.done();
        self.known_instances.lock().unwrap().push(wp_tool.downgrade());

        let guard = handle.arc.inner.lock().unwrap();
        if let Some((focus, _location)) = &guard.focus {
            if focus.same_client_as(&wp_tool.id()) {
                if let Some(surface) = focus.wl_surface() {
                    let tablet = guard.tablet.as_ref().unwrap();
                    if let Some(wp_tablet) =
                        tablet.arc.wp_tablet.focused_tablet_for_seat(&surface, &seat.id())
                    {
                        let serial = self.last_proximity_in.lock().unwrap().unwrap();
                        wp_tool.proximity_in(serial.into(), &wp_tablet, &surface);
                        if let Some((id, tools)) = self.entered.lock().unwrap().as_mut() {
                            if *id == surface.id() {
                                tools.push(wp_tool.downgrade());
                            }
                        }

                        if let Some(serial) = *self.last_down.lock().unwrap() {
                            wp_tool.down(serial.into());
                        }

                        // TODO: send axis, motion, button.

                        let time = Clock::<Monotonic>::new().now().as_millis();
                        wp_tool.frame(time);
                    }
                }
            }
        }
    }

    fn proximity_in<D: TabletSeatHandler + 'static>(
        &self,
        surface: &WlSurface,
        tablet: &Tablet,
        serial: Serial,
    ) {
        *self.last_proximity_in.lock().unwrap() = Some(serial);
        let mut entered = Vec::new();

        self.for_each_focused_tool(surface, |wp_tool| {
            let seat_id = &wp_tool.data::<TabletToolUserData<D>>().unwrap().seat_id;

            let Some(wp_tablet) = tablet.arc.wp_tablet.focused_tablet_for_seat(surface, seat_id) else {
                return;
            };

            wp_tool.proximity_in(serial.0, &wp_tablet, surface);
            entered.push(wp_tool.downgrade());
        });

        *self.entered.lock().unwrap() = Some((surface.id(), entered));
    }

    fn proximity_out(&self, surface: &WlSurface) {
        self.for_each_focused_tool(surface, |wp_tool| {
            wp_tool.proximity_out();
        });

        *self.last_proximity_in.lock().unwrap() = None;
    }

    fn down(&self, surface: &WlSurface, event: &DownEvent) {
        let serial = event.serial;
        *self.last_down.lock().unwrap() = Some(serial);

        self.for_each_focused_tool(surface, |wp_tool| {
            wp_tool.down(serial.0);
        });
    }

    fn up(&self, surface: &WlSurface) {
        self.for_each_focused_tool(surface, |wp_tool| {
            wp_tool.up();
        });

        *self.last_down.lock().unwrap() = None;
    }

    fn motion<D: TabletSeatHandler + 'static>(&self, surface: &WlSurface, event: &MotionEvent) {
        self.for_each_focused_tool(surface, |wp_tool| {
            let client_scale = wp_tool
                .data::<TabletToolUserData<D>>()
                .unwrap()
                .client_scale
                .load(Ordering::Acquire);

            let Point { x, y, .. } = event.location.to_client(client_scale);
            wp_tool.motion(x, y);
        })
    }

    fn axis(&self, surface: &WlSurface, frame: AxisFrame) {
        const NORMALIZE: f64 = 65535.0;
        fn normalize(value: f64) -> u32 {
            (value * NORMALIZE) as u32
        }

        self.for_each_focused_tool(surface, |wp_tool| {
            let AxisFrame {
                pressure,
                distance,
                tilt,
                rotation,
                slider,
                wheel,
            } = frame;

            if let Some(pressure) = pressure.map(normalize) {
                wp_tool.pressure(pressure);
            }

            if let Some(distance) = distance.map(normalize) {
                wp_tool.distance(distance);
            }

            if let Some((tilt_x, tilt_y)) = tilt {
                wp_tool.tilt(tilt_x, tilt_y);
            }

            if let Some(degrees) = rotation {
                wp_tool.rotation(degrees);
            }

            if let Some(slider) = slider.map(|s| (s * NORMALIZE) as i32) {
                wp_tool.slider(slider);
            }

            if let Some((degrees, clicks)) = wheel {
                wp_tool.wheel(degrees, clicks);
            }
        });
    }

    fn button(&self, surface: &WlSurface, event: &ButtonEvent) {
        self.for_each_focused_tool(surface, |wp_tool| {
            let ButtonEvent {
                serial,
                button,
                state,
                ..
            } = *event;
            wp_tool.button(serial.0, button, state.into());
        });
    }

    fn frame(&self, surface: &WlSurface, time: InputTime) {
        self.for_each_focused_tool(surface, |wp_tool| {
            wp_tool.frame(time.millis());
        });

        // The frame after proximity_out is the last event for a surface
        if self.last_proximity_in.lock().unwrap().is_none() {
            *self.entered.lock().unwrap() = None;
        }
    }

    fn for_each_focused_tool(&self, surface: &WlSurface, mut f: impl FnMut(ZwpTabletToolV2)) {
        if !surface.is_alive() {
            let entered = self.entered.lock().unwrap();
            let entered = entered.iter().filter(|(id, _)| *id == surface.id());
            entered
                .flat_map(|(_, tools)| tools)
                .filter_map(|tool| tool.upgrade().ok())
                .for_each(f);
            return;
        }

        let inner = self.known_instances.lock().unwrap();

        for tool in &*inner {
            let Ok(tool) = tool.upgrade() else {
                continue;
            };

            if tool.id().same_client_as(&surface.id()) {
                f(tool.clone())
            }
        }
    }
}

impl Drop for WpTabletToolHandle {
    fn drop(&mut self) {
        let mut guard = self.known_instances.lock().unwrap();

        for tool in guard.drain(..) {
            let Ok(wp_tool) = tool.upgrade() else { continue };

            wp_tool.removed();
        }
    }
}

impl From<TabletToolType> for zwp_tablet_tool_v2::Type {
    #[inline]
    fn from(from: TabletToolType) -> zwp_tablet_tool_v2::Type {
        match from {
            TabletToolType::Pen => zwp_tablet_tool_v2::Type::Pen,
            TabletToolType::Eraser => zwp_tablet_tool_v2::Type::Eraser,
            TabletToolType::Brush => zwp_tablet_tool_v2::Type::Brush,
            TabletToolType::Pencil => zwp_tablet_tool_v2::Type::Pencil,
            TabletToolType::Airbrush => zwp_tablet_tool_v2::Type::Airbrush,
            TabletToolType::Mouse => zwp_tablet_tool_v2::Type::Mouse,
            TabletToolType::Lens => zwp_tablet_tool_v2::Type::Lens,
            _ => zwp_tablet_tool_v2::Type::Pen,
        }
    }
}

impl From<ButtonState> for zwp_tablet_tool_v2::ButtonState {
    #[inline]
    fn from(from: ButtonState) -> zwp_tablet_tool_v2::ButtonState {
        match from {
            ButtonState::Pressed => zwp_tablet_tool_v2::ButtonState::Pressed,
            ButtonState::Released => zwp_tablet_tool_v2::ButtonState::Released,
        }
    }
}

impl<D> Dispatch2<ZwpTabletToolV2, D> for TabletToolUserData<D>
where
    D: TabletSeatHandler,
    <D as TabletSeatHandler>::ToolFocus: WaylandFocus,
    D: 'static,
{
    fn request(
        &self,
        state: &mut D,
        _client: &wayland_server::Client,
        tool: &ZwpTabletToolV2,
        request: <ZwpTabletToolV2 as wayland_server::Resource>::Request,
        _dhandle: &wayland_server::DisplayHandle,
        _data_init: &mut wayland_server::DataInit<'_, D>,
    ) {
        let Some(handle) = self.handle.upgrade() else {
            return;
        };

        match request {
            zwp_tablet_tool_v2::Request::SetCursor {
                serial,
                surface,
                hotspot_x,
                hotspot_y,
            } => {
                if !allow_setting_cursor(&handle, Serial(serial), &tool.id()) {
                    return;
                }

                let cursor_image = match surface {
                    Some(surface) => {
                        if compositor::give_role(&surface, CURSOR_IMAGE_ROLE).is_err()
                            && compositor::get_role(&surface) != Some(CURSOR_IMAGE_ROLE)
                        {
                            tool.post_error(
                                zwp_tablet_tool_v2::Error::Role,
                                "Given wl_surface has another role.",
                            );
                            return;
                        }

                        compositor::with_states(&surface, |states| {
                            states.data_map.insert_if_missing_threadsafe(|| {
                                Mutex::new(CursorImageAttributes {
                                    hotspot: (0, 0).into(),
                                })
                            });

                            let client_scale = tool
                                .data::<TabletToolUserData<D>>()
                                .unwrap()
                                .client_scale
                                .load(Ordering::Acquire);

                            let hotspot = Point::<i32, ClientCoords>::from((hotspot_x, hotspot_y))
                                .to_f64()
                                .to_logical(client_scale)
                                .to_i32_round();

                            states
                                .data_map
                                .get::<Mutex<CursorImageAttributes>>()
                                .unwrap()
                                .lock()
                                .unwrap()
                                .hotspot = hotspot;
                        });

                        CursorImageStatus::Surface(surface)
                    }
                    None => CursorImageStatus::Hidden,
                };

                state.tablet_tool_image(handle.descriptor(), cursor_image);
            }
            zwp_tablet_tool_v2::Request::Destroy => {
                // Nothing to do
            }
            _ => unreachable!(),
        }
    }

    fn destroyed(&self, _state: &mut D, _client: ClientId, tool: &ZwpTabletToolV2) {
        let Some(handle) = self.handle.upgrade() else {
            return;
        };

        handle
            .arc
            .wp_tablet_tool
            .known_instances
            .lock()
            .unwrap()
            .retain(|i| i.id() != tool.id())
    }
}

impl<D> TabletToolTarget<D> for WlSurface
where
    D: TabletSeatHandler + 'static,
{
    fn proximity_in(
        &self,
        seat: &crate::input::Seat<D>,
        _data: &mut D,
        tool_descriptor: &TabletToolDescriptor,
        tablet: &Tablet,
        serial: Serial,
    ) {
        let tablet_seat = seat.tablet_seat();

        if let Some(tool) = tablet_seat.get_tool(tool_descriptor) {
            tool.arc.wp_tablet_tool.proximity_in::<D>(self, tablet, serial);
        }
    }

    fn proximity_out(
        &self,
        seat: &crate::input::Seat<D>,
        _data: &mut D,
        tool_descriptor: &TabletToolDescriptor,
    ) {
        let tablet_seat = seat.tablet_seat();

        if let Some(tool) = tablet_seat.get_tool(tool_descriptor) {
            tool.arc.wp_tablet_tool.proximity_out(self);
        }
    }

    fn down(
        &self,
        seat: &crate::input::Seat<D>,
        _data: &mut D,
        tool_descriptor: &TabletToolDescriptor,
        event: &DownEvent,
    ) {
        let tablet_seat = seat.tablet_seat();

        if let Some(tool) = tablet_seat.get_tool(tool_descriptor) {
            tool.arc.wp_tablet_tool.down(self, event);
        }
    }

    fn up(
        &self,
        seat: &crate::input::Seat<D>,
        _data: &mut D,
        tool_descriptor: &TabletToolDescriptor,
        _event: &UpEvent,
    ) {
        let tablet_seat = seat.tablet_seat();

        if let Some(tool) = tablet_seat.get_tool(tool_descriptor) {
            tool.arc.wp_tablet_tool.up(self);
        }
    }

    fn motion(
        &self,
        seat: &crate::input::Seat<D>,
        _data: &mut D,
        tool_descriptor: &TabletToolDescriptor,
        event: &MotionEvent,
    ) {
        let tablet_seat = seat.tablet_seat();

        if let Some(tool) = tablet_seat.get_tool(tool_descriptor) {
            tool.arc.wp_tablet_tool.motion::<D>(self, event);
        }
    }

    fn axis(
        &self,
        seat: &crate::input::Seat<D>,
        _data: &mut D,
        tool_descriptor: &TabletToolDescriptor,
        frame: AxisFrame,
    ) {
        let tablet_seat = seat.tablet_seat();

        if let Some(tool) = tablet_seat.get_tool(tool_descriptor) {
            tool.arc.wp_tablet_tool.axis(self, frame);
        }
    }

    fn button(
        &self,
        seat: &crate::input::Seat<D>,
        _data: &mut D,
        tool_descriptor: &TabletToolDescriptor,
        event: &ButtonEvent,
    ) {
        let tablet_seat = seat.tablet_seat();

        if let Some(tool) = tablet_seat.get_tool(tool_descriptor) {
            tool.arc.wp_tablet_tool.button(self, event);
        }
    }

    fn frame(
        &self,
        seat: &crate::input::Seat<D>,
        _data: &mut D,
        tool_descriptor: &TabletToolDescriptor,
        time: InputTime,
    ) {
        let tablet_seat = seat.tablet_seat();

        if let Some(tool) = tablet_seat.get_tool(tool_descriptor) {
            tool.arc.wp_tablet_tool.frame(self, time);
        }
    }
}

pub(crate) fn allow_setting_cursor<D>(
    handle: &TabletToolHandle<D>,
    serial: Serial,
    object_id: &ObjectId,
) -> bool
where
    D: TabletSeatHandler + 'static,
    <D as TabletSeatHandler>::ToolFocus: WaylandFocus,
{
    // Allow client if there is a tool grab for that client. Like drag and drop.
    if handle
        .grab_start_data()
        .and_then(|data| data.focus)
        .is_some_and(|focus| focus.0.same_client_as(object_id))
    {
        return true;
    }

    if !handle
        .arc
        .wp_tablet_tool
        .last_proximity_in
        .lock()
        .unwrap()
        .is_some_and(|last_serial| last_serial == serial)
    {
        return false; // Ignore mismatches in serial
    }

    // Only allow setting the cursor icon if the current tool focus is of the same
    // client.
    handle
        .arc
        .inner
        .lock()
        .unwrap()
        .focus
        .as_ref()
        .is_some_and(|(focus, _)| focus.same_client_as(object_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        input::{
            Seat, SeatHandler, SeatState,
            tablet::{
                TabletDescriptor,
                tool::{ProximityInEvent, ProximityOutEvent},
            },
        },
        utils::{IsAlive, Logical, SERIAL_COUNTER},
        wayland::{
            compositor::{CompositorClientState, CompositorState, SurfaceUserData},
            pointer_constraints::PointerConstraintsHandler,
            tablet_manager::TabletSeatUserData,
        },
    };
    use std::{
        io::{Read, Write},
        os::unix::net::UnixStream,
    };
    use wayland_server::{Display, backend::ClientData};
    use zwp_tablet_tool_v2 as wp;

    #[derive(Default)]
    struct TestClientData(CompositorClientState);

    impl ClientData for TestClientData {}

    struct TestState {
        compositor: CompositorState,
        seat: SeatState<Self>,
    }

    impl CompositorHandler for TestState {
        fn compositor_state(&mut self) -> &mut CompositorState {
            &mut self.compositor
        }
        fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
            &client.get_data::<TestClientData>().unwrap().0
        }
        fn commit(&mut self, _: &WlSurface) {}
    }
    impl SeatHandler for TestState {
        type KeyboardFocus = WlSurface;
        type PointerFocus = WlSurface;
        type TouchFocus = WlSurface;
        fn seat_state(&mut self) -> &mut SeatState<Self> {
            &mut self.seat
        }
    }
    impl TabletSeatHandler for TestState {
        type ToolFocus = WlSurface;
    }
    impl PointerConstraintsHandler for TestState {}
    crate::delegate_dispatch2!(TestState);

    /// A client that bound the tablet seat, and the other end of its connection
    struct TestClient {
        client: Client,
        peer: UnixStream,
        surface: WlSurface,
    }

    struct Test {
        display: Display<TestState>,
        state: TestState,
        seat: Seat<TestState>,
        tablet: Tablet,
        tool: TabletToolHandle<TestState>,
    }

    impl Test {
        fn new() -> Self {
            let display = Display::new().unwrap();
            let dh = display.handle();
            let mut state = TestState {
                compositor: CompositorState::new::<TestState>(&dh),
                seat: SeatState::new(),
            };
            let seat = state.seat.new_seat("test");
            let tablet = TabletDescriptor {
                name: "tablet".into(),
                usb_id: None,
                syspath: None,
            };
            let tool = TabletToolDescriptor {
                tool_type: TabletToolType::Pen,
                hardware_serial: 1,
                hardware_id_wacom: 0,
                capabilities: TabletToolCapabilities::PRESSURE,
            };
            let tablet = seat.tablet_seat().add_wp_tablet(&dh, &tablet);
            let tool = seat.tablet_seat().add_wp_tool(&mut state, &dh, &tool);
            Self {
                display,
                state,
                seat,
                tablet,
                tool,
            }
        }

        fn client(&mut self) -> TestClient {
            let mut dh = self.display.handle();
            let (server, peer) = UnixStream::pair().unwrap();
            peer.set_nonblocking(true).unwrap();
            let client = dh
                .insert_client(server, Arc::new(TestClientData::default()))
                .unwrap();
            let surface = SurfaceUserData::test_surface::<TestState>(&client, &dh);
            let mut client = TestClient {
                client,
                peer,
                surface,
            };
            self.bind(&client);
            // (what the tool is, which it hears first)
            self.heard(&mut client);
            client
        }

        fn bind(&mut self, client: &TestClient) {
            let (dh, tablet_seat) = (self.display.handle(), self.seat.tablet_seat());
            let data = TabletSeatUserData {
                handle: tablet_seat.downgrade(),
            };
            let instance = client
                .client
                .create_resource::<ZwpTabletSeatV2, _, TestState>(&dh, 1, data)
                .unwrap();
            tablet_seat.add_instance(&mut self.state, &dh, &instance, &client.client);
        }

        /// The tool presses its tip and a button on the surface of `client`
        fn enters(&mut self, client: &mut TestClient) {
            let (serial, time) = (SERIAL_COUNTER.next_serial(), InputTime::now());
            let focus = Some((client.surface.clone(), Point::default()));
            let event = ProximityInEvent {
                location: Point::default(),
                axis: None,
                serial,
                time,
            };
            let (tool, state) = (&self.tool, &mut self.state);
            tool.proximity_in(state, focus, self.tablet.clone(), &event);
            tool.down(state, &DownEvent { serial, time });
            let event = ButtonEvent {
                serial,
                button: 0x14b,
                state: ButtonState::Pressed,
                time,
            };
            tool.button(state, &event);
            tool.frame(state, time);
            assert_eq!(self.heard(client), ENTERS);
        }

        fn destroys_its_surface(&mut self, client: &mut TestClient) {
            // wl_surface.destroy: the object, the size of the message and opcode 0
            let destroy = [client.surface.id().protocol_id(), 8 << 16];
            client
                .peer
                .write_all(&destroy.map(u32::to_ne_bytes).concat())
                .unwrap();
            self.display.dispatch_clients(&mut self.state).unwrap();
            assert!(!client.surface.alive());
        }

        fn moves_to(&mut self, surface: Option<&WlSurface>) {
            let event = MotionEvent {
                location: Point::<f64, Logical>::default(),
                serial: SERIAL_COUNTER.next_serial(),
                time: InputTime::now(),
            };
            let focus = surface.map(|s| (s.clone(), Point::default()));
            self.tool.motion(&mut self.state, focus, &event);
            self.tool.frame(&mut self.state, event.time);
        }

        /// Opcodes of the events the tool `client` bound last got since the last call
        fn heard(&mut self, client: &mut TestClient) -> Vec<u16> {
            self.display.flush_clients().unwrap();
            let tool = self.tool.client_tools(&client.client).last().unwrap().id();
            let mut bytes = Vec::new();
            // (nothing more to read is an error as well)
            let _ = client.peer.read_to_end(&mut bytes);
            let word = |at: usize| u32::from_ne_bytes(bytes[at..at + 4].try_into().unwrap());
            let (mut at, mut heard) = (0, Vec::new());
            while at < bytes.len() {
                let (object, size) = (word(at), word(at + 4) >> 16);
                if object == tool.protocol_id() {
                    heard.push(word(at + 4) as u16);
                }
                at += size as usize;
            }
            heard
        }
    }

    /// With its tip and a button down
    const ENTERS: [u16; 5] = [
        wp::EVT_PROXIMITY_IN_OPCODE,
        wp::EVT_MOTION_OPCODE,
        wp::EVT_DOWN_OPCODE,
        wp::EVT_BUTTON_OPCODE,
        wp::EVT_FRAME_OPCODE,
    ];
    const LEAVES: [u16; 5] = [
        wp::EVT_BUTTON_OPCODE,
        wp::EVT_PRESSURE_OPCODE,
        wp::EVT_UP_OPCODE,
        wp::EVT_PROXIMITY_OUT_OPCODE,
        wp::EVT_FRAME_OPCODE,
    ];

    #[test]
    fn client_of_a_destroyed_surface_hears_the_tool_leave() {
        let mut test = Test::new();
        let mut client = test.client();
        test.enters(&mut client);
        test.destroys_its_surface(&mut client);
        test.moves_to(None);
        assert_eq!(test.heard(&mut client), LEAVES);

        // once: the tool isn't its anymore
        let time = InputTime::now();
        let event = ProximityOutEvent {
            serial: SERIAL_COUNTER.next_serial(),
            time,
        };
        test.tool.proximity_out(&mut test.state, &event);
        test.tool.frame(&mut test.state, time);
        assert_eq!(test.heard(&mut client), [0; 0]);
        assert!(test.tool.arc.wp_tablet_tool.entered.lock().unwrap().is_none());
    }

    #[test]
    fn instance_bound_under_the_tool_hears_it_leave_a_destroyed_surface() {
        let mut test = Test::new();
        let mut client = test.client();
        test.enters(&mut client);
        test.bind(&client);
        let enters = [
            wp::EVT_PROXIMITY_IN_OPCODE,
            wp::EVT_DOWN_OPCODE,
            wp::EVT_FRAME_OPCODE,
        ];
        assert!(test.heard(&mut client).ends_with(&enters));
        test.destroys_its_surface(&mut client);
        test.moves_to(None);
        assert_eq!(test.heard(&mut client), LEAVES);
    }

    #[test]
    fn tool_moves_on_from_a_destroyed_surface() {
        let mut test = Test::new();
        let (mut client, mut next) = (test.client(), test.client());
        test.enters(&mut client);
        test.destroys_its_surface(&mut client);
        let surface = next.surface.clone();
        test.moves_to(Some(&surface));
        assert_eq!(test.heard(&mut client), LEAVES);
        assert_eq!(test.heard(&mut next), ENTERS);
        test.moves_to(None);
        assert_eq!(test.heard(&mut client), [0; 0]);
        assert_eq!(test.heard(&mut next), LEAVES);
    }

    #[test]
    fn frame_of_a_destroyed_surface_is_not_for_the_next_client() {
        let mut test = Test::new();
        let (mut client, mut next) = (test.client(), test.client());
        test.enters(&mut client);
        test.destroys_its_surface(&mut client);

        // out and in again, elsewhere, within one frame
        let (serial, time) = (SERIAL_COUNTER.next_serial(), InputTime::now());
        test.tool
            .proximity_out(&mut test.state, &ProximityOutEvent { serial, time });
        let focus = Some((next.surface.clone(), Point::default()));
        let event = ProximityInEvent {
            location: Point::default(),
            axis: None,
            serial,
            time,
        };
        test.tool
            .proximity_in(&mut test.state, focus, test.tablet.clone(), &event);
        test.tool.frame(&mut test.state, time);
        let enters = [
            wp::EVT_PROXIMITY_IN_OPCODE,
            wp::EVT_MOTION_OPCODE,
            wp::EVT_FRAME_OPCODE,
        ];
        assert_eq!(test.heard(&mut next), enters);
    }

    #[test]
    fn tool_leaves_a_surface_whose_client_is_gone() {
        let mut test = Test::new();
        let mut client = test.client();
        test.enters(&mut client);
        test.destroys_its_surface(&mut client);
        drop(client);
        test.display.dispatch_clients(&mut test.state).unwrap();
        test.moves_to(None);
        assert!(test.tool.current_focus().is_none());
    }
}
