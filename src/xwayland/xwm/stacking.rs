//! The stacking order of the X server
//!
//! Xwayland gives the pointer and touch to the topmost X11 window of its own stacking order, whichever
//! surface the compositor sent the event to. So that order has to be the one the compositor draws in, and a
//! window the compositor does not show must not get in the way: its frame is given an empty input shape, so
//! that Xwayland passes over it, and is moved below all windows that are shown. The client is not told
//! anything of that. Its window stays mapped and where it is, and Xwayland still updates its surface.

use std::collections::{HashMap, HashSet};

use x11rb::{
    connection::SequenceNumber,
    protocol::{
        Event,
        xproto::{Place, StackMode, Window},
    },
};

/// What is known about the stacking order of the X server
#[derive(Debug, Default)]
pub(crate) struct StackingOrder {
    /// The children of the root window, bottom -> top, as the X server told
    windows: Vec<Window>,
    /// Frames with an empty input shape
    pub(super) passed_over: HashSet<Window>,
    /// What the X server was asked for, but did not tell to have done yet
    pub(super) requested: Option<Request>,
    /// The order the compositor set last. `None` until it does so for the first time.
    pub(super) order: Option<Vec<Window>>,
    /// Whether something changed since that may have the X server's order differ from it
    pub(crate) outdated: bool,
    /// Whether that is a client, that restacked one of its override-redirect windows
    pub(super) restacked_by_client: bool,
}

/// A change of the stacking order, that is on its way to the X server
#[derive(Debug)]
pub(super) struct Request {
    /// An event with this sequence number, or a later one, tells that the X server has done it
    pub(super) sequence: SequenceNumber,
    /// The children of the root window after that, bottom -> top
    pub(super) windows: Vec<Window>,
    /// Those of them that are moved for it
    pub(super) moved: HashSet<Window>,
    /// Frames with an empty input shape after that
    pub(super) passed_over: HashSet<Window>,
}

/// Moves a window directly above or below another one
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Move {
    pub(super) window: Window,
    pub(super) sibling: Window,
    pub(super) mode: StackMode,
}

impl StackingOrder {
    /// The children of the root window, bottom -> top
    pub(super) fn windows(&self) -> &[Window] {
        &self.windows
    }

    /// The place of each of them, counted from the bottom
    pub(super) fn positions(&self) -> HashMap<Window, usize> {
        positions(&self.windows)
    }

    /// Follows a change of the children of the root window.
    pub(super) fn handle_event(&mut self, root: Window, event: &Event) {
        // Clients can send any event
        if event.sent_event() {
            return;
        }
        match event {
            Event::CreateNotify(n) if n.parent == root => {
                self.place(n.window, self.windows.last().copied());
            }
            Event::ReparentNotify(n) if n.event == root && n.parent == root => {
                self.place(n.window, self.windows.last().copied());
            }
            Event::ReparentNotify(n) if n.event == root => self.remove(n.window),
            Event::DestroyNotify(n) if n.event == root => self.remove(n.window),
            Event::ConfigureNotify(n) if n.event == root => {
                let moved = self.place(n.window, Some(n.above_sibling).filter(|w| *w != x11rb::NONE));
                self.restacked_by_client |= moved && n.override_redirect;
            }
            Event::CirculateNotify(n) if n.event == root => {
                let top = self.windows.last().copied().filter(|_| n.place == Place::ON_TOP);
                self.place(n.window, top);
            }
            _ => {}
        }
    }

    /// The X server handled the request with this sequence number.
    pub(super) fn handled(&mut self, seqno: u16) {
        // Sequence numbers wrap around, see `handle_event` of the window manager
        let done = |request: &mut Request| seqno.wrapping_sub(request.sequence as u16) <= u16::MAX / 2;
        if let Some(request) = self.requested.take_if(done) {
            self.passed_over = request.passed_over;
        }
    }

    /// A frame is made with an empty input shape.
    pub(super) fn pass_over(&mut self, frame: Window) {
        self.passed_over.insert(frame);
        if let Some(request) = &mut self.requested {
            request.passed_over.insert(frame);
        }
    }

    /// Whether the X server passes over a frame, or did so before the last request.
    pub(super) fn may_pass_over(&self, frame: Window) -> bool {
        let requested = self.requested.as_ref();
        self.passed_over.contains(&frame) || requested.is_some_and(|r| r.passed_over.contains(&frame))
    }

    /// Whether the X server has one window above another, and does not pass over it, or may have had so at any
    /// time since before the last request.
    pub(super) fn may_be_above(&self, upper: Window, lower: Window) -> bool {
        let above = |windows: &[Window], passed_over: &HashSet<Window>| {
            // (from the top, a window that is not found is above none)
            !passed_over.contains(&upper)
                && windows.iter().rev().find(|w| [upper, lower].contains(w)) == Some(&upper)
        };
        above(&self.windows, &self.passed_over)
            || self.requested.as_ref().is_some_and(|r| {
                // Of two windows that are both moved, any can be above the other in between
                above(&r.windows, &r.passed_over)
                    || r.moved.contains(&upper)
                        && r.moved.contains(&lower)
                        && !(self.passed_over.contains(&upper) && r.passed_over.contains(&upper))
            })
    }

    /// Moves a window directly above another one, or to the bottom. Returns whether it was somewhere else.
    fn place(&mut self, window: Window, above: Option<Window>) -> bool {
        let pos = self.windows.iter().rposition(|w| *w == window);
        let below = |pos: usize| pos.checked_sub(1).map(|pos| self.windows[pos]);
        if pos.is_some_and(|pos| above == Some(window) || above == below(pos)) {
            return false;
        }
        if let Some(pos) = pos {
            self.windows.remove(pos);
        }
        let above = above.and_then(|above| self.windows.iter().rposition(|w| *w == above));
        self.windows.insert(above.map_or(0, |pos| pos + 1), window);
        self.outdated = true;
        true
    }

    fn remove(&mut self, window: Window) {
        if let Some(pos) = self.windows.iter().rposition(|w| *w == window) {
            self.windows.remove(pos);
            self.outdated = true;
        }
    }
}

impl Move {
    /// Returns the windows of an order after this move.
    pub(super) fn apply(&self, windows: &mut Vec<Window>) {
        windows.retain(|w| *w != self.window);
        if let Some(pos) = windows.iter().position(|w| *w == self.sibling) {
            windows.insert(pos + usize::from(self.mode == StackMode::ABOVE), self.window);
        }
    }
}

/// Returns the place of each window in an order.
pub(super) fn positions(windows: &[Window]) -> HashMap<Window, usize> {
    windows.iter().enumerate().map(|(pos, w)| (*w, pos)).collect()
}

/// Returns as few moves as possible, that bring some of the `windows` into an `order`.
///
/// Both are bottom -> top. Those in `keep` are only moved, if they are not in order among themselves.
pub(super) fn moves(windows: &[Window], order: &[Window], keep: &HashSet<Window>) -> Vec<Move> {
    let positions = positions(windows);
    // A window has one position in an order, whatever the caller says
    let mut seen = HashSet::new();
    let order: Vec<(Window, usize)> = order
        .iter()
        .filter(|w| seen.insert(**w))
        .filter_map(|w| Some((*w, *positions.get(w)?)))
        .collect();

    let mut stays = vec![false; order.len()];
    let kept = |(_, (window, _)): &(usize, &(Window, usize))| keep.contains(window);
    longest_increasing(
        order
            .iter()
            .enumerate()
            .filter(kept)
            .map(|(i, (_, pos))| (i, *pos)),
    )
    .into_iter()
    .for_each(|i| stays[i] = true);

    // Of the others, those that are on the right side of all that stay already
    let mut fits = vec![true; order.len()];
    let mut lowest = None;
    for (i, (_, pos)) in order.iter().enumerate() {
        fits[i] &= lowest < Some(*pos);
        lowest = lowest.max(stays[i].then_some(*pos));
    }
    let mut highest = usize::MAX;
    for (i, (_, pos)) in order.iter().enumerate().rev() {
        fits[i] &= *pos < highest;
        highest = if stays[i] { *pos } else { highest };
    }
    let others = order
        .iter()
        .enumerate()
        .filter(|other| fits[other.0] && !kept(other));
    longest_increasing(others.map(|(i, (_, pos))| (i, *pos)))
        .into_iter()
        .for_each(|i| stays[i] = true);

    let first = stays.iter().position(|stays| *stays);
    (0..order.len())
        .filter(|i| !stays[*i])
        .filter_map(|i| {
            let (sibling, mode) = match i.checked_sub(1) {
                Some(below) => (order[below].0, StackMode::ABOVE),
                None => (order[first?].0, StackMode::BELOW),
            };
            Some(Move {
                window: order[i].0,
                sibling,
                mode,
            })
        })
        .collect()
}

/// Returns the indices of the longest run of increasing positions, some may be left out in between.
fn longest_increasing(positions: impl Iterator<Item = (usize, usize)>) -> Vec<usize> {
    let positions: Vec<(usize, usize)> = positions.collect();
    // The last element of the best run of each length, and what comes before each element in its run
    let mut last: Vec<usize> = Vec::new();
    let mut before: Vec<Option<usize>> = Vec::with_capacity(positions.len());
    for (n, (_, pos)) in positions.iter().enumerate() {
        let len = last.partition_point(|l| positions[*l].1 < *pos);
        before.push(len.checked_sub(1).map(|len| last[len]));
        match last.get_mut(len) {
            Some(last) => *last = n,
            None => last.push(n),
        }
    }
    std::iter::successors(last.last().copied(), |n| before[*n])
        .map(|n| positions[n].0)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use x11rb::protocol::xproto::{
        CIRCULATE_NOTIFY_EVENT, CONFIGURE_NOTIFY_EVENT, CREATE_NOTIFY_EVENT, CirculateNotifyEvent,
        ConfigureNotifyEvent, CreateNotifyEvent, DESTROY_NOTIFY_EVENT, DestroyNotifyEvent,
        REPARENT_NOTIFY_EVENT, ReparentNotifyEvent,
    };

    const ROOT: Window = 1;

    fn create(window: Window, parent: Window) -> Event {
        Event::CreateNotify(CreateNotifyEvent {
            response_type: CREATE_NOTIFY_EVENT,
            window,
            parent,
            ..Default::default()
        })
    }

    fn restack(window: Window, above_sibling: Window) -> ConfigureNotifyEvent {
        ConfigureNotifyEvent {
            response_type: CONFIGURE_NOTIFY_EVENT,
            event: ROOT,
            window,
            above_sibling,
            ..Default::default()
        }
    }

    fn reparent(window: Window, parent: Window) -> Event {
        Event::ReparentNotify(ReparentNotifyEvent {
            response_type: REPARENT_NOTIFY_EVENT,
            event: ROOT,
            window,
            parent,
            ..Default::default()
        })
    }

    fn circulate(window: Window, place: Place) -> Event {
        Event::CirculateNotify(CirculateNotifyEvent {
            response_type: CIRCULATE_NOTIFY_EVENT,
            event: ROOT,
            window,
            place,
            ..Default::default()
        })
    }

    fn with_windows(windows: &[Window]) -> StackingOrder {
        let mut stacking = StackingOrder::default();
        for window in windows {
            stacking.handle_event(ROOT, &create(*window, ROOT));
        }
        stacking
    }

    fn ordered(windows: &[Window], order: &[Window], keep: &[Window]) -> (Vec<Move>, Vec<Window>) {
        let moves = moves(windows, order, &keep.iter().copied().collect());
        let mut windows = windows.to_vec();
        for step in &moves {
            step.apply(&mut windows);
        }
        (moves, windows)
    }

    #[test]
    fn follows_the_events() {
        let mut stacking = with_windows(&[10, 11, 12, 13]);
        let mut check = |event: Event, windows: &[Window]| {
            let before = stacking.windows().to_vec();
            stacking.outdated = false;
            stacking.handle_event(ROOT, &event);
            assert_eq!(stacking.windows(), windows, "after {event:?}");
            assert_eq!(stacking.outdated, before != windows, "after {event:?}");
        };
        // not a child of the root window
        check(create(20, 10), &[10, 11, 12, 13]);
        // only moved or resized
        check(Event::ConfigureNotify(restack(12, 11)), &[10, 11, 12, 13]);
        check(
            Event::ConfigureNotify(restack(10, x11rb::NONE)),
            &[10, 11, 12, 13],
        );

        check(Event::ConfigureNotify(restack(10, 12)), &[11, 12, 10, 13]);
        check(
            Event::ConfigureNotify(restack(13, x11rb::NONE)),
            &[13, 11, 12, 10],
        );
        check(circulate(11, Place::ON_TOP), &[13, 12, 10, 11]);
        check(circulate(10, Place::ON_BOTTOM), &[10, 13, 12, 11]);
        // into a frame, and back
        check(reparent(13, 12), &[10, 12, 11]);
        check(reparent(13, ROOT), &[10, 12, 11, 13]);

        let mut destroy = DestroyNotifyEvent {
            response_type: DESTROY_NOTIFY_EVENT,
            event: ROOT,
            window: 12,
            ..Default::default()
        };
        check(Event::DestroyNotify(destroy), &[10, 11, 13]);
        // a client may send what it likes
        destroy.response_type |= 0x80;
        destroy.window = 10;
        check(Event::DestroyNotify(destroy), &[10, 11, 13]);
    }

    #[test]
    fn a_client_restacks_only_its_own_windows() {
        let mut stacking = with_windows(&[10, 11, 12]);
        for (window, above, itself, expected) in [
            // the frame of a managed window, by the window manager
            (10, 12, false, false),
            // an override-redirect window that is only moved or resized, and one that is restacked
            (12, 11, true, false),
            (12, x11rb::NONE, true, true),
        ] {
            let event = ConfigureNotifyEvent {
                override_redirect: itself,
                ..restack(window, above)
            };
            stacking.handle_event(ROOT, &Event::ConfigureNotify(event));
            assert_eq!(stacking.restacked_by_client, expected, "{event:?}");
        }
    }

    #[test]
    fn a_raise_is_one_move() {
        let (moves, windows) = ordered(&[10, 11, 12, 13], &[11, 12, 13, 10], &[]);
        assert_eq!(windows, [11, 12, 13, 10]);
        assert_eq!(
            moves,
            [Move {
                window: 10,
                sibling: 13,
                mode: StackMode::ABOVE
            }]
        );
        // to the bottom as well
        let (moves, windows) = ordered(&[10, 11, 12, 13], &[13, 10, 11, 12], &[]);
        assert_eq!(windows, [13, 10, 11, 12]);
        assert_eq!(moves.len(), 1);
        // nothing to do, whatever else there is
        assert_eq!(ordered(&[10, 5, 11, 6, 12], &[10, 11, 12], &[]).0, []);
        assert_eq!(ordered(&[10, 11], &[11, 99, 11, 11], &[]).0, []);
        assert_eq!(ordered(&[], &[10], &[]).0, []);
    }

    #[test]
    fn managed_windows_move_around_the_others() {
        // a new window came up above a menu and a tooltip
        let (moves, windows) = ordered(&[10, 30, 31, 11], &[10, 11, 30, 31], &[30, 31]);
        assert_eq!(windows, [10, 11, 30, 31]);
        assert_eq!(moves.iter().map(|m| m.window).collect::<Vec<_>>(), [11]);
        // a menu lowered itself: it stays, the others go below it
        let (moves, windows) = ordered(&[30, 10, 11, 12], &[10, 11, 12, 30], &[30]);
        assert_eq!(windows, [10, 11, 12, 30]);
        assert!(moves.iter().all(|m| m.window != 30));
        // unless they are to be in another order themselves
        let (_, windows) = ordered(&[10, 30, 31], &[31, 10, 30], &[30, 31]);
        assert_eq!(windows, [31, 10, 30]);
    }

    #[test]
    fn any_order_from_any_order() {
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut random = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 33) as usize % n
        };
        for _ in 0..2000 {
            let mut windows: Vec<Window> = (10..11 + random(9) as Window).collect();
            let mut order = windows.clone();
            for list in [&mut windows, &mut order] {
                for i in (1..list.len()).rev() {
                    list.swap(i, random(i + 1));
                }
            }
            order.truncate(1 + random(order.len()));
            let keep: Vec<Window> = order.iter().copied().filter(|_| random(4) == 0).collect();
            let (steps, after) = ordered(&windows, &order, &keep);

            let of = |windows: &[Window], of: &[Window]| -> Vec<Window> {
                windows.iter().copied().filter(|w| of.contains(w)).collect()
            };
            assert_eq!(of(&after, &order), order, "{windows:?} with {steps:?}");
            if of(&windows, &keep) == of(&order, &keep) {
                assert!(steps.iter().all(|m| !keep.contains(&m.window)));
            }
            // as few as there can be: all but the longest run, that is in order already
            let runs = (0..1_u32 << order.len()).map(|set| {
                let run: Vec<Window> = (0..order.len())
                    .filter(|i| set & 1 << i != 0)
                    .map(|i| order[i])
                    .collect();
                if of(&windows, &run) == run { run.len() } else { 0 }
            });
            if keep.is_empty() {
                assert_eq!(steps.len(), order.len() - runs.max().unwrap());
            }
        }
    }

    #[test]
    fn what_may_be_above_until_the_server_answers() {
        let mut stacking = with_windows(&[10, 11, 12, 13]);
        assert!(stacking.may_be_above(12, 11));
        assert!(!stacking.may_be_above(11, 12));

        // 13 goes out of sight, 10 is raised
        stacking.requested = Some(Request {
            sequence: 0x1_0003,
            windows: vec![13, 11, 12, 10],
            moved: [13, 10].into(),
            passed_over: [13].into(),
        });
        // the old order still counts, and the new one does already
        assert!(stacking.may_be_above(13, 12) && stacking.may_be_above(12, 13));
        assert!(stacking.may_be_above(11, 10) && stacking.may_be_above(10, 11));
        assert!(stacking.may_be_above(10, 13) && stacking.may_be_above(13, 10));
        assert!(!stacking.may_be_above(11, 12));
        assert!(stacking.may_pass_over(13) && !stacking.may_pass_over(10));

        // events from before the request, also from before the sequence numbers wrapped around
        stacking.handled(0xfffe);
        stacking.handled(2);
        assert!(stacking.requested.is_some());
        for event in [restack(13, x11rb::NONE), restack(10, 12)] {
            stacking.handle_event(ROOT, &Event::ConfigureNotify(event));
        }
        stacking.handled(4);
        assert!(stacking.requested.is_none());
        assert!(!stacking.may_be_above(13, 12) && !stacking.may_be_above(13, 10));
        assert!(stacking.may_be_above(10, 11) && !stacking.may_be_above(11, 10));
        assert!(stacking.may_pass_over(13));

        // a frame made while a request is on its way
        stacking.requested = Some(Request {
            sequence: 9,
            windows: vec![],
            moved: HashSet::new(),
            passed_over: HashSet::new(),
        });
        stacking.pass_over(14);
        stacking.handled(9);
        assert!(stacking.may_pass_over(14) && !stacking.may_pass_over(13));
    }
}
