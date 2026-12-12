//! Wayland scroll-frame resolution and touchpad kinetic scrolling, added by
//! Ritornel to GPUI's Wayland backend (`README.md` at the root of this
//! repository). It depends on nothing but the standard library, so that its
//! tests run with `rustc --test` alone: this crate's own tests need GPUI's
//! test support, which the published crate leaves out.
//!
//! A compositor sends a touchpad's scroll while the fingers move and an
//! `axis_stop` when they lift, and nothing after: the toolkit coasts. This
//! does it with the numbers GTK 4 (4.20) uses in `GtkScrolledWindow`, so
//! the page moves on as a GTK app's does. It is written from what GTK does,
//! not from its code:
//!
//! - The velocity at the lift is the distance scrolled in the last 150 ms
//!   before it, the lift included, over that time, so fingers that stop
//!   before lifting throw nothing.
//! - The coast then slows exponentially at a rate of 4 a second, and ends
//!   when it is below a tenth of a pixel a second.
//! - A flick that catches the last one's coast, the same way and at least
//!   a third as fast, adds up to six times the speed that coast had when
//!   caught, so that flick after flick goes faster. Fingers that catch a
//!   coast and lift without scrolling forget it; a coast a click stopped
//!   counts at the speed it would have slowed to by the next lift.
//!
//! The distances are GPUI's: it moves a page three pixels for each unit a
//! touchpad scrolls, where GTK moves it two and a half, so a flick goes as
//! far, for the scroll that threw it, as in GTK.

use std::collections::VecDeque;
use std::time::Instant;

/// How far back the velocity at a lift looks, in milliseconds.
const HISTORY_MS: u32 = 150;
/// How fast a coast slows: its velocity falls by `e` every quarter second.
const FRICTION: f64 = 4.;
/// The speed, in pixels a second, below which a coast has stopped.
const STOPPED: f64 = 0.1;
/// A flick adds the last one's speed when it is at least this part of it...
const ADD_FROM: f64 = 0.33;
/// ...adding all of it when it is this part of it...
const ADD_ALL_AT: f64 = 1.;
/// ...and at most this many times it.
const ADD_AT_MOST: f64 = 6.;

#[derive(Debug, Default)]
pub(crate) struct Kinetic {
    /// The scroll's movements in the last `HISTORY_MS`, by the compositor's
    /// clock in milliseconds.
    history: VecDeque<(u32, [f64; 2])>,
    coast: Option<Coast>,
    /// The last coast, once stopped, which the next flick may add to.
    stopped: Option<Stopped>,
}

/// How a coast was stopped, and so what the next flick may add of it.
#[derive(Debug)]
enum Stopped {
    /// Caught by fingers on the touchpad: its speed then.
    Caught([f64; 2]),
    /// Ended by a click or a pinch: its speed slows on, unseen.
    Ended(Coast),
}

#[derive(Debug)]
struct Coast {
    start: Instant,
    velocity: [f64; 2],
    /// How far it has moved since `start`.
    travelled: [f64; 2],
}

impl Coast {
    /// Where the coast is `seconds` after it started, and how fast it goes.
    fn at(&self, seconds: f64) -> ([f64; 2], [f64; 2]) {
        let left = (-FRICTION * seconds).exp();
        let axis = |v: f64| (v / FRICTION * (1. - left), v * left);
        let (x, vx) = axis(self.velocity[0]);
        let (y, vy) = axis(self.velocity[1]);
        ([x, y], [vx, vy])
    }
}

impl Kinetic {
    /// The fingers moved the page `delta`, across and down, at `time`.
    pub(crate) fn scroll(&mut self, time: u32, delta: [f64; 2]) {
        while self
            .history
            .front()
            .is_some_and(|(at, _)| time.wrapping_sub(*at) > HISTORY_MS)
        {
            self.history.pop_front();
        }
        self.history.push_back((time, delta));
    }

    /// The fingers lifted at `time`: starts a coast if they were moving,
    /// and says whether it did.
    pub(crate) fn lift(&mut self, time: u32, now: Instant) -> bool {
        self.scroll(time, [0., 0.]);
        let first = self.history.front().map_or(time, |(at, _)| *at);
        let span = time.wrapping_sub(first);
        let mut velocity = [0., 0.];
        if span > 0 {
            for (_, delta) in self.history.drain(..) {
                velocity[0] += delta[0];
                velocity[1] += delta[1];
            }
            velocity = velocity.map(|distance| distance * 1000. / f64::from(span));
        }
        self.history.clear();
        let before = match self.stopped.take() {
            Some(Stopped::Caught(velocity)) => velocity,
            Some(Stopped::Ended(coast)) => {
                coast.at(now.duration_since(coast.start).as_secs_f64()).1
            }
            None => [0., 0.],
        };
        self.coast = None;
        if velocity == [0., 0.] {
            return false;
        }
        for (velocity, before) in velocity.iter_mut().zip(before) {
            *velocity += added(*velocity, before);
        }
        self.coast = Some(Coast {
            start: now,
            velocity,
            travelled: [0., 0.],
        });
        true
    }

    /// Fingers on the touchpad catch the coast: it stops, and a flick
    /// that follows may add the speed it had.
    pub(crate) fn catch(&mut self, now: Instant) {
        if let Some(coast) = self.coast.take() {
            let velocity = coast.at(now.duration_since(coast.start).as_secs_f64()).1;
            self.stopped = Some(Stopped::Caught(velocity));
        }
    }

    /// Fingers that caught a coast lifted without scrolling: its speed is
    /// forgotten.
    pub(crate) fn let_go(&mut self) {
        if matches!(self.stopped, Some(Stopped::Caught(_))) {
            self.stopped = None;
        }
    }

    /// A click, a pinch or a mouse wheel ends the coast: it stops, and a
    /// later flick may add the speed it would have slowed to by then. A
    /// coast fingers caught and kept is forgotten.
    pub(crate) fn end(&mut self) {
        match self.coast.take() {
            Some(coast) => self.stopped = Some(Stopped::Ended(coast)),
            None => self.let_go(),
        }
    }

    /// How far the coast moves the page, across and down, from its last
    /// step to `now`, and whether it goes on after this step.
    pub(crate) fn step(&mut self, now: Instant) -> Option<([f64; 2], bool)> {
        let coast = self.coast.as_mut()?;
        let (position, velocity) = coast.at(now.duration_since(coast.start).as_secs_f64());
        let delta = [
            position[0] - coast.travelled[0],
            position[1] - coast.travelled[1],
        ];
        coast.travelled = position;
        let going = velocity.iter().any(|v| v.abs() >= STOPPED);
        if !going {
            self.coast = None;
        }
        Some((delta, going))
    }

    /// Whether a coast is currently running.
    pub(crate) fn is_coasting(&self) -> bool {
        self.coast.is_some()
    }
}

/// Compositor scroll axis (before Shift remapping), used to match
/// `wl_pointer.axis` against `wl_pointer.axis_stop`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScrollAxis {
    Vertical,
    Horizontal,
}

impl ScrollAxis {
    fn index(self) -> usize {
        match self {
            Self::Vertical => 0,
            Self::Horizontal => 1,
        }
    }
}

/// The scroll source reported by `wl_pointer.axis_source`, reduced to what
/// governs wheel-vs-continuous dispatch and touchpad coasting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScrollSourceKind {
    Wheel,
    Finger,
    Other,
}

/// Scroll movement emitted by a completed `wl_pointer.frame`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum FrameDelta {
    Pixels([f32; 2]),
    Lines([f32; 2]),
}

/// Touch phase paired with each scroll event from a `wl_pointer.frame`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    Started,
    Moved,
    Ended,
}

/// Output of a `wl_pointer.frame`: up to two scroll events (movement and/or
/// lift) and whether a kinetic coast began.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct FrameResult {
    pub(crate) events: Vec<(FrameDelta, Phase)>,
    pub(crate) start_coast: bool,
}

/// Events accumulated within a single `wl_pointer.frame`, cleared together on
/// commit so nothing leaks across frames.
#[derive(Debug, Default)]
struct PendingFrame {
    source: Option<ScrollSourceKind>,
    axis_time: Option<u32>,
    /// Raw compositor axes (vertical = 0, horizontal = 1) with non-zero
    /// movement in this frame, before Shift remapping, to match `axis_stop`.
    axes: [bool; 2],
    /// Stop timestamp per raw compositor axis for `axis_stop` events in this
    /// frame.
    stopped: [Option<u32>; 2],
    continuous: Option<[f32; 2]>,
    discrete: Option<[f32; 2]>,
}

/// Accumulates Wayland `wl_pointer` axis events across a pointer frame and
/// resolves scroll phases and kinetic coasting at `wl_pointer.frame`.
///
/// The Wayland protocol does not fix the order of `axis`, `axis_source`,
/// `axis_discrete`/`axis_value120`, and `axis_stop` within a frame, and
/// compositors such as Hyprland send `axis` before `axis_source` as well as a
/// zero-valued `axis` alongside `axis_stop` on lift. Deferring both
/// wheel-vs-continuous selection and axis stops until `frame()` handles every
/// compositor order uniformly.
#[derive(Debug, Default)]
pub(crate) struct ScrollTracker {
    kinetic: Kinetic,
    pending: PendingFrame,
    /// Raw compositor axes currently active in a touchpad scroll gesture.
    finger_axes: [bool; 2],
}

impl ScrollTracker {
    /// Records `wl_pointer.axis_source` for the current frame.
    pub(crate) fn axis_source(&mut self, source: ScrollSourceKind) {
        self.pending.source = Some(source);
    }

    /// Records a `wl_pointer.axis` movement for the current frame.
    ///
    /// Zero-valued deltas (sent alongside `axis_stop` by compositors such as
    /// Hyprland) are ignored so they neither mark an axis active nor emit
    /// bogus movement.
    pub(crate) fn axis(&mut self, time: u32, raw_axis: ScrollAxis, delta: [f32; 2]) {
        if delta == [0.0, 0.0] {
            return;
        }
        self.pending.axis_time = Some(time);
        self.pending.axes[raw_axis.index()] = true;
        let acc = self.pending.continuous.get_or_insert([0.0, 0.0]);
        acc[0] += delta[0];
        acc[1] += delta[1];
    }

    /// Records a `wl_pointer.axis_discrete` or `axis_value120` step for the
    /// current frame.
    pub(crate) fn discrete(&mut self, lines: [f32; 2]) {
        if lines == [0.0, 0.0] {
            return;
        }
        let acc = self.pending.discrete.get_or_insert([0.0, 0.0]);
        acc[0] += lines[0];
        acc[1] += lines[1];
    }

    /// Records `wl_pointer.axis_stop` for the current frame; applied in
    /// `frame()` after any movement in the same frame.
    pub(crate) fn axis_stop(&mut self, time: u32, raw_axis: ScrollAxis) {
        self.pending.stopped[raw_axis.index()] = Some(time);
    }

    /// Commits the accumulated pointer frame at `now`.
    pub(crate) fn frame(&mut self, now: Instant) -> FrameResult {
        let frame = std::mem::take(&mut self.pending);

        let use_discrete = frame.source == Some(ScrollSourceKind::Wheel)
            || (frame.source.is_none() && frame.discrete.is_some());
        let continuous = if use_discrete { None } else { frame.continuous };

        let finger = frame.source == Some(ScrollSourceKind::Finger);
        let finger_time = frame.axis_time.filter(|_| finger && continuous.is_some());
        let was_scrolling = self.finger_axes != [false; 2];
        if finger_time.is_some() {
            for (moving, scrolled) in self.finger_axes.iter_mut().zip(frame.axes) {
                *moving |= scrolled;
            }
        }

        // Fingers catch a coast; a mouse wheel or other non-finger scroll ends it.
        if finger_time.is_some() {
            self.kinetic.catch(now);
        } else if frame.continuous.is_some() || frame.discrete.is_some() {
            self.kinetic.end();
        }

        let mut result = FrameResult::default();
        if let Some(delta) = continuous {
            let phase = match finger_time {
                Some(time) => {
                    self.kinetic
                        .scroll(time, [f64::from(delta[0]), f64::from(delta[1])]);
                    if was_scrolling {
                        Phase::Moved
                    } else {
                        Phase::Started
                    }
                }
                None => Phase::Moved,
            };
            result.events.push((FrameDelta::Pixels(delta), phase));
        } else if let Some(delta) = frame.discrete {
            result.events.push((FrameDelta::Lines(delta), Phase::Moved));
        }

        // Clear stopped axes after applying this frame's movement, so both
        // zero-delta lift frames and single-frame flicks release the axis.
        // Ignore stops explicitly tagged with a non-finger source (e.g. a
        // TrackPoint's `Continuous` stop) while still accepting omitted source.
        let mut stop_time = None;
        if matches!(frame.source, None | Some(ScrollSourceKind::Finger)) {
            for (moving, stopped) in self.finger_axes.iter_mut().zip(frame.stopped) {
                if let Some(time) = stopped
                    && std::mem::take(moving)
                {
                    stop_time = Some(time);
                }
            }
        }
        if let Some(time) = stop_time
            && self.finger_axes == [false; 2]
        {
            result
                .events
                .push((FrameDelta::Pixels([0.0, 0.0]), Phase::Ended));
            result.start_coast = self.kinetic.lift(time, now);
        }

        result
    }

    /// Fingers resting on the touchpad (hold gesture) catch an active coast.
    pub(crate) fn catch_coast(&mut self, now: Instant) {
        self.kinetic.catch(now);
    }

    /// Fingers that caught a coast lifted without scrolling.
    pub(crate) fn let_go(&mut self) {
        self.kinetic.let_go();
    }

    /// A click or pinch ends any active coast.
    pub(crate) fn end_coast(&mut self) {
        self.kinetic.end();
    }

    /// Advances an active coast to `now`.
    pub(crate) fn step_coast(&mut self, now: Instant) -> Option<([f64; 2], bool)> {
        self.kinetic.step(now)
    }

    /// Whether a kinetic coast is currently active.
    pub(crate) fn is_coasting(&self) -> bool {
        self.kinetic.is_coasting()
    }
}

/// What a flick at `velocity` gains from one at `before` it interrupted, on
/// one axis.
fn added(velocity: f64, before: f64) -> f64 {
    let same_way = (velocity >= 0.) == (before >= 0.);
    if before == 0. || !same_way {
        return 0.;
    }
    // How fast this flick is, as a part of the last one's speed.
    let ratio = velocity / before;
    if ratio < ADD_FROM {
        return 0.;
    }
    let share = (ratio - ADD_FROM) / (ADD_ALL_AT - ADD_FROM);
    before * share.min(ADD_AT_MOST)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn down(kinetic: &mut Kinetic, from: u32, steps: u32, each: f64) {
        for step in 0..steps {
            kinetic.scroll(from + step * 10, [0., each]);
        }
    }

    #[test]
    fn a_flick_coasts_as_far_as_its_speed_over_the_friction() {
        let mut kinetic = Kinetic::default();
        // 20 px every 10 ms, lifted 10 ms after the last: 2,000 px/s.
        down(&mut kinetic, 0, 20, 20.);
        let start = Instant::now();
        assert!(kinetic.lift(200, start));
        // Only the last 150 ms count: 15 moves of 20 over 150 ms.
        let mut travelled = 0.;
        let mut at = start;
        while let Some((delta, going)) = kinetic.step(at) {
            travelled += delta[1];
            if !going {
                break;
            }
            at += Duration::from_millis(16);
        }
        assert!((travelled - 2000. / 4.).abs() < 1., "{travelled}");
        assert!(kinetic.coast.is_none());
        // It stops when below a tenth of a pixel a second.
        let seconds = at.duration_since(start).as_secs_f64();
        assert!(
            (seconds - (2000f64 / 0.1).ln() / 4.).abs() < 0.02,
            "{seconds}"
        );
    }

    #[test]
    fn fingers_that_rest_before_lifting_throw_nothing() {
        let mut kinetic = Kinetic::default();
        down(&mut kinetic, 0, 10, 20.);
        assert!(!kinetic.lift(90 + 200, Instant::now()));
        assert!(kinetic.step(Instant::now()).is_none());
    }

    /// A flick of 2,000 px/s lifted at `lift`, then the speed of the coast
    /// it starts.
    fn flick(kinetic: &mut Kinetic, lift: u32, now: Instant) -> Option<f64> {
        down(kinetic, lift - 160, 16, 20.);
        kinetic.lift(lift, now);
        kinetic.coast.as_ref().map(|coast| coast.at(0.).1[1])
    }

    #[test]
    fn a_flick_that_catches_a_coast_adds_its_speed() {
        let mut kinetic = Kinetic::default();
        let start = Instant::now();
        assert_eq!(flick(&mut kinetic, 160, start), Some(2000.));
        kinetic.catch(start);
        // As fast as the last: it gains all of it, so twice as fast.
        let later = start + Duration::from_millis(300);
        let speed = flick(&mut kinetic, 460, later);
        assert!(
            speed.is_some_and(|speed| (speed - 4000.).abs() < 1.),
            "{speed:?}"
        );
    }

    #[test]
    fn a_coast_caught_then_let_go_or_ended_adds_nothing() {
        let mut kinetic = Kinetic::default();
        let start = Instant::now();
        flick(&mut kinetic, 160, start);
        kinetic.catch(start);
        kinetic.let_go();
        let speed = flick(&mut kinetic, 60_160, start + Duration::from_secs(60));
        assert_eq!(speed, Some(2000.));
        // Caught, then ended by a wheel or a click: forgotten as well.
        kinetic.catch(start + Duration::from_secs(60));
        kinetic.end();
        let speed = flick(&mut kinetic, 120_160, start + Duration::from_secs(120));
        assert_eq!(speed, Some(2000.));
    }

    #[test]
    fn a_coast_a_click_ended_adds_what_it_has_slowed_to() {
        let mut kinetic = Kinetic::default();
        let start = Instant::now();
        flick(&mut kinetic, 160, start);
        kinetic.end();
        // A quarter second on, it would be going 2000/e, which 2,000 px/s
        // is 2.72 times: it adds (2.72 - 0.33) / 0.67 of that, about 2,620.
        let soon = flick(&mut kinetic, 410, start + Duration::from_millis(250));
        let expected = 2000. + 2000. / 1f64.exp() * (1f64.exp() - 0.33) / 0.67;
        assert!(
            soon.is_some_and(|speed| (speed - expected).abs() < 1.),
            "{soon:?}"
        );
        kinetic.end();
        // A minute on, it would have stopped long since.
        let later = flick(&mut kinetic, 60_410, start + Duration::from_secs(60));
        assert!(
            later.is_some_and(|speed| (speed - 2000.).abs() < 1e-6),
            "{later:?}"
        );
    }

    #[test]
    fn a_flick_the_other_way_or_much_slower_gains_nothing() {
        assert_eq!(added(-1000., 1000.), 0.);
        assert_eq!(added(300., 1000.), 0.);
        assert_eq!(added(10_000., 1000.), 6000.);
        assert_eq!(added(500., 0.), 0.);
    }

    /// Sends a touchpad scroll in Hyprland's wire order (`axis` before
    /// `axis_source`, then `axis(0.0)` + `axis_source` + `axis_stop` on lift).
    fn hyprland_vertical_flick(
        tracker: &mut ScrollTracker,
        from_ms: u32,
        steps: u32,
        each: f32,
        now: Instant,
    ) -> FrameResult {
        for step in 0..steps {
            let t = from_ms + step * 10;
            tracker.axis(t, ScrollAxis::Vertical, [0.0, each]);
            tracker.axis_source(ScrollSourceKind::Finger);
            let frame = tracker.frame(now);
            let expected_phase = if step == 0 {
                Phase::Started
            } else {
                Phase::Moved
            };
            assert_eq!(
                frame,
                FrameResult {
                    events: vec![(FrameDelta::Pixels([0.0, each]), expected_phase)],
                    start_coast: false,
                }
            );
        }
        let lift_ms = from_ms + steps * 10;
        tracker.axis(lift_ms, ScrollAxis::Vertical, [0.0, -0.0]);
        tracker.axis_source(ScrollSourceKind::Finger);
        tracker.axis_stop(lift_ms, ScrollAxis::Vertical);
        tracker.frame(now)
    }

    #[test]
    fn hyprland_lift_with_zero_axis_and_axis_stop_starts_coast() {
        let mut tracker = ScrollTracker::default();
        let start = Instant::now();
        let lift = hyprland_vertical_flick(&mut tracker, 0, 20, -20.0, start);
        assert_eq!(
            lift,
            FrameResult {
                events: vec![(FrameDelta::Pixels([0.0, 0.0]), Phase::Ended)],
                start_coast: true,
            }
        );
        assert!(tracker.is_coasting());

        let mut travelled = 0.0;
        let mut at = start;
        while let Some((delta, going)) = tracker.step_coast(at) {
            travelled += delta[1];
            if !going {
                break;
            }
            at += Duration::from_millis(16);
        }
        assert!((travelled - (-2000.0 / 4.0)).abs() < 1.0, "{travelled}");
        assert!(!tracker.is_coasting());

        // A second flick begins cleanly with `Started`, not stuck in `Moved`.
        let second = hyprland_vertical_flick(&mut tracker, 1000, 16, -20.0, at);
        assert!(second.start_coast);
    }

    #[test]
    fn standard_wayland_order_source_before_axis_coasts() {
        for include_source_on_stop in [true, false] {
            let mut tracker = ScrollTracker::default();
            let start = Instant::now();
            for step in 0..16 {
                tracker.axis_source(ScrollSourceKind::Finger);
                tracker.axis(step * 10, ScrollAxis::Vertical, [0.0, 20.0]);
                let frame = tracker.frame(start);
                assert_eq!(
                    frame.events[0].1,
                    if step == 0 {
                        Phase::Started
                    } else {
                        Phase::Moved
                    }
                );
            }
            // Lift frame with `axis_source` (as wlroots/Mutter send on v5+)
            // and with `axis_source` omitted.
            if include_source_on_stop {
                tracker.axis_source(ScrollSourceKind::Finger);
            }
            tracker.axis_stop(160, ScrollAxis::Vertical);
            let lift = tracker.frame(start);
            assert_eq!(
                lift,
                FrameResult {
                    events: vec![(FrameDelta::Pixels([0.0, 0.0]), Phase::Ended)],
                    start_coast: true,
                }
            );
            assert!(tracker.is_coasting());
        }
    }

    #[test]
    fn hyprland_wheel_and_touchpad_transitions_respect_frame_source() {
        let mut tracker = ScrollTracker::default();
        let now = Instant::now();

        // Wheel first (Hyprland order: `axis` before `axis_source(Wheel)`).
        tracker.axis(10, ScrollAxis::Vertical, [0.0, -45.0]);
        tracker.axis_source(ScrollSourceKind::Wheel);
        tracker.discrete([0.0, -3.0]);
        assert_eq!(
            tracker.frame(now),
            FrameResult {
                events: vec![(FrameDelta::Lines([0.0, -3.0]), Phase::Moved)],
                start_coast: false,
            }
        );

        // Immediately switch to touchpad: first frame must not be dropped.
        tracker.axis(20, ScrollAxis::Vertical, [0.0, -15.0]);
        tracker.axis_source(ScrollSourceKind::Finger);
        assert_eq!(
            tracker.frame(now),
            FrameResult {
                events: vec![(FrameDelta::Pixels([0.0, -15.0]), Phase::Started)],
                start_coast: false,
            }
        );
        tracker.axis(30, ScrollAxis::Vertical, [0.0, -15.0]);
        tracker.axis_source(ScrollSourceKind::Finger);
        tracker.frame(now);
        tracker.axis(40, ScrollAxis::Vertical, [0.0, 0.0]);
        tracker.axis_source(ScrollSourceKind::Finger);
        tracker.axis_stop(40, ScrollAxis::Vertical);
        assert!(tracker.frame(now).start_coast);

        // Immediately switch back to wheel: emits `Lines`, not `Pixels`, and
        // ends the active coast.
        tracker.axis(50, ScrollAxis::Vertical, [0.0, -45.0]);
        tracker.axis_source(ScrollSourceKind::Wheel);
        tracker.discrete([0.0, -3.0]);
        assert_eq!(
            tracker.frame(now),
            FrameResult {
                events: vec![(FrameDelta::Lines([0.0, -3.0]), Phase::Moved)],
                start_coast: false,
            }
        );
        assert!(!tracker.is_coasting());

        // Unknown source with discrete falls back to `Lines`; `Other` (such as
        // TrackPoint `Continuous`) uses `Pixels` without finger phases/coasting.
        tracker.axis(60, ScrollAxis::Vertical, [0.0, -45.0]);
        tracker.discrete([0.0, -3.0]);
        assert_eq!(
            tracker.frame(now).events,
            vec![(FrameDelta::Lines([0.0, -3.0]), Phase::Moved)]
        );

        tracker.axis(70, ScrollAxis::Vertical, [0.0, -15.0]);
        tracker.axis_source(ScrollSourceKind::Other);
        assert_eq!(
            tracker.frame(now).events,
            vec![(FrameDelta::Pixels([0.0, -15.0]), Phase::Moved)]
        );
        tracker.axis_source(ScrollSourceKind::Other);
        tracker.axis_stop(80, ScrollAxis::Vertical);
        let stop = tracker.frame(now);
        assert!(stop.events.is_empty());
        assert!(!stop.start_coast);
    }

    #[test]
    fn non_finger_axis_stop_does_not_end_active_finger_gesture() {
        let mut tracker = ScrollTracker::default();
        let now = Instant::now();
        for step in 0..10 {
            tracker.axis(step * 10, ScrollAxis::Vertical, [0.0, 20.0]);
            tracker.axis_source(ScrollSourceKind::Finger);
            tracker.frame(now);
        }
        // A TrackPoint (`Other`) stop must not terminate the touchpad gesture.
        tracker.axis_source(ScrollSourceKind::Other);
        tracker.axis_stop(100, ScrollAxis::Vertical);
        assert_eq!(tracker.frame(now), FrameResult::default());
        assert!(!tracker.is_coasting());

        // Finger lift still ends the gesture and coasts.
        tracker.axis_source(ScrollSourceKind::Finger);
        tracker.axis_stop(110, ScrollAxis::Vertical);
        let lift = tracker.frame(now);
        assert_eq!(
            lift,
            FrameResult {
                events: vec![(FrameDelta::Pixels([0.0, 0.0]), Phase::Ended)],
                start_coast: true,
            }
        );
    }

    #[test]
    fn diagonal_scroll_waits_for_both_axes_to_stop() {
        let mut tracker = ScrollTracker::default();
        let now = Instant::now();
        for step in 0..10 {
            let t = step * 10;
            tracker.axis(t, ScrollAxis::Vertical, [0.0, 20.0]);
            tracker.axis(t, ScrollAxis::Horizontal, [5.0, 0.0]);
            tracker.axis_source(ScrollSourceKind::Finger);
            tracker.frame(now);
        }
        // Horizontal stops while vertical keeps moving (Hyprland sends 0 for H).
        tracker.axis(100, ScrollAxis::Vertical, [0.0, 20.0]);
        tracker.axis(100, ScrollAxis::Horizontal, [0.0, 0.0]);
        tracker.axis_source(ScrollSourceKind::Finger);
        tracker.axis_stop(100, ScrollAxis::Horizontal);
        let partial = tracker.frame(now);
        assert_eq!(
            partial,
            FrameResult {
                events: vec![(FrameDelta::Pixels([0.0, 20.0]), Phase::Moved)],
                start_coast: false,
            }
        );
        assert!(!tracker.is_coasting());

        // Vertical lifts now: gesture ends and coasts.
        tracker.axis(110, ScrollAxis::Vertical, [0.0, 0.0]);
        tracker.axis_source(ScrollSourceKind::Finger);
        tracker.axis_stop(110, ScrollAxis::Vertical);
        let lift = tracker.frame(now);
        assert_eq!(
            lift,
            FrameResult {
                events: vec![(FrameDelta::Pixels([0.0, 0.0]), Phase::Ended)],
                start_coast: true,
            }
        );
    }

    #[test]
    fn single_frame_flick_emits_started_and_ended_without_sticking() {
        let mut tracker = ScrollTracker::default();
        let now = Instant::now();
        tracker.axis(10, ScrollAxis::Vertical, [0.0, -20.0]);
        tracker.axis_source(ScrollSourceKind::Finger);
        tracker.axis_stop(10, ScrollAxis::Vertical);
        assert_eq!(
            tracker.frame(now),
            FrameResult {
                events: vec![
                    (FrameDelta::Pixels([0.0, -20.0]), Phase::Started),
                    (FrameDelta::Pixels([0.0, 0.0]), Phase::Ended),
                ],
                start_coast: false,
            }
        );

        // Next scroll starts fresh with `Started`.
        tracker.axis(50, ScrollAxis::Vertical, [0.0, -20.0]);
        tracker.axis_source(ScrollSourceKind::Finger);
        assert_eq!(
            tracker.frame(now).events,
            vec![(FrameDelta::Pixels([0.0, -20.0]), Phase::Started)]
        );
    }

    #[test]
    fn shift_remapped_vertical_scroll_stops_on_raw_vertical_axis_stop() {
        let mut tracker = ScrollTracker::default();
        let now = Instant::now();
        for step in 0..16 {
            let t = step * 10;
            tracker.axis(t, ScrollAxis::Vertical, [-20.0, 0.0]);
            tracker.axis_source(ScrollSourceKind::Finger);
            tracker.frame(now);
        }
        tracker.axis(160, ScrollAxis::Vertical, [0.0, 0.0]);
        tracker.axis_source(ScrollSourceKind::Finger);
        tracker.axis_stop(160, ScrollAxis::Vertical);
        let lift = tracker.frame(now);
        assert_eq!(
            lift,
            FrameResult {
                events: vec![(FrameDelta::Pixels([0.0, 0.0]), Phase::Ended)],
                start_coast: true,
            }
        );
        let (delta, _) = tracker
            .step_coast(now + Duration::from_millis(16))
            .expect("horizontal coast step");
        assert!(delta[0] < -10.0, "{delta:?}");
        assert_eq!(delta[1], 0.0);
    }

    #[test]
    fn stray_zero_and_unstarted_stop_do_nothing() {
        let mut tracker = ScrollTracker::default();
        let now = Instant::now();
        tracker.axis(10, ScrollAxis::Vertical, [0.0, 0.0]);
        tracker.discrete([0.0, 0.0]);
        tracker.axis_source(ScrollSourceKind::Finger);
        tracker.axis_stop(10, ScrollAxis::Vertical);
        assert_eq!(tracker.frame(now), FrameResult::default());
        assert!(!tracker.is_coasting());
    }

    #[test]
    fn hold_catch_let_go_and_click_or_wheel_end_coast() {
        let mut tracker = ScrollTracker::default();
        let start = Instant::now();

        // Catch with hold, let go without scrolling: coast stops and speed is forgotten.
        assert!(hyprland_vertical_flick(&mut tracker, 0, 16, 20.0, start).start_coast);
        tracker.catch_coast(start);
        assert!(!tracker.is_coasting());
        tracker.let_go();

        let t1 = start + Duration::from_secs(1);
        assert!(hyprland_vertical_flick(&mut tracker, 1000, 16, 20.0, t1).start_coast);
        let (step_plain, _) = tracker
            .step_coast(t1 + Duration::from_millis(16))
            .expect("plain coast");

        // End with a click/pinch.
        tracker.end_coast();
        assert!(!tracker.is_coasting());

        // Wheel frame with zero discrete delta still ends an active coast.
        let t2 = t1 + Duration::from_secs(60);
        assert!(hyprland_vertical_flick(&mut tracker, 61_000, 16, 20.0, t2).start_coast);
        tracker.axis(61_200, ScrollAxis::Vertical, [0.0, -15.0]);
        tracker.axis_source(ScrollSourceKind::Wheel);
        tracker.discrete([0.0, 0.0]);
        assert_eq!(tracker.frame(t2), FrameResult::default());
        assert!(!tracker.is_coasting());

        // A finger flick that catches an active coast adds its speed.
        let t3 = t2 + Duration::from_secs(60);
        assert!(hyprland_vertical_flick(&mut tracker, 121_000, 16, 20.0, t3).start_coast);
        assert!(hyprland_vertical_flick(&mut tracker, 121_300, 16, 20.0, t3).start_coast);
        let (step_boosted, _) = tracker
            .step_coast(t3 + Duration::from_millis(16))
            .expect("boosted coast");
        assert!(
            step_boosted[1] > step_plain[1] * 1.8,
            "expected boosted coast ({step_boosted:?}) to exceed plain ({step_plain:?})"
        );
    }
}
