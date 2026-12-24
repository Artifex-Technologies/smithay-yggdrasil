//! RandR modes Xwayland emulates
//!
//! When a client picks another mode for a monitor, Xwayland leaves the monitor as it is and emulates the
//! mode for this client only: a window of it, that sits at the corner of the monitor and has exactly the
//! size of the mode, is scaled to the whole monitor. Xwayland lists the modes in the property
//! `_XWAYLAND_RANDR_EMU_MONITOR_RECTS` of the client's windows, and it is up to the window manager to give
//! a fullscreen window the size of the mode.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use x11rb::{
    connection::{Connection as _, SequenceNumber},
    cookie::Cookie,
    errors::ConnectionError,
    protocol::{
        randr::{ConnectionExt as _, Crtc, Rotation},
        xproto::{Atom, AtomEnum, ConnectionExt as _, GetPropertyReply, Window},
    },
    rust_connection::RustConnection,
};

use crate::utils::{Client, Logical, Point, Rectangle, Size};

/// Number of modes Xwayland emulates for one client at most (`XWL_CLIENT_MAX_EMULATED_MODES`)
const MAX_EMULATED_MODES: u32 = 16;

/// Largest width and height of an X11 window
const MAX_WINDOW_SIZE: u32 = i16::MAX as u32;

/// Most pixels of an X11 window. Xwayland keeps them in a buffer of up to `i32::MAX` bytes, four for a pixel,
/// and fails to configure a larger window.
const MAX_WINDOW_PIXELS: u32 = i32::MAX as u32 / 4;

/// The modes Xwayland emulates for a client
#[derive(Debug, Default, Clone, PartialEq)]
pub(super) struct EmulatedModes(Vec<EmulatedMode>);

#[derive(Debug, Clone, Copy, PartialEq)]
struct EmulatedMode {
    monitor: Monitor,
    // Turned like the monitor
    size: Size<i32, Client>,
}

/// A monitor of the X11 screen
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Monitor {
    crtc: Crtc,
    loc: Point<i32, Client>,
    // By 90 or 270 degrees
    turned: bool,
}

impl EmulatedModes {
    /// Requests the modes listed in `property` of a `window` of the client, for [`EmulatedModes::reply`].
    pub(super) fn request(
        conn: &RustConnection,
        window: Window,
        property: Atom,
    ) -> Result<SequenceNumber, ConnectionError> {
        let cookie = conn.get_property(
            false,
            window,
            property,
            AtomEnum::CARDINAL,
            0,
            4 * MAX_EMULATED_MODES,
        )?;
        let sequence = cookie.sequence_number();
        // Dropping the cookie would discard the reply
        std::mem::forget(cookie);
        Ok(sequence)
    }

    /// Returns the modes of the reply to a request, and waits for it, if it did not arrive yet.
    pub(super) fn reply(
        conn: &RustConnection,
        request: SequenceNumber,
        monitors: &Monitors,
    ) -> Result<EmulatedModes, ConnectionError> {
        let reply = match Cookie::<_, GetPropertyReply>::new(conn, request).reply_unchecked() {
            Ok(reply) => reply,
            Err(ConnectionError::ParseError(_)) => None,
            Err(err) => return Err(err),
        };

        let values = reply
            .filter(|reply| reply.bytes_after == 0)
            .and_then(|reply| Some(reply.value32()?.collect::<Vec<_>>()))
            .unwrap_or_default();
        if values.is_empty() {
            return Ok(EmulatedModes::default());
        }
        Ok(EmulatedModes::parse(&values, &monitors.get(conn)?))
    }

    /// Parses position and size of every monitor with an emulated mode, in X11 pixels.
    ///
    /// Clients can set the property on their windows as well, so this ignores what Xwayland would not list.
    fn parse(values: &[u32], monitors: &[Monitor]) -> EmulatedModes {
        let (rects, []) = values.as_chunks::<4>() else {
            return EmulatedModes::default();
        };

        let valid_size = 1..=MAX_WINDOW_SIZE;
        let modes = rects
            .iter()
            .filter(|[_, _, w, h]| {
                valid_size.contains(w) && valid_size.contains(h) && w * h <= MAX_WINDOW_PIXELS
            })
            .filter_map(|&[x, y, w, h]| {
                let loc = Point::from((x as i32, y as i32));
                Some(EmulatedMode {
                    monitor: *monitors.iter().find(|monitor| monitor.loc == loc)?,
                    size: (w as i32, h as i32).into(),
                })
            });
        EmulatedModes(modes.collect())
    }

    /// Follows the monitors after a change of them.
    ///
    /// Xwayland does not: the property lists them as they were, when the client picked a mode.
    pub(super) fn follow_monitors(&mut self, monitors: &[Monitor]) {
        self.0.retain_mut(|mode| {
            let Some(monitor) = monitors.iter().find(|monitor| monitor.crtc == mode.monitor.crtc) else {
                return false;
            };
            if monitor.turned != mode.monitor.turned {
                mode.size = (mode.size.h, mode.size.w).into();
            }
            mode.monitor = *monitor;
            true
        });
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns the size of the mode emulated on the monitor, that a fullscreen window at `rect` covers.
    ///
    /// It may be larger than the window: Xwayland offers such modes on a monitor, that it has scaled, or
    /// that got a smaller mode since. It scales them down.
    pub(super) fn size_for(&self, rect: Rectangle<i32, Client>) -> Option<Size<i32, Client>> {
        self.0
            .iter()
            .find(|mode| mode.monitor.loc == rect.loc)
            .map(|mode| mode.size)
    }
}

/// The monitors of the X11 screen, kept until they change
#[derive(Debug, Default, Clone)]
pub(super) struct Monitors(Arc<Mutex<Option<Vec<Monitor>>>>);

impl Monitors {
    pub(super) fn get(&self, conn: &RustConnection) -> Result<Vec<Monitor>, ConnectionError> {
        let mut monitors = self.0.lock().unwrap();
        if monitors.is_none() {
            *monitors = Some(fetch_monitors(conn)?);
        }
        Ok(monitors.clone().unwrap_or_default())
    }

    /// They changed, so the next [`Monitors::get`] fetches them again.
    pub(super) fn changed(&self) {
        *self.0.lock().unwrap() = None;
    }
}

fn fetch_monitors(conn: &RustConnection) -> Result<Vec<Monitor>, ConnectionError> {
    // Xwayland has one X11 screen
    let Some(resources) = conn
        .randr_get_screen_resources_current(conn.setup().roots[0].root)?
        .reply_unchecked()?
    else {
        return Ok(Vec::new());
    };

    let mut monitors = Vec::new();
    for crtc in resources.crtcs {
        let info = conn
            .randr_get_crtc_info(crtc, resources.config_timestamp)?
            .reply_unchecked()?;
        if let Some(info) = info.filter(|info| info.mode != x11rb::NONE) {
            monitors.push(Monitor {
                crtc,
                loc: (info.x as i32, info.y as i32).into(),
                turned: info.rotation.intersects(Rotation::ROTATE90 | Rotation::ROTATE270),
            });
        }
    }
    Ok(monitors)
}

/// Geometry of an X11 window Xwayland scales
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Scaled {
    /// The one the X11 window has, with the size of the emulated mode
    pub(super) from: Rectangle<i32, Client>,
    /// The one it was configured with, and its surface has
    pub(super) to: Rectangle<i32, Logical>,
}

/// What a frame was configured for
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum FrameConfigure {
    /// Only for Xwayland to look at the window again, the next configure undoes it
    Aside,
    Scaled(Scaled),
    Unscaled,
}

/// Follows the frame of a window through the ConfigureNotify events of it
#[derive(Debug, Default)]
pub(super) struct FrameConfigures {
    // By their sequence number, as events have it. The server did not confirm them yet.
    sent: VecDeque<(u16, FrameConfigure)>,
    scaled: Option<Scaled>,
}

impl FrameConfigures {
    /// Returns whether the frame was last configured for a window that Xwayland scales.
    pub(super) fn is_scaled(&self) -> bool {
        match self.sent.back() {
            Some((_, last)) => *last != FrameConfigure::Unscaled,
            None => self.scaled.is_some(),
        }
    }

    /// Returns whether the server did not confirm a request yet.
    pub(super) fn is_pending(&self) -> bool {
        !self.sent.is_empty()
    }

    /// Remembers a request to configure the frame.
    ///
    /// Not needed for a window, that is not scaled and was not before.
    pub(super) fn sent(&mut self, sequence: u64, configure: FrameConfigure) {
        self.sent.push_back((sequence as u16, configure));
    }

    /// Returns the geometry to report for a ConfigureNotify event with this `geometry`, if any.
    pub(super) fn notified(
        &mut self,
        sequence: u16,
        geometry: Rectangle<i32, Logical>,
    ) -> Option<Rectangle<i32, Logical>> {
        while let Some(&(sent, configure)) = self.sent.front() {
            // Sequence numbers wrap around, see `X11Wm::sequences_to_ignore`
            if sequence.wrapping_sub(sent) > u16::MAX / 2 {
                break;
            }
            self.sent.pop_front();
            match configure {
                FrameConfigure::Aside if sent == sequence => return None,
                FrameConfigure::Aside => {}
                FrameConfigure::Scaled(scaled) => self.scaled = Some(scaled),
                FrameConfigure::Unscaled => self.scaled = None,
            }
        }
        Some(self.scaled.map_or(geometry, |scaled| scaled.to))
    }

    /// Returns how Xwayland scales the window, as far as the server confirmed it.
    pub(super) fn scaled(&self) -> Option<Scaled> {
        self.scaled
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(crtc: Crtc, x: i32, y: i32) -> Monitor {
        Monitor {
            crtc,
            loc: (x, y).into(),
            turned: false,
        }
    }

    fn mode(monitor: Monitor, w: i32, h: i32) -> EmulatedMode {
        EmulatedMode {
            monitor,
            size: (w, h).into(),
        }
    }

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Client> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    #[test]
    fn parse() {
        let monitors = [monitor(1, 0, 0), monitor(2, 2560, -100)];
        assert_eq!(
            EmulatedModes::parse(&[0, 0, 1280, 720, 2560, -100i32 as u32, 800, 600], &monitors).0,
            [mode(monitors[0], 1280, 720), mode(monitors[1], 800, 600)]
        );
    }

    #[test]
    fn parse_not_from_xwayland() {
        let parse = |values: &[u32]| EmulatedModes::parse(values, &[monitor(1, 0, 0)]).0;
        // not a multiple of four values
        assert_eq!(parse(&[0, 0, 1280]), []);
        assert_eq!(parse(&[0, 0, 1280, 720, 0]), []);
        // sizes no window can have
        for size in [0, 32768, 65536, i32::MAX as u32, u32::MAX] {
            assert_eq!(parse(&[0, 0, size, 720]), []);
            assert_eq!(parse(&[0, 0, 1280, size]), []);
        }
        for [w, h] in [[32767, 32767], [32767, 16385], [23171, 23170]] {
            assert_eq!(parse(&[0, 0, w, h]), []);
        }
        for (w, h) in [(32767, 16384), (23170, 23170), (32767, 1)] {
            assert_eq!(parse(&[0, 0, w as u32, h as u32]), [mode(monitor(1, 0, 0), w, h)]);
        }
        // not the corner of a monitor
        assert_eq!(parse(&[10, 0, 1280, 720]), []);
    }

    #[test]
    fn follow_monitors() {
        let mut modes = EmulatedModes(vec![mode(monitor(2, 1920, 0), 1280, 720)]);

        // moved, and another monitor is where it was
        modes.follow_monitors(&[monitor(1, 0, 0), monitor(3, 1920, 0), monitor(2, 2560, 0)]);
        assert_eq!(modes.0, [mode(monitor(2, 2560, 0), 1280, 720)]);

        let turned = Monitor {
            turned: true,
            ..monitor(2, 2560, 0)
        };
        modes.follow_monitors(&[turned]);
        assert_eq!(modes.0, [mode(turned, 720, 1280)]);
        modes.follow_monitors(&[turned]);
        assert_eq!(modes.0, [mode(turned, 720, 1280)]);

        // removed
        modes.follow_monitors(&[monitor(1, 0, 0), monitor(3, 2560, 0)]);
        assert!(modes.is_empty());
    }

    #[test]
    fn size_for() {
        let modes = EmulatedModes(vec![
            mode(monitor(1, 0, 0), 1280, 720),
            mode(monitor(2, 2560, 0), 800, 600),
        ]);
        assert_eq!(modes.size_for(rect(0, 0, 2560, 1440)), Some((1280, 720).into()));
        // larger than the monitor
        assert_eq!(modes.size_for(rect(2560, 0, 640, 480)), Some((800, 600).into()));
        // on a monitor without an emulated mode, and not at the corner of one
        assert_eq!(modes.size_for(rect(4480, 0, 1920, 1080)), None);
        assert_eq!(modes.size_for(rect(0, 30, 2560, 1410)), None);
    }

    #[test]
    fn frame_configures() {
        let geometry = |x, y, w, h| Rectangle::new((x, y).into(), (w, h).into());
        let (screen, window) = (geometry(0, 0, 1280, 800), geometry(200, 100, 640, 400));
        let scaled = |w, h| Scaled {
            from: rect(0, 0, w, h),
            to: screen,
        };

        // also with a sequence number that wraps around in between
        for start in [100, u64::from(u16::MAX) - 21, u64::from(u16::MAX) * 3] {
            let mut frame = FrameConfigures::default();
            let at = |n: u64| (start + n) as u16;

            // not scaled yet
            assert!(!frame.is_scaled() && !frame.is_pending());
            assert_eq!(frame.notified(at(0), window), Some(window));

            // two in a row, before the first event arrived
            frame.sent(start + 10, FrameConfigure::Aside);
            frame.sent(start + 11, FrameConfigure::Scaled(scaled(640, 400)));
            frame.sent(start + 20, FrameConfigure::Aside);
            frame.sent(start + 21, FrameConfigure::Scaled(scaled(800, 600)));
            assert!(frame.is_scaled());
            // of an earlier request
            assert_eq!(frame.notified(at(5), window), Some(window));
            assert_eq!(frame.notified(at(10), geometry(1, 0, 640, 400)), None);
            assert_eq!(frame.scaled(), None);
            assert_eq!(frame.notified(at(11), geometry(0, 0, 640, 400)), Some(screen));
            assert_eq!(frame.scaled(), Some(scaled(640, 400)));
            assert_eq!(frame.notified(at(20), geometry(1, 0, 640, 400)), None);
            assert!(frame.is_pending());
            assert_eq!(frame.notified(at(21), geometry(0, 0, 800, 600)), Some(screen));
            assert!(!frame.is_pending());
            assert_eq!(frame.scaled(), Some(scaled(800, 600)));
            // raised
            assert_eq!(frame.notified(at(25), geometry(0, 0, 800, 600)), Some(screen));
            assert!(frame.is_scaled());

            frame.sent(start + 30, FrameConfigure::Aside);
            frame.sent(start + 31, FrameConfigure::Unscaled);
            assert!(!frame.is_scaled());
            assert_eq!(frame.notified(at(29), geometry(0, 0, 800, 600)), Some(screen));
            assert_eq!(frame.notified(at(30), geometry(201, 0, 800, 600)), None);
            assert_eq!(frame.notified(at(31), window), Some(window));
            assert_eq!(frame.scaled(), None);
            assert!(!frame.is_scaled() && !frame.is_pending());
        }
    }
}
