use std::{fmt, sync::Arc};

#[cfg(feature = "wayland_frontend")]
use wayland_server::DisplayHandle;

#[cfg(feature = "wayland_frontend")]
use crate::input::tablet::TabletSeatTrait;
#[cfg(feature = "xwayland")]
use crate::{wayland::seat::WaylandFocus, xwayland::XWaylandClientData};
#[cfg(feature = "xwayland")]
use wayland_server::Resource;

use crate::{
    backend::input::InputTime,
    input::{
        Seat, SeatHandler,
        dnd::OfferData,
        pointer::{
            AxisFrame, ButtonEvent, GestureHoldBeginEvent, GestureHoldEndEvent, GesturePinchBeginEvent,
            GesturePinchEndEvent, GesturePinchUpdateEvent, GestureSwipeBeginEvent, GestureSwipeEndEvent,
            GestureSwipeUpdateEvent, GrabStartData as PointerGrabStartData,
            MotionEvent as PointerMotionEvent, PointerGrab, PointerInnerHandle, RelativeMotionEvent,
        },
        tablet::{
            TabletSeatHandler,
            tool::{
                AxisFrame as ToolAxisFrame, ButtonEvent as ToolButtonEvent, DownEvent as ToolDownEvent,
                GrabStartData as TabletToolGrabStartData, MotionEvent as ToolMotionEvent, ProximityInEvent,
                ProximityOutEvent, TabletToolGrab, TabletToolInnerHandle, UpEvent as ToolUpEvent,
            },
        },
        touch::{
            DownEvent, GrabStartData as TouchGrabStartData, MotionEvent as TouchMotionEvent, TouchGrab,
            TouchInnerHandle, UpEvent,
        },
    },
    utils::{Logical, Point, SERIAL_COUNTER, Serial},
};

use super::{DndFocus, Source};

/// Type of interaction that started a DnD grab
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GrabType {
    /// Pointer input was validated for the requested grab
    Pointer,
    /// Touch input was validated for the requested grab
    Touch,
    /// Tablet tool input was validated for the requested grab
    TabletTool,
}

#[cfg(feature = "wayland_frontend")]
impl GrabType {
    /// The type of the device of this seat, which is grabbed with this serial, if any
    pub(crate) fn from_serial<D: TabletSeatHandler + 'static>(
        seat: &Seat<D>,
        serial: Serial,
    ) -> Option<Self> {
        if seat.get_pointer().is_some_and(|pointer| pointer.has_grab(serial)) {
            Some(Self::Pointer)
        } else if seat.get_touch().is_some_and(|touch| touch.has_grab(serial)) {
            Some(Self::Touch)
        } else if seat
            .tablet_seat()
            .get_tools()
            .values()
            .any(|tool| tool.has_grab(serial))
        {
            Some(Self::TabletTool)
        } else {
            None
        }
    }
}

/// Grab during a client-initiated DnD operation.
pub struct DnDGrab<D: TabletSeatHandler, S: Source, F: DndFocus<D> + 'static> {
    #[cfg(feature = "wayland_frontend")]
    dh: DisplayHandle,
    pointer_start_data: Option<PointerGrabStartData<D>>,
    touch_start_data: Option<TouchGrabStartData<D>>,
    tablet_tool_start_data: Option<TabletToolGrabStartData<D>>,
    last_position: Point<f64, Logical>,
    data_source: Arc<S>,
    current_focus: Option<F>,
    offer_data: Option<F::OfferData<S>>,
    seat: Seat<D>,
    should_drop: bool,
}

impl<D, S, F> fmt::Debug for DnDGrab<D, S, F>
where
    D: TabletSeatHandler + 'static,
    S: Source + fmt::Debug,
    F: DndFocus<D> + fmt::Debug + 'static,
    F::OfferData<S>: fmt::Debug + 'static,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut f = f.debug_struct("DnDGrab");

        #[cfg(feature = "wayland_frontend")]
        {
            f.field("dh", &self.dh);
        }

        f.field("pointer_start_data", &self.pointer_start_data)
            .field("touch_start_data", &self.touch_start_data)
            .field("tablet_tool_start_data", &self.tablet_tool_start_data)
            .field("last_position", &self.last_position)
            .field("data_source", &self.data_source)
            .field("current_focus", &self.current_focus)
            .field("offer_data", &self.offer_data)
            .field("seat", &self.seat)
            .finish()
    }
}

impl<D: TabletSeatHandler, S: Source> DnDGrab<D, S, D::PointerFocus>
where
    D::PointerFocus: DndFocus<D>,
{
    /// Create a new DnDGrab from an implicit pointer grab for a given source
    pub fn new_pointer(
        #[cfg(feature = "wayland_frontend")] dh: &DisplayHandle,
        start_data: PointerGrabStartData<D>,
        source: S,
        seat: Seat<D>,
    ) -> Self {
        let last_position = start_data.location;
        Self {
            #[cfg(feature = "wayland_frontend")]
            dh: dh.clone(),
            pointer_start_data: Some(start_data),
            touch_start_data: None,
            tablet_tool_start_data: None,
            last_position,
            data_source: Arc::new(source),
            current_focus: None,
            offer_data: None,
            seat,
            should_drop: false,
        }
    }
}

impl<D: TabletSeatHandler, S: Source> DnDGrab<D, S, D::TouchFocus>
where
    D::TouchFocus: DndFocus<D>,
{
    /// Create a new DnDGrab from an implicit touch grab for a given source
    pub fn new_touch(
        #[cfg(feature = "wayland_frontend")] dh: &DisplayHandle,
        start_data: TouchGrabStartData<D>,
        source: S,
        seat: Seat<D>,
    ) -> Self {
        let last_position = start_data.location;
        Self {
            #[cfg(feature = "wayland_frontend")]
            dh: dh.clone(),
            pointer_start_data: None,
            touch_start_data: Some(start_data),
            tablet_tool_start_data: None,
            last_position,
            data_source: Arc::new(source),
            current_focus: None,
            offer_data: None,
            seat,
            should_drop: false,
        }
    }
}

impl<D: TabletSeatHandler, S: Source> DnDGrab<D, S, D::ToolFocus>
where
    D::ToolFocus: DndFocus<D>,
{
    /// Create a new DnDGrab from an implicit tablet tool grab for a given source
    pub fn new_tablet_tool(
        #[cfg(feature = "wayland_frontend")] dh: &DisplayHandle,
        start_data: TabletToolGrabStartData<D>,
        source: S,
        seat: Seat<D>,
    ) -> Self {
        let last_position = start_data.location;
        Self {
            #[cfg(feature = "wayland_frontend")]
            dh: dh.clone(),
            pointer_start_data: None,
            touch_start_data: None,
            tablet_tool_start_data: Some(start_data),
            last_position,
            data_source: Arc::new(source),
            current_focus: None,
            offer_data: None,
            seat,
            should_drop: false,
        }
    }
}

/// Enum over DndFocus candidates receiving a drop from `DnDGrab`
pub enum DndTarget<'a, D: TabletSeatHandler> {
    /// A Pointer-based DnDGrab ended on a `D::PointerFocus`
    Pointer(&'a D::PointerFocus),
    /// A Touch-based DnDGrab ended on a `D::TouchFocus`
    Touch(&'a D::TouchFocus),
    /// A tablet-tool-based DnDGrab ended on a `D::ToolFocus`
    TabletTool(&'a D::ToolFocus),
}

impl<D: TabletSeatHandler> fmt::Debug for DndTarget<'_, D>
where
    D::PointerFocus: fmt::Debug,
    D::TouchFocus: fmt::Debug,
    D::ToolFocus: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pointer(p) => f.debug_tuple("DndTarget::Pointer").field(p).finish(),
            Self::Touch(t) => f.debug_tuple("DndTarget::Touch").field(t).finish(),
            Self::TabletTool(t) => f.debug_tuple("DndTarget::TabletTool").field(t).finish(),
        }
    }
}

impl<'a, D: TabletSeatHandler> DndTarget<'a, D> {
    /// Returns the contained `Pointer`-value, consuming `self``.
    ///
    /// ## Panics
    ///
    /// Panics if the self value equals `Touch` or `TabletTool`.
    pub fn unwrap_pointer(self) -> &'a D::PointerFocus {
        match self {
            DndTarget::Pointer(p) => p,
            DndTarget::Touch(_) => panic!("unwrap_pointer on touch-based dnd grab target"),
            DndTarget::TabletTool(_) => panic!("unwrap_pointer on tablet-tool-based dnd grab target"),
        }
    }

    /// Returns the contained `Touch`-value, consuming `self``.
    ///
    /// ## Panics
    ///
    /// Panics if the self value equals `Pointer` or `TabletTool`.
    pub fn unwrap_touch(self) -> &'a D::TouchFocus {
        match self {
            DndTarget::Pointer(_) => panic!("unwrap_pointer on pointer-based dnd grab target"),
            DndTarget::Touch(t) => t,
            DndTarget::TabletTool(_) => panic!("unwrap_touch on tablet-tool-based dnd grab target"),
        }
    }

    /// Returns the contained `TabletTool`-value, consuming `self``.
    ///
    /// ## Panics
    ///
    /// Panics if the self value equals `Pointer` or `Touch`.
    pub fn unwrap_tablet_tool(self) -> &'a D::ToolFocus {
        match self {
            DndTarget::Pointer(_) => panic!("unwrap_tablet_tool on pointer-based dnd grab target"),
            DndTarget::Touch(_) => panic!("unwrap_tablet_tool on touch-based dnd grab target"),
            DndTarget::TabletTool(t) => t,
        }
    }
}

impl<'a, F, D> DndTarget<'a, D>
where
    D: SeatHandler<PointerFocus = F, TouchFocus = F> + TabletSeatHandler<ToolFocus = F>,
{
    /// Returns the contained value consuming `self`.
    pub fn into_inner(self) -> &'a F {
        match self {
            DndTarget::Pointer(p) => p,
            DndTarget::Touch(t) => t,
            DndTarget::TabletTool(t) => t,
        }
    }
}

/// Events that are generated during drag'n'drop
pub trait DndGrabHandler: TabletSeatHandler {
    /// The drag'n'drop action was finished by the user releasing the pointer button / touch inputs or
    /// lifting the tip of the tablet tool.
    ///
    /// At this point, any icon should be removed.
    ///
    /// * `target` - The target that the contents were dropped on.
    /// * `validated` - Whether the drop offer was negotiated and accepted.
    /// * `seat` - The seat on which the DnD action was finished.
    /// * `location` - The location the drop was finished at
    fn dropped(
        &mut self,
        target: Option<DndTarget<'_, Self>>,
        validated: bool,
        seat: Seat<Self>,
        location: Point<f64, Logical>,
    ) {
        let _ = (target, validated, seat, location);
    }

    /// The grab was cancelled by removing the grab by some means other than releasing the mouse
    /// button, touch up or the tip of the tablet tool going up.
    fn cancelled(&mut self, seat: Seat<Self>, location: Point<f64, Logical>) {
        let _ = (seat, location);
    }
}

impl<D, S, F> DnDGrab<D, S, F>
where
    D: DndGrabHandler,
    D: SeatHandler,
    D: 'static,
    S: Source,
    F: DndFocus<D> + 'static,
{
    fn update_focus(
        &mut self,
        data: &mut D,
        focus: Option<(F, Point<f64, Logical>)>,
        location: Point<f64, Logical>,
        serial: Serial,
        time: InputTime,
    ) {
        if self
            .current_focus
            .as_ref()
            .is_some_and(|current| focus.as_ref().is_none_or(|(f, _)| f != current))
        {
            // focus changed, we need to make a leave if appropriate
            self.leave(data);
        }

        if let Some((focus, surface_location)) = focus {
            // early return if the surface is no longer valid
            if !focus.alive() {
                return;
            }

            let (x, y) = (location - surface_location).into();
            if self.current_focus.is_none() {
                if self
                    .data_source
                    .metadata()
                    .is_some_and(|metadata| metadata.mime_types.is_empty())
                {
                    // delay until they have materialized
                    return;
                }

                // We entered a new surface, send the data offer if appropriate
                self.offer_data = focus.enter(
                    data,
                    #[cfg(feature = "wayland_frontend")]
                    &self.dh,
                    self.data_source.clone(),
                    &self.seat,
                    Point::new(x, y),
                    &serial,
                );
                self.current_focus = Some(focus);
            } else {
                // make a move
                focus.motion(data, self.offer_data.as_mut(), &self.seat, Point::new(x, y), time);
            }
        }
    }

    fn cancel(&mut self, data: &mut D) {
        if let Some(ref offer_data) = self.offer_data {
            offer_data.disable();
        }

        self.data_source.cancel();

        DndGrabHandler::cancelled(data, self.seat.clone(), self.last_position);

        if let Some(ref focus) = self.current_focus {
            focus.leave(data, self.offer_data.as_mut(), &self.seat);
        }
    }

    /// The target is told that the drag left, and its offer is disabled
    fn leave(&mut self, data: &mut D) {
        if let Some(focus) = self.current_focus.take() {
            // only leave if there is a data source or we are on the original client
            focus.leave(data, self.offer_data.as_mut(), &self.seat);

            // disable the offers
            if let Some(offer_data) = self.offer_data.take() {
                offer_data.disable();
            }
        }
    }

    fn drop<'a>(&'a mut self, data: &mut D, into_target: impl Fn(&'a F) -> DndTarget<'a, D>) {
        // a target that went away since the last motion can neither take the drop nor finish it, even if it had
        // accepted the offer: the same as letting go over nothing
        if self.current_focus.as_ref().is_some_and(|focus| !focus.alive()) {
            self.leave(data);
        }

        // the user dropped, proceed to the drop
        let validated = self.offer_data.as_ref().is_some_and(|data| data.validated());
        if let Some(ref focus) = self.current_focus {
            focus.drop(data, self.offer_data.as_mut(), &self.seat);
        }

        if let Some(ref offer_data) = self.offer_data {
            if validated {
                offer_data.drop();
            } else {
                offer_data.disable();
            }
        }

        if !validated {
            self.data_source.cancel();
        } else {
            self.data_source.drop_performed();
        }

        DndGrabHandler::dropped(
            data,
            self.current_focus.as_ref().map(into_target),
            validated,
            self.seat.clone(),
            self.last_position,
        );
        // in all cases abandon the drop
        // no more buttons are pressed, release the grab
        if let Some(ref focus) = self.current_focus {
            focus.leave(data, self.offer_data.as_mut(), &self.seat);
        }
    }
}

impl<D, S> PointerGrab<D> for DnDGrab<D, S, D::PointerFocus>
where
    D: DndGrabHandler,
    D: SeatHandler,
    <D as SeatHandler>::PointerFocus: DndFocus<D> + 'static,
    D: 'static,
    S: Source,
{
    fn motion(
        &mut self,
        data: &mut D,
        handle: &mut PointerInnerHandle<'_, D>,
        focus: Option<(<D as SeatHandler>::PointerFocus, Point<f64, Logical>)>,
        event: &PointerMotionEvent,
    ) {
        handle.motion(data, self.ptr_focus(), event);

        self.last_position = event.location;

        self.update_focus(data, focus, event.location, event.serial, event.time);
    }

    fn relative_motion(
        &mut self,
        data: &mut D,
        handle: &mut PointerInnerHandle<'_, D>,
        _focus: Option<(<D as SeatHandler>::PointerFocus, Point<f64, Logical>)>,
        event: &RelativeMotionEvent,
    ) {
        handle.relative_motion(data, self.ptr_focus(), event);
    }

    fn button(&mut self, data: &mut D, handle: &mut PointerInnerHandle<'_, D>, event: &ButtonEvent) {
        handle.button(data, event);

        if handle.current_pressed().is_empty() {
            // the user dropped, proceed to the drop
            self.should_drop = true;
            handle.unset_grab(self, data, event.serial, event.time, true);
        }
    }

    fn axis(&mut self, data: &mut D, handle: &mut PointerInnerHandle<'_, D>, details: AxisFrame) {
        // we just forward the axis events as is
        handle.axis(data, details);
    }

    fn frame(&mut self, data: &mut D, handle: &mut PointerInnerHandle<'_, D>) {
        handle.frame(data);
    }

    fn gesture_swipe_begin(
        &mut self,
        data: &mut D,
        handle: &mut PointerInnerHandle<'_, D>,
        event: &GestureSwipeBeginEvent,
    ) {
        handle.gesture_swipe_begin(data, event);
    }

    fn gesture_swipe_update(
        &mut self,
        data: &mut D,
        handle: &mut PointerInnerHandle<'_, D>,
        event: &GestureSwipeUpdateEvent,
    ) {
        handle.gesture_swipe_update(data, event);
    }

    fn gesture_swipe_end(
        &mut self,
        data: &mut D,
        handle: &mut PointerInnerHandle<'_, D>,
        event: &GestureSwipeEndEvent,
    ) {
        handle.gesture_swipe_end(data, event);
    }

    fn gesture_pinch_begin(
        &mut self,
        data: &mut D,
        handle: &mut PointerInnerHandle<'_, D>,
        event: &GesturePinchBeginEvent,
    ) {
        handle.gesture_pinch_begin(data, event);
    }

    fn gesture_pinch_update(
        &mut self,
        data: &mut D,
        handle: &mut PointerInnerHandle<'_, D>,
        event: &GesturePinchUpdateEvent,
    ) {
        handle.gesture_pinch_update(data, event);
    }

    fn gesture_pinch_end(
        &mut self,
        data: &mut D,
        handle: &mut PointerInnerHandle<'_, D>,
        event: &GesturePinchEndEvent,
    ) {
        handle.gesture_pinch_end(data, event);
    }

    fn gesture_hold_begin(
        &mut self,
        data: &mut D,
        handle: &mut PointerInnerHandle<'_, D>,
        event: &GestureHoldBeginEvent,
    ) {
        handle.gesture_hold_begin(data, event);
    }

    fn gesture_hold_end(
        &mut self,
        data: &mut D,
        handle: &mut PointerInnerHandle<'_, D>,
        event: &GestureHoldEndEvent,
    ) {
        handle.gesture_hold_end(data, event);
    }

    fn start_data(&self) -> &PointerGrabStartData<D> {
        self.pointer_start_data.as_ref().unwrap()
    }

    fn unset(&mut self, data: &mut D) {
        if self.should_drop {
            self.drop(data, DndTarget::Pointer);
        } else {
            self.cancel(data);
        }
    }
}

impl<D, S> TouchGrab<D> for DnDGrab<D, S, D::TouchFocus>
where
    D: DndGrabHandler,
    D: SeatHandler,
    <D as SeatHandler>::TouchFocus: DndFocus<D> + 'static,
    D: 'static,
    S: Source,
{
    fn down(
        &mut self,
        _data: &mut D,
        _handle: &mut TouchInnerHandle<'_, D>,
        _focus: Option<(<D as SeatHandler>::TouchFocus, Point<f64, Logical>)>,
        _event: &DownEvent,
    ) {
        // Ignore
    }

    fn up(&mut self, data: &mut D, handle: &mut TouchInnerHandle<'_, D>, event: &UpEvent) {
        if event.slot != self.start_data().slot {
            return;
        }

        // An X11 client's drag (see `touch_focus`) ends with the lift reaching Xwayland, as a pointer
        // drag's button release does (see `PointerGrab::button`): the client drops only once Xwayland
        // ends its touch, which stays down otherwise.
        if self.touch_focus().is_some() {
            handle.up(data, event);
        }

        // the user dropped, proceed to the drop
        self.should_drop = true;
        handle.unset_grab(self, data);
    }

    fn motion(
        &mut self,
        data: &mut D,
        handle: &mut TouchInnerHandle<'_, D>,
        focus: Option<(<D as SeatHandler>::TouchFocus, Point<f64, Logical>)>,
        event: &TouchMotionEvent,
    ) {
        if event.slot != self.start_data().slot {
            return;
        }

        handle.motion(data, self.touch_focus(), event);

        self.last_position = event.location;

        self.update_focus(
            data,
            focus,
            event.location,
            SERIAL_COUNTER.next_serial(),
            event.time,
        );
    }

    fn frame(&mut self, data: &mut D, handle: &mut TouchInnerHandle<'_, D>) {
        handle.frame(data);
    }

    fn cancel(&mut self, data: &mut D, handle: &mut TouchInnerHandle<'_, D>) {
        // the touch points are cancelled for the clients that have them, the dragging one too: an X11 client's drag
        // (see `touch_focus`) otherwise keeps its touch down in Xwayland, as it would without the lift in `up`
        handle.cancel(data);
        handle.unset_grab(self, data);
    }

    fn shape(
        &mut self,
        _data: &mut D,
        _handle: &mut TouchInnerHandle<'_, D>,
        _event: &crate::input::touch::ShapeEvent,
    ) {
    }

    fn orientation(
        &mut self,
        _data: &mut D,
        _handle: &mut TouchInnerHandle<'_, D>,
        _event: &crate::input::touch::OrientationEvent,
    ) {
    }

    fn start_data(&self) -> &TouchGrabStartData<D> {
        self.touch_start_data.as_ref().unwrap()
    }

    fn unset(&mut self, data: &mut D) {
        if self.should_drop {
            self.drop(data, DndTarget::Touch);
        } else {
            self.cancel(data);
        }
    }
}

impl<D, S> TabletToolGrab<D> for DnDGrab<D, S, D::ToolFocus>
where
    D: DndGrabHandler,
    <D as TabletSeatHandler>::ToolFocus: DndFocus<D> + 'static,
    D: 'static,
    S: Source,
{
    fn start_data(&self) -> &TabletToolGrabStartData<D> {
        self.tablet_tool_start_data.as_ref().unwrap()
    }

    fn proximity_in(
        &mut self,
        data: &mut D,
        handle: &mut TabletToolInnerHandle<'_, D>,
        _focus: Option<(<D as TabletSeatHandler>::ToolFocus, Point<f64, Logical>)>,
        event: &ProximityInEvent,
    ) {
        handle.proximity_in(data, self.tool_focus(), event);
    }

    fn proximity_out(
        &mut self,
        data: &mut D,
        handle: &mut TabletToolInnerHandle<'_, D>,
        event: &ProximityOutEvent,
    ) {
        // the tool is gone without its tip going up first, nothing was let go over the target
        handle.proximity_out(data, event);
        handle.unset_grab(self, data, event.serial, event.time, false);
    }

    fn motion(
        &mut self,
        data: &mut D,
        handle: &mut TabletToolInnerHandle<'_, D>,
        focus: Option<(<D as TabletSeatHandler>::ToolFocus, Point<f64, Logical>)>,
        event: &ToolMotionEvent,
    ) {
        handle.motion(data, self.tool_focus(), event);

        self.last_position = event.location;

        self.update_focus(data, focus, event.location, event.serial, event.time);
    }

    fn down(&mut self, data: &mut D, handle: &mut TabletToolInnerHandle<'_, D>, event: &ToolDownEvent) {
        handle.down(data, event);
    }

    fn up(&mut self, data: &mut D, handle: &mut TabletToolInnerHandle<'_, D>, event: &ToolUpEvent) {
        handle.up(data, event);

        // the user dropped, proceed to the drop
        self.should_drop = true;
        handle.unset_grab(self, data, event.serial, event.time, true);
    }

    fn button(&mut self, data: &mut D, handle: &mut TabletToolInnerHandle<'_, D>, event: &ToolButtonEvent) {
        handle.button(data, event);
    }

    fn axis(&mut self, data: &mut D, handle: &mut TabletToolInnerHandle<'_, D>, frame: ToolAxisFrame) {
        handle.axis(data, frame);
    }

    fn frame(&mut self, data: &mut D, handle: &mut TabletToolInnerHandle<'_, D>, time: InputTime) {
        handle.frame(data, time);
    }

    fn unset(&mut self, data: &mut D) {
        if self.should_drop {
            self.drop(data, DndTarget::TabletTool);
        } else {
            self.cancel(data);
        }
    }
}

#[cfg(not(feature = "xwayland"))]
impl<D, S> DnDGrab<D, S, D::PointerFocus>
where
    D: DndGrabHandler,
    D: SeatHandler,
    <D as SeatHandler>::PointerFocus: DndFocus<D> + 'static,
    D: 'static,
    S: Source,
{
    fn ptr_focus(&self) -> Option<(<D as SeatHandler>::PointerFocus, Point<f64, Logical>)> {
        None
    }
}

#[cfg(not(feature = "xwayland"))]
impl<D, S> DnDGrab<D, S, D::TouchFocus>
where
    D: DndGrabHandler,
    D: SeatHandler,
    <D as SeatHandler>::TouchFocus: DndFocus<D> + 'static,
    D: 'static,
    S: Source,
{
    fn touch_focus(&self) -> Option<(<D as SeatHandler>::TouchFocus, Point<f64, Logical>)> {
        None
    }
}

#[cfg(not(feature = "xwayland"))]
impl<D, S> DnDGrab<D, S, D::ToolFocus>
where
    D: DndGrabHandler,
    <D as TabletSeatHandler>::ToolFocus: DndFocus<D> + 'static,
    D: 'static,
    S: Source,
{
    fn tool_focus(&self) -> Option<(<D as TabletSeatHandler>::ToolFocus, Point<f64, Logical>)> {
        None
    }
}

#[cfg(feature = "xwayland")]
impl<D, S> DnDGrab<D, S, D::PointerFocus>
where
    D: DndGrabHandler,
    D: SeatHandler,
    <D as SeatHandler>::PointerFocus: DndFocus<D> + 'static,
    D: 'static,
    S: Source,
{
    fn ptr_focus(&self) -> Option<(<D as SeatHandler>::PointerFocus, Point<f64, Logical>)> {
        // While the grab is active, we don't want any focus except for xwayland
        self.pointer_start_data
            .as_ref()?
            .focus
            .clone()
            .filter(|(focus, _)| {
                focus.wl_surface().is_some_and(|s| {
                    s.client()
                        .is_some_and(|c| c.get_data::<XWaylandClientData>().is_some())
                })
            })
    }
}

#[cfg(feature = "xwayland")]
impl<D, S> DnDGrab<D, S, D::TouchFocus>
where
    D: DndGrabHandler,
    D: SeatHandler,
    <D as SeatHandler>::TouchFocus: DndFocus<D> + 'static,
    D: 'static,
    S: Source,
{
    fn touch_focus(&self) -> Option<(<D as SeatHandler>::TouchFocus, Point<f64, Logical>)> {
        // While the grab is active, we don't want any focus except for xwayland
        self.touch_start_data
            .as_ref()?
            .focus
            .clone()
            .filter(|(focus, _)| {
                focus.wl_surface().is_some_and(|s| {
                    s.client()
                        .is_some_and(|c| c.get_data::<XWaylandClientData>().is_some())
                })
            })
    }
}

#[cfg(feature = "xwayland")]
impl<D, S> DnDGrab<D, S, D::ToolFocus>
where
    D: DndGrabHandler,
    <D as TabletSeatHandler>::ToolFocus: DndFocus<D> + 'static,
    D: 'static,
    S: Source,
{
    fn tool_focus(&self) -> Option<(<D as TabletSeatHandler>::ToolFocus, Point<f64, Logical>)> {
        // While the grab is active, we don't want any focus except for xwayland
        self.tablet_tool_start_data
            .as_ref()?
            .focus
            .clone()
            .filter(|(focus, _)| {
                focus.wl_surface().is_some_and(|s| {
                    s.client()
                        .is_some_and(|c| c.get_data::<XWaylandClientData>().is_some())
                })
            })
    }
}

#[cfg(all(test, feature = "wayland_frontend"))]
mod tests {
    use std::{
        any::Any,
        borrow::Cow,
        os::fd::OwnedFd,
        sync::{
            Mutex,
            atomic::{AtomicBool, Ordering},
        },
    };

    use smallvec::smallvec;
    use wayland_server::{Client, Display, backend::ObjectId, protocol::wl_surface::WlSurface};

    use super::*;
    use crate::{
        backend::input::{
            ButtonState, TabletToolCapabilities, TabletToolDescriptor, TabletToolType, TouchSlot,
        },
        input::{
            SeatState,
            dnd::{DndAction, SourceMetadata},
            pointer::Focus,
            tablet::{
                Tablet, TabletDescriptor,
                tool::{TabletToolHandle, TabletToolTarget},
            },
        },
        utils::IsAlive,
        wayland::{
            compositor::{CompositorClientState, CompositorHandler, CompositorState},
            pointer_constraints::PointerConstraintsHandler,
            seat::WaylandFocus,
        },
    };

    struct TestState {
        seat_state: SeatState<Self>,
        /// What the surfaces, the source and the compositor heard, in order
        heard: Vec<String>,
        source: Arc<Mutex<Vec<&'static str>>>,
    }

    impl CompositorHandler for TestState {
        fn compositor_state(&mut self) -> &mut CompositorState {
            unreachable!()
        }
        fn client_compositor_state<'a>(&self, _: &'a Client) -> &'a CompositorClientState {
            unreachable!()
        }
        fn commit(&mut self, _: &WlSurface) {}
    }
    impl PointerConstraintsHandler for TestState {}
    impl SeatHandler for TestState {
        type KeyboardFocus = WlSurface;
        type PointerFocus = WlSurface;
        type TouchFocus = WlSurface;
        fn seat_state(&mut self) -> &mut SeatState<Self> {
            &mut self.seat_state
        }
    }
    impl TabletSeatHandler for TestState {
        type ToolFocus = TestTarget;
    }
    impl DndGrabHandler for TestState {
        fn dropped(
            &mut self,
            target: Option<DndTarget<'_, Self>>,
            validated: bool,
            _: Seat<Self>,
            location: Point<f64, Logical>,
        ) {
            let target = target.map(|target| target.unwrap_tablet_tool().name);
            self.heard.push(format!(
                "dropped {target:?} {validated} {},{}",
                location.x, location.y
            ));
        }
        fn cancelled(&mut self, _: Seat<Self>, location: Point<f64, Logical>) {
            self.heard
                .push(format!("cancelled {},{}", location.x, location.y));
        }
    }

    #[derive(Debug, Clone)]
    struct TestTarget {
        name: &'static str,
        alive: Arc<AtomicBool>,
    }

    impl TestTarget {
        fn new(name: &'static str) -> Self {
            Self {
                name,
                alive: Arc::new(AtomicBool::new(true)),
            }
        }

        fn hears(&self, data: &mut TestState, what: impl fmt::Display) {
            data.heard.push(format!("{} {what}", self.name));
        }
    }

    impl PartialEq for TestTarget {
        fn eq(&self, other: &Self) -> bool {
            self.name == other.name
        }
    }
    impl IsAlive for TestTarget {
        fn alive(&self) -> bool {
            self.alive.load(Ordering::Relaxed)
        }
    }
    impl WaylandFocus for TestTarget {
        fn wl_surface(&self) -> Option<Cow<'_, WlSurface>> {
            None
        }
        fn same_client_as(&self, _: &ObjectId) -> bool {
            false
        }
    }

    impl TabletToolTarget<TestState> for TestTarget {
        fn proximity_in(
            &self,
            _: &Seat<TestState>,
            data: &mut TestState,
            _: &TabletToolDescriptor,
            _: &Tablet,
            _: Serial,
        ) {
            self.hears(data, "in");
        }
        fn proximity_out(&self, _: &Seat<TestState>, data: &mut TestState, _: &TabletToolDescriptor) {
            self.hears(data, "out");
        }
        fn down(
            &self,
            _: &Seat<TestState>,
            data: &mut TestState,
            _: &TabletToolDescriptor,
            _: &ToolDownEvent,
        ) {
            self.hears(data, "down");
        }
        fn up(&self, _: &Seat<TestState>, data: &mut TestState, _: &TabletToolDescriptor, _: &ToolUpEvent) {
            self.hears(data, "up");
        }
        fn motion(
            &self,
            _: &Seat<TestState>,
            _: &mut TestState,
            _: &TabletToolDescriptor,
            _: &ToolMotionEvent,
        ) {
        }
        fn axis(&self, _: &Seat<TestState>, _: &mut TestState, _: &TabletToolDescriptor, _: ToolAxisFrame) {}
        fn button(
            &self,
            _: &Seat<TestState>,
            _: &mut TestState,
            _: &TabletToolDescriptor,
            _: &ToolButtonEvent,
        ) {
        }
        fn frame(&self, _: &Seat<TestState>, _: &mut TestState, _: &TabletToolDescriptor, _: InputTime) {}
    }

    impl DndFocus<TestState> for TestTarget {
        type OfferData<S>
            = TestOffer
        where
            S: Source;

        fn enter<S: Source>(
            &self,
            data: &mut TestState,
            _: &DisplayHandle,
            _: Arc<S>,
            _: &Seat<TestState>,
            location: Point<f64, Logical>,
            _: &Serial,
        ) -> Option<TestOffer> {
            self.hears(data, format_args!("drag enters {},{}", location.x, location.y));
            Some(TestOffer)
        }
        fn motion<S: Source>(
            &self,
            data: &mut TestState,
            _: Option<&mut TestOffer>,
            _: &Seat<TestState>,
            location: Point<f64, Logical>,
            _: InputTime,
        ) {
            self.hears(data, format_args!("drag moves {},{}", location.x, location.y));
        }
        fn leave<S: Source>(&self, data: &mut TestState, _: Option<&mut TestOffer>, _: &Seat<TestState>) {
            self.hears(data, "drag leaves");
        }
        fn drop<S: Source>(&self, data: &mut TestState, _: Option<&mut TestOffer>, _: &Seat<TestState>) {
            self.hears(data, "drag drops");
        }
    }

    /// An offer its target always takes
    struct TestOffer;
    impl OfferData for TestOffer {
        fn disable(&self) {}
        fn drop(&self) {}
        fn validated(&self) -> bool {
            true
        }
    }

    struct TestSource(Arc<Mutex<Vec<&'static str>>>);
    impl IsAlive for TestSource {
        fn alive(&self) -> bool {
            true
        }
    }
    impl Source for TestSource {
        fn is_client_local(&self, _: &dyn Any) -> bool {
            false
        }
        fn metadata(&self) -> Option<SourceMetadata> {
            Some(SourceMetadata {
                mime_types: vec!["text/plain".into()],
                dnd_actions: smallvec![DndAction::Copy],
            })
        }
        fn choose_action(&self, _: DndAction) {}
        fn send(&self, _: &str, _: OwnedFd) {}
        fn drop_performed(&self) {
            self.0.lock().unwrap().push("dropped");
        }
        fn cancel(&self) {
            self.0.lock().unwrap().push("cancelled");
        }
        fn finished(&self) {}
    }

    fn time() -> InputTime {
        InputTime::from_millis(0)
    }

    /// A tool near its tablet over the first of two surfaces beside each other, each 100 wide
    struct Test {
        state: TestState,
        seat: Seat<TestState>,
        tool: TabletToolHandle<TestState>,
        first: TestTarget,
        second: TestTarget,
        dh: DisplayHandle,
        _display: Display<TestState>,
    }

    impl Test {
        fn new() -> Self {
            let display = Display::<TestState>::new().unwrap();
            let mut state = TestState {
                seat_state: SeatState::new(),
                heard: Vec::new(),
                source: Arc::default(),
            };
            let seat = state.seat_state.new_seat("test");
            let tablet = seat.tablet_seat().add_tablet(&TabletDescriptor {
                name: "tablet".into(),
                usb_id: None,
                syspath: None,
            });
            let tool = seat.tablet_seat().add_tool(&TabletToolDescriptor {
                tool_type: TabletToolType::Pen,
                hardware_serial: 1,
                hardware_id_wacom: 1,
                capabilities: TabletToolCapabilities::empty(),
            });
            let mut test = Self {
                state,
                seat,
                tool,
                first: TestTarget::new("first"),
                second: TestTarget::new("second"),
                dh: display.handle(),
                _display: display,
            };
            let focus = test.under(10.);
            test.tool.proximity_in(
                &mut test.state,
                focus,
                tablet,
                &ProximityInEvent {
                    location: (10., 5.).into(),
                    axis: None,
                    serial: SERIAL_COUNTER.next_serial(),
                    time: time(),
                },
            );
            test
        }

        fn under(&self, x: f64) -> Option<(TestTarget, Point<f64, Logical>)> {
            match x {
                0.0..100.0 => Some((self.first.clone(), (0., 0.).into())),
                100.0..200.0 => Some((self.second.clone(), (100., 0.).into())),
                _ => None,
            }
        }

        fn down(&mut self) -> Serial {
            let serial = SERIAL_COUNTER.next_serial();
            self.tool
                .down(&mut self.state, &ToolDownEvent { serial, time: time() });
            serial
        }

        fn motion(&mut self, x: f64) {
            let focus = self.under(x);
            self.tool.motion(
                &mut self.state,
                focus,
                &ToolMotionEvent {
                    location: (x, 5.).into(),
                    serial: SERIAL_COUNTER.next_serial(),
                    time: time(),
                },
            );
        }

        fn up(&mut self) {
            let serial = SERIAL_COUNTER.next_serial();
            self.tool
                .up(&mut self.state, &ToolUpEvent { serial, time: time() });
        }

        /// The tip down on the first surface, whose client answers it with a drag
        fn drag(&mut self) {
            let serial = self.down();
            let start_data = self.tool.grab_start_data().unwrap();
            let source = TestSource(self.state.source.clone());
            let grab = DnDGrab::new_tablet_tool(&self.dh, start_data, source, self.seat.clone());
            self.tool
                .set_grab(&mut self.state, grab, time(), serial, Focus::Keep);
            self.motion(20.);
            self.state.heard.clear();
        }

        /// What was heard since the last call, and what the source was told
        #[track_caller]
        fn assert_heard(&mut self, heard: &[&str], source: &[&str]) {
            assert_eq!(std::mem::take(&mut self.state.heard), heard);
            assert_eq!(*self.state.source.lock().unwrap(), source);
        }
    }

    #[test]
    fn a_grab_is_found_by_its_serial_on_the_device_that_has_it() {
        let mut test = Test::new();
        let pointer = test.seat.add_pointer();
        let touch = test.seat.add_touch();
        let [button, finger] = [(); 2].map(|()| SERIAL_COUNTER.next_serial());
        pointer.button(
            &mut test.state,
            &ButtonEvent {
                serial: button,
                time: time(),
                button: 0x110,
                state: ButtonState::Pressed,
            },
        );
        touch.down(
            &mut test.state,
            None,
            &DownEvent {
                slot: TouchSlot::from(None),
                location: (0., 0.).into(),
                serial: finger,
                time: time(),
            },
        );
        let tip = test.down();

        let of = |serial| GrabType::from_serial(&test.seat, serial);
        assert_eq!(of(button), Some(GrabType::Pointer));
        assert_eq!(of(finger), Some(GrabType::Touch));
        assert_eq!(of(tip), Some(GrabType::TabletTool));
        assert_eq!(of(SERIAL_COUNTER.next_serial()), None);

        test.up();
        assert_eq!(GrabType::from_serial(&test.seat, tip), None);
    }

    #[test]
    fn a_tools_drag_drops_where_the_tip_lifts() {
        let mut test = Test::new();
        test.drag();
        test.motion(30.);
        test.assert_heard(&["first drag moves 30,5"], &[]);
        test.motion(110.);
        test.motion(120.);
        test.assert_heard(
            &[
                "first drag leaves",
                "second drag enters 10,5",
                "second drag moves 20,5",
            ],
            &[],
        );
        test.up();
        // the tool itself comes back to the surface under it once the drag is over
        test.assert_heard(
            &[
                "second drag drops",
                "dropped Some(\"second\") true 120,5",
                "second drag leaves",
                "second in",
            ],
            &["dropped"],
        );
        assert!(!test.tool.is_grabbed());
    }

    #[test]
    fn a_tools_drag_let_go_over_nothing_is_cancelled_for_its_source() {
        let mut test = Test::new();
        test.drag();
        test.motion(250.);
        test.up();
        test.assert_heard(&["first drag leaves", "dropped None false 250,5"], &["cancelled"]);
    }

    #[test]
    fn a_tools_drag_let_go_where_its_target_was_is_cancelled_for_its_source() {
        let mut test = Test::new();
        test.drag();
        test.motion(110.);
        test.assert_heard(&["first drag leaves", "second drag enters 10,5"], &[]);
        // the target had taken the offer, and goes away under the tool at rest
        test.second.alive.store(false, Ordering::Relaxed);
        test.up();
        // the tool itself comes back to where it was
        test.assert_heard(
            &["second drag leaves", "dropped None false 110,5", "second in"],
            &["cancelled"],
        );
        assert!(!test.tool.is_grabbed());
    }

    #[test]
    fn a_tools_drag_ends_without_a_drop_when_the_tool_leaves() {
        let mut test = Test::new();
        test.drag();
        test.motion(110.);
        test.assert_heard(&["first drag leaves", "second drag enters 10,5"], &[]);
        test.tool.proximity_out(
            &mut test.state,
            &ProximityOutEvent {
                serial: SERIAL_COUNTER.next_serial(),
                time: time(),
            },
        );
        test.assert_heard(&["cancelled 110,5", "second drag leaves"], &["cancelled"]);
        assert!(!test.tool.is_grabbed());
    }

    #[test]
    fn a_tools_drag_ends_when_the_surface_it_came_from_is_gone() {
        let mut test = Test::new();
        test.drag();
        test.first.alive.store(false, Ordering::Relaxed);
        test.motion(110.);
        // (its tip is still down as it comes to the other surface)
        test.assert_heard(
            &["cancelled 20,5", "first drag leaves", "second in", "second down"],
            &["cancelled"],
        );
        assert!(!test.tool.is_grabbed());
    }
}
