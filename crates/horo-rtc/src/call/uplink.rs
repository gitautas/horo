//! Sharing out our upload: the publisher's bandwidth estimate, divided
//! between the video streams we send. Each [`super::VideoFeed`] says what it
//! would like to send and is told what it may, layer by layer; a camera's
//! larger layers go when there's no room for them, so the smaller ones stay
//! smooth.

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use super::video::Source;

/// Bitrates in kbit/s for one source: the track's own layers (smallest
/// first), then its VP8 backup's. 0 is a layer that isn't sent.
pub(super) type Rates = [[u32; 3]; 2];

/// A feed that hasn't sent a picture for this long (off, or a screen where
/// nothing moves) leaves its share to the other.
const QUIET: Duration = Duration::from_secs(2);
/// A layer that was dropped stays so for this long at least, and comes back
/// only with room to spare: each return costs a keyframe, and viewers see
/// the switch.
const STAY_OFF: Duration = Duration::from_secs(4);
/// The least a layer is squeezed to, however little there is.
const FLOOR: u32 = 40;
/// Sending less than this fraction (one over it) of the estimate doesn't put
/// it to the test.
const UNTESTED: u32 = 3;

#[derive(Default)]
struct Feed {
    wanted: Rates,
    granted: Rates,
    /// What it really sends, in kbit/s: a still picture takes next to nothing.
    sent: u32,
    dropped: [[Option<Instant>; 3]; 2],
    seen: Option<Instant>,
}

#[derive(Default)]
struct State {
    /// The upload estimate; `None` while there isn't one: send in full.
    estimate: Option<u32>,
    /// What to leave for sound.
    audio: u32,
    feeds: [Feed; 2],
}

/// The upload, shared by the engine (which hears the estimate) and the
/// feeds (which spend it).
#[derive(Clone, Default)]
pub(super) struct Uplink(Arc<Mutex<State>>);

impl Uplink {
    pub fn new(audio_kbps: u32) -> Uplink {
        Uplink(Arc::new(Mutex::new(State { audio: audio_kbps, ..State::default() })))
    }

    pub fn set_estimate(&self, kbps: Option<u32>) {
        self.0.lock().unwrap().estimate = kbps;
    }

    pub fn estimate(&self) -> Option<u32> {
        self.0.lock().unwrap().estimate
    }

    /// What `source` may send now, of the `wanted` rates; it has been sending
    /// `sent` kbit/s in all.
    pub fn grant(&self, source: Source, wanted: Rates, sent: u32, now: Instant) -> Rates {
        let mut state = self.0.lock().unwrap();
        let feed = &mut state.feeds[source as usize];
        feed.wanted = wanted;
        feed.sent = sent;
        feed.seen = Some(now);
        state.share(now);
        state.feeds[source as usize].granted
    }

    /// The estimate it would take to send everything wanted in full, for the
    /// estimator to look for. 0 with nothing to send.
    pub fn desired(&self, now: Instant) -> u32 {
        let state = self.0.lock().unwrap();
        let video: u32 = state.feeds.iter().filter(|f| f.active(now)).flat_map(|f| f.wanted.as_flattened()).sum();
        if video == 0 { 0 } else { (video + state.audio) * 5 / 4 }
    }

    /// With an estimate too low for even sound and the smallest layers: what
    /// those take.
    pub fn starved(&self, now: Instant) -> Option<u32> {
        let state = self.0.lock().unwrap();
        let smallest: u32 = state.feeds.iter().filter(|f| f.active(now)).flat_map(|f| f.wanted).filter_map(|layers| layers.into_iter().find(|&kbps| kbps > 0)).sum();
        let needed = (state.audio + smallest) * 10 / 9 + 1;
        (smallest > 0 && state.estimate.is_some_and(|kbps| kbps < needed)).then_some(needed)
    }

    /// The estimate it would take to bring back the next dropped layer; 0
    /// with none to bring back.
    pub fn next_step(&self, now: Instant) -> u32 {
        let state = self.0.lock().unwrap();
        let active = || state.feeds.iter().filter(|f| f.active(now));
        let missing = active()
            .flat_map(|f| f.wanted.as_flattened().iter().zip(f.granted.as_flattened()))
            .filter(|&(&wanted, &granted)| wanted > 0 && granted == 0)
            .map(|(&wanted, _)| least(wanted) * 5 / 4)
            .min();
        let Some(missing) = missing else { return 0 };
        // The layers below it get their full rate first.
        let sent: u32 = active()
            .flat_map(|f| f.wanted.as_flattened().iter().zip(f.granted.as_flattened()))
            .filter(|&(_, &granted)| granted > 0)
            .map(|(&wanted, _)| wanted)
            .sum();
        (sent + missing + state.audio) * 10 / 9 + 1
    }
}

impl Feed {
    fn active(&self, now: Instant) -> bool {
        self.seen.is_some_and(|at| now.duration_since(at) < QUIET)
    }
}

impl State {
    fn share(&mut self, now: Instant) {
        let Some(estimate) = self.estimate else {
            for feed in &mut self.feeds {
                feed.granted = feed.wanted;
                feed.dropped = Default::default();
            }
            return;
        };
        // A tenth stays free for packet headers and resends.
        let mut left = (estimate * 9 / 10).saturating_sub(self.audio);
        let active = self.feeds.each_ref().map(|f| f.active(now));
        // An estimate made while next to nothing is sent is a guess, and tends
        // to sink: no reason to drop a layer that takes next to nothing too.
        // Its encoder is still held to the least it's worth.
        let sent: u32 = self.feeds.iter().zip(active).filter(|&(_, active)| active).map(|(f, _)| f.sent).sum();
        let untested = sent + self.audio < estimate / UNTESTED;
        let before = self.feeds.each_ref().map(|f| f.granted);
        for feed in &mut self.feeds {
            feed.granted = Rates::default();
        }

        // Something of everything first: the smallest layer of each stream
        // is always sent, squeezed if it must be.
        let mut base = Vec::new();
        for (f, feed) in self.feeds.iter().enumerate().filter(|&(f, _)| active[f]) {
            for (copy, layers) in feed.wanted.iter().enumerate() {
                if let Some(layer) = layers.iter().position(|&kbps| kbps > 0) {
                    base.push((f, copy, layer, least(layers[layer])));
                }
            }
        }
        let needed: u32 = base.iter().map(|b| b.3).sum();
        for &(f, copy, layer, least) in &base {
            let kbps = if needed > left { (least * left / needed).max(FLOOR) } else { least };
            self.feeds[f].granted[copy][layer] = kbps;
        }
        left = left.saturating_sub(needed);

        // Then the screen, as its text has to stay readable; then the
        // camera's layers from the smallest up. A track and its backup share
        // alike.
        for (source, layer) in [(Source::Screen, 0), (Source::Camera, 0), (Source::Camera, 1), (Source::Camera, 2)] {
            let f = source as usize;
            if !active[f] {
                continue;
            }
            let feed = &mut self.feeds[f];
            let copies: Vec<usize> = (0..2).filter(|&copy| feed.wanted[copy][layer] > 0).collect();
            for (n, &copy) in copies.iter().enumerate() {
                let share = left / (copies.len() - n) as u32;
                let (wanted, granted) = (feed.wanted[copy][layer], feed.granted[copy][layer]);
                let dropped = &mut feed.dropped[copy][layer];
                if granted == 0 {
                    let least = least(wanted);
                    let fits = match *dropped {
                        Some(at) => now.duration_since(at) >= STAY_OFF && (untested || share >= least * 5 / 4),
                        None => untested || share >= least,
                    };
                    if !fits {
                        // Timed from when it was last sent.
                        if dropped.is_none() || before[f][copy][layer] > 0 {
                            *dropped = Some(now);
                        }
                        continue;
                    }
                }
                *dropped = None;
                let room = if untested { share.max(least(wanted).saturating_sub(granted)) } else { share };
                let more = (wanted - granted.min(wanted)).min(room);
                feed.granted[copy][layer] += more;
                left = left.saturating_sub(more);
            }
        }
    }
}

/// The least a layer is worth sending at: below a third of its rate, the
/// next size down looks better.
fn least(wanted: u32) -> u32 {
    (wanted / 3).max(FLOOR).min(wanted)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAMERA: Rates = [[100, 300, 1200], [0; 3]];
    const SCREEN: Rates = [[2500, 0, 0], [0; 3]];

    /// Sending enough to tell what the upload takes.
    const BUSY: u32 = 5000;

    fn camera_at(estimate: Option<u32>) -> [u32; 3] {
        let uplink = Uplink::new(80);
        uplink.set_estimate(estimate);
        uplink.grant(Source::Camera, CAMERA, BUSY, Instant::now())[0]
    }

    #[test]
    fn a_camera_loses_its_largest_layers_first() {
        assert_eq!(camera_at(None), [100, 300, 1200]);
        assert_eq!(camera_at(Some(5000)), [100, 300, 1200]);
        assert_eq!(camera_at(Some(1500)), [100, 300, 870]);
        assert_eq!(camera_at(Some(800)), [100, 300, 0]);
        assert_eq!(camera_at(Some(300)), [100, 0, 0]);
        assert_eq!(camera_at(Some(50)), [FLOOR, 0, 0]);
    }

    #[test]
    fn nothing_goes_over_what_there_is() {
        // (Four streams' floors alone need some 600.)
        for estimate in (600..8000).step_by(50) {
            let uplink = Uplink::new(80);
            uplink.set_estimate(Some(estimate));
            let now = Instant::now();
            let both = [CAMERA[0], CAMERA[0]];
            uplink.grant(Source::Camera, both, BUSY, now);
            let screen = uplink.grant(Source::Screen, [SCREEN[0], SCREEN[0]], BUSY, now);
            let camera = uplink.grant(Source::Camera, both, BUSY, now);
            let total: u32 = screen.iter().chain(&camera).flatten().sum();
            assert!(total + 80 <= estimate, "{total} of {estimate}");
            for (granted, wanted) in camera.iter().flatten().zip(both.iter().flatten()) {
                assert!(granted <= wanted);
            }
        }
    }

    #[test]
    fn a_shared_screen_comes_before_the_cameras_larger_layers() {
        let uplink = Uplink::new(80);
        uplink.set_estimate(Some(2000));
        let now = Instant::now();
        uplink.grant(Source::Camera, CAMERA, BUSY, now);
        let screen = uplink.grant(Source::Screen, SCREEN, BUSY, now)[0][0];
        let camera = uplink.grant(Source::Camera, CAMERA, BUSY, now)[0];
        assert!(screen > 1500, "{screen}");
        assert!(camera[0] > 0 && camera[1] == 0 && camera[2] == 0, "{camera:?}");
        // The screen gone quiet, the camera has it all again.
        let later = now + STAY_OFF;
        assert_eq!(uplink.grant(Source::Camera, CAMERA, BUSY, later)[0], [100, 300, 1200]);
    }

    #[test]
    fn a_dropped_layer_comes_back_only_with_room_and_after_a_while() {
        let uplink = Uplink::new(80);
        let start = Instant::now();
        let largest = |estimate, secs| {
            uplink.set_estimate(Some(estimate));
            uplink.grant(Source::Camera, CAMERA, BUSY, start + Duration::from_secs(secs))[0][2]
        };
        assert!(largest(1500, 0) > 0);
        assert_eq!(largest(900, 1), 0);
        assert_eq!(largest(1500, 2), 0, "too soon");
        assert_eq!(largest(1000, 6), 0, "too little room to spare");
        assert!(largest(1500, 7) > 0);
        assert!(largest(1000, 8) > 0, "once back it may be squeezed");
    }

    #[test]
    fn a_still_picture_isnt_made_smaller_by_a_guess() {
        let uplink = Uplink::new(80);
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        uplink.set_estimate(Some(780));
        // Next to nothing sent: the largest layer stays, held to its least.
        assert_eq!(uplink.grant(Source::Camera, CAMERA, 40, at(0))[0], [100, 300, 400]);
        // It starts to move, and fills what there is: now the estimate counts.
        assert_eq!(uplink.grant(Source::Camera, CAMERA, 700, at(1))[0], [100, 300, 0]);
        assert_eq!(uplink.grant(Source::Camera, CAMERA, 400, at(20))[0], [100, 300, 0]);
        // Still again: back, but not at once.
        uplink.set_estimate(Some(1500));
        assert!(uplink.grant(Source::Camera, CAMERA, 40, at(21))[0][2] > 0);
    }

    #[test]
    fn the_next_step_is_what_a_dropped_layer_comes_back_at() {
        let uplink = Uplink::new(80);
        let start = Instant::now();
        let camera = |estimate, secs| {
            uplink.set_estimate(Some(estimate));
            uplink.grant(Source::Camera, CAMERA, BUSY, start + Duration::from_secs(secs))[0]
        };
        assert_eq!(camera(300, 0), [100, 0, 0]);
        let step = uplink.next_step(start);
        assert_eq!(camera(step - 10, 10)[1], 0);
        assert!(camera(step, 10)[1] > 0);
        let now = start + Duration::from_secs(10);
        let step = uplink.next_step(now);
        assert_eq!(camera(step - 10, 20)[2], 0);
        assert!(camera(step, 20)[2] > 0);
        // All there, if squeezed: nothing to bring back.
        assert_eq!(uplink.next_step(start + Duration::from_secs(20)), 0);
    }

    #[test]
    fn an_estimate_below_the_smallest_picture_is_starved() {
        let uplink = Uplink::new(80);
        let now = Instant::now();
        uplink.set_estimate(Some(50));
        assert_eq!(uplink.starved(now), None, "nothing to send");
        uplink.grant(Source::Camera, CAMERA, BUSY, now);
        let needed = uplink.starved(now).unwrap();
        uplink.set_estimate(Some(needed));
        assert_eq!(uplink.starved(now), None);
        assert_eq!(uplink.grant(Source::Camera, CAMERA, BUSY, now)[0], [100, 0, 0]);
    }

    #[test]
    fn a_layer_nobody_watches_costs_nothing() {
        let uplink = Uplink::new(80);
        uplink.set_estimate(Some(800));
        let now = Instant::now();
        assert_eq!(uplink.grant(Source::Camera, [[0, 0, 1200], [0; 3]], BUSY, now)[0], [0, 0, 640]);
        assert_eq!(uplink.desired(now), (1200 + 80) * 5 / 4);
        assert_eq!(uplink.desired(now + QUIET), 0);
    }
}
