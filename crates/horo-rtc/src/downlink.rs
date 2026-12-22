//! Finding out how much we can receive, for the server to send no more: it
//! picks smaller video, and looks for room for larger again, by what the
//! receiver reports (REMB). str0m has no estimate of its own to report.
//!
//! Told from the packets as they arrive. A download that takes less than is
//! sent has them queue somewhere on the way, and the video's say when they
//! were sent: the queue shows as a delay that doesn't go away. (A keyframe
//! queues too, but that drains.) Or there's no room to queue, and they're lost.

use std::{
    collections::{HashMap, VecDeque},
    time::{Duration, Instant},
};

/// Everything is counted, and the estimate renewed, by slices of this.
const SLICE: Duration = Duration::from_millis(50);
/// How many of them the rate and the losses are taken over,
const RATE_SLICES: usize = 20;
/// and for how many a queue has to stand to say that there's too much.
const QUEUE_SLICES: usize = 8;
/// And for how many when we know the download to be limited. Looking for more
/// room the server soon has too much on the way, sound included, and stops at
/// the first sign of it.
const SOON_SLICES: usize = 3;
/// What arrives over this many at once has been shown to fit. The server looks
/// for more room in bursts, the first of them of just 0.2 s.
const BURST_SLICES: usize = 8;
/// A queue this long that stays is one too many.
const STANDING: f64 = 0.05;
/// One that stays for this many slices whatever we ask for is no queue: the
/// way here has become longer (a VPN, another access point).
const LONGER_SLICES: usize = 80;
/// So is losing this much, as a fraction.
const LOSSY: f64 = 0.1;
/// Too few packets to tell losses from.
const FEW: i32 = 20;
/// The least delay is that of the last one or two of these: clocks drift,
/// and routes change.
const BASE_WINDOW: Duration = Duration::from_secs(30);
/// Nothing said about the download, in kbit/s: what the server assumes.
const UNLIMITED: f64 = 100_000.0;
/// The least we ask for.
const LEAST: f64 = 50.0;

const SEND_TIME: &str = "http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time";
/// Send times count 2^-18 s, in 24 bits.
const TICKS: f64 = 262_144.0;

#[derive(Default, Clone, Copy)]
struct Slice {
    /// What arrived with a send time (video), and without (sound).
    video_bits: f64,
    other_bits: f64,
    expected: i32,
    received: i32,
    /// The least delay seen, in seconds, against the first packet's.
    delay: Option<f64>,
}

pub(crate) struct Downlink {
    /// The id the server's offer gives the send time's header extension.
    send_time_id: Option<u8>,
    /// When the first packet arrived, and when it says it was sent.
    first: Option<(Instant, u32)>,
    /// The least delay in this [`BASE_WINDOW`] and the one before.
    base: [Option<f64>; 2],
    base_since: Instant,
    /// Oldest first; the last is still filling.
    slices: VecDeque<Slice>,
    slice_since: Instant,
    /// The highest sequence number by SSRC.
    highest: HashMap<u32, u16>,
    /// The video SSRCs, the last to arrive first.
    video: Vec<u32>,
    estimate: f64,
    /// Slices since there was last too much.
    clear: usize,
    /// Slices a queue has stood for.
    stood: usize,
    /// Nothing is reported until there has once been too much.
    limited: bool,
    reported: f64,
    /// The last slice went by without a report.
    skipped: bool,
}

impl Downlink {
    pub fn new(now: Instant) -> Downlink {
        Downlink {
            send_time_id: None,
            first: None,
            base: [None; 2],
            base_since: now,
            slices: VecDeque::from([Slice::default()]),
            slice_since: now,
            highest: HashMap::new(),
            video: Vec::new(),
            estimate: UNLIMITED,
            clear: 0,
            stood: 0,
            limited: false,
            reported: 0.0,
            skipped: false,
        }
    }

    /// Another network: what the old one could take says nothing about it.
    pub fn reset(&mut self, now: Instant) {
        // The server still goes by our last report, so go on reporting.
        *self = Downlink { send_time_id: self.send_time_id, limited: self.limited, ..Downlink::new(now) };
    }

    /// The server's offer, for the ids it uses.
    pub fn offered(&mut self, sdp: &str) {
        let id = |line: &str| {
            let (id, uri) = line.strip_prefix("a=extmap:")?.split_once(' ')?;
            (uri.split_whitespace().next()? == SEND_TIME).then(|| id.split('/').next()?.parse().ok())?
        };
        if let Some(id) = sdp.lines().find_map(id) {
            self.send_time_id = Some(id);
        }
    }

    /// Video SSRCs, the likeliest to still be sent first: the server takes a
    /// report only for something it sends.
    pub fn video(&self) -> &[u32] {
        &self.video
    }

    /// A datagram has arrived.
    pub fn received(&mut self, packet: &[u8], now: Instant) {
        // RTP version 2, and not RTCP.
        if packet.len() < 12 || packet[0] >> 6 != 2 || (192..=223).contains(&packet[1]) {
            return;
        }
        let sequence = u16::from_be_bytes([packet[2], packet[3]]);
        let ssrc = u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]);
        let sent = self.send_time_id.and_then(|id| send_time(packet, id));
        let slice = self.slices.back_mut().expect("never empty");
        // With 28 bytes of IP and UDP headers.
        let bits = (packet.len() + 28) as f64 * 8.0;
        slice.received += 1;
        slice.expected += match self.highest.insert(ssrc, sequence) {
            None => 1,
            Some(before) => match sequence.wrapping_sub(before) {
                ahead @ 1..=1000 => i32::from(ahead),
                // Late: it was expected before.
                64536.. | 0 => {
                    self.highest.insert(ssrc, before);
                    0
                }
                _ => 1,
            },
        };
        let Some(sent) = sent else {
            slice.other_bits += bits;
            return;
        };
        slice.video_bits += bits;
        let (first, first_sent) = *self.first.get_or_insert((now, sent));
        let elapsed = ((now - first).as_secs_f64() * TICKS) as i64 as u32;
        // 24 bits that wrap, made a signed 32.
        let delay = f64::from((elapsed.wrapping_sub(sent.wrapping_sub(first_sent)) << 8) as i32 >> 8) / TICKS;
        slice.delay = Some(slice.delay.map_or(delay, |least| least.min(delay)));
        self.base[0] = Some(self.base[0].map_or(delay, |least| least.min(delay)));
        if self.video.first() != Some(&ssrc) {
            self.video.retain(|&known| known != ssrc);
            self.video.insert(0, ssrc);
            self.video.truncate(8);
        }
    }

    /// When [`Downlink::poll`] next has something to do.
    pub fn next_poll(&self) -> Instant {
        self.slice_since + SLICE
    }

    /// Renew the estimate. Returns how much video we can receive, in kbit/s,
    /// if it's time to tell the server.
    pub fn poll(&mut self, now: Instant) -> Option<u32> {
        if now < self.next_poll() {
            return None;
        }
        let length = (now - self.slice_since).as_secs_f64();
        self.slice_since = now;
        if now - self.base_since >= BASE_WINDOW {
            self.base = [None, self.base[0]];
            self.base_since = now;
        }
        let rate = |bits: fn(&Slice) -> f64, slices: usize, least: f64| {
            let slices = slices.min(self.slices.len());
            let whole = (slices - 1) as f64 * SLICE.as_secs_f64() + length;
            self.slices.iter().rev().take(slices).map(bits).sum::<f64>() / whole.max(least) / 1000.0
        };
        let (video, other) = (rate(|s| s.video_bits, RATE_SLICES, 0.5), rate(|s| s.other_bits, RATE_SLICES, 0.5));
        let burst = rate(|s| s.video_bits + s.other_bits, BURST_SLICES, 0.4);
        let queueing = self.queueing(QUEUE_SLICES);
        self.stood = if queueing { self.stood + 1 } else { 0 };
        if self.stood > LONGER_SLICES {
            // If it was one after all, it shows again as it goes on growing.
            self.stood = 0;
            self.base = [self.least_delay(QUEUE_SLICES), None];
        }
        let too_much = queueing || self.losing() || self.limited && self.queueing(SOON_SLICES);
        self.slices.push_back(Slice::default());
        if self.slices.len() > RATE_SLICES {
            self.slices.pop_front();
        }
        // Nothing to tell from, and nothing to tell it for.
        if video == 0.0 {
            return None;
        }
        let rate = video + other;
        if too_much {
            self.limited = true;
            self.clear = 0;
            // What arrives now is what fits, and to have the queue drain it
            // has to be less. Going down in steps: the server waits to see
            // the estimate fall a dozen times.
            if self.estimate > rate * 1.2 {
                self.estimate = rate * 1.2;
            } else if self.estimate > rate * 0.85 {
                self.estimate = (self.estimate * 0.98).max(rate * 0.85);
            }
        } else {
            self.clear += 1;
            if self.clear > 10 {
                // What arrives fits. More might, but not much more than that
                // has been put to the test.
                let most = (rate.max(burst) * 1.5).max(self.estimate);
                self.estimate = self.estimate.max(burst);
                self.estimate = (self.estimate * 1.004).min(most);
            }
        }
        let report = (self.estimate - other).max(LEAST);
        // The sound's rate wavers a little, and the server takes any fall for
        // a sign of trouble, if it is looking for room.
        if too_much || !(self.reported * 0.9..self.reported).contains(&report) {
            self.reported = report;
        }
        // Trouble it needs to know of at once.
        self.skipped = !self.skipped && !too_much;
        (self.limited && !self.skipped).then_some(self.reported as u32)
    }

    fn queueing(&self, slices: usize) -> bool {
        let [now, before] = self.base;
        let Some(base) = now.into_iter().chain(before).reduce(f64::min) else { return false };
        self.slices.len() >= slices && self.least_delay(slices).is_some_and(|least| least - base > STANDING)
    }

    fn least_delay(&self, slices: usize) -> Option<f64> {
        self.slices.iter().rev().take(slices).filter_map(|s| s.delay).reduce(f64::min)
    }

    fn losing(&self) -> bool {
        let (expected, received) = self.slices.iter().fold((0, 0), |(e, r), s| (e + s.expected, r + s.received));
        expected >= FEW && f64::from(expected - received) > f64::from(expected) * LOSSY
    }
}

/// The send time in an RTP packet's header, which SRTP leaves readable.
fn send_time(packet: &[u8], id: u8) -> Option<u32> {
    if packet[0] & 0x10 == 0 {
        return None;
    }
    let start = 12 + 4 * usize::from(packet[0] & 0x0f);
    let header = packet.get(start..start + 4)?;
    let words = usize::from(u16::from_be_bytes([header[2], header[3]]));
    let mut rest = packet.get(start + 4..start + 4 + 4 * words)?;
    if header[..2] != [0xbe, 0xde] {
        return None;
    }
    while let [first, tail @ ..] = rest {
        // One byte of id and length each; 0 is padding.
        let (this, length) = if *first == 0 { (0, 0) } else { (first >> 4, usize::from(first & 0x0f) + 1) };
        let value = tail.get(..length)?;
        if this == id && length == 3 {
            return Some(u32::from_be_bytes([0, value[0], value[1], value[2]]));
        }
        rest = &tail[length..];
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const SDP: &str = "v=0\r\na=extmap:1 urn:ietf:params:rtp-hdrext:sdes:mid\r\na=extmap:3/sendonly http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time\r\n";

    fn packet(ssrc: u32, sequence: u16, sent: Option<f64>, size: usize) -> Vec<u8> {
        let mut packet = vec![0x90, 96];
        packet.extend(sequence.to_be_bytes());
        packet.extend([0; 4]);
        packet.extend(ssrc.to_be_bytes());
        packet.extend([0xbe, 0xde, 0, 2, 0x10, b'0']);
        match sent {
            Some(sent) => {
                packet.push(0x32);
                packet.extend(&((sent * TICKS) as u64 as u32).to_be_bytes()[1..]);
            }
            None => packet.extend([0; 4]),
        }
        packet.extend([0, 0]);
        packet.resize(size, 0);
        packet
    }

    /// A link of some kbit/s with 300 ms of queue, and a sender of video (in
    /// pictures) and sound on it that does as it's told, a second late.
    struct Link {
        downlink: Downlink,
        start: Instant,
        ms: u64,
        free: f64,
        sequences: [u16; 2],
        told: VecDeque<(u64, u32)>,
        /// What the sender would send, in kbit/s.
        wanted: u32,
        sending: u32,
        /// How long the way is, in seconds.
        away: f64,
        /// On the way: when it arrives, and what.
        due: VecDeque<(f64, Vec<u8>)>,
    }

    impl Link {
        fn new(wanted: u32) -> Link {
            let start = Instant::now();
            let mut downlink = Downlink::new(start);
            downlink.offered(SDP);
            // Send times that wrap within the test.
            Link { downlink, start, ms: 50_000, free: 0.0, sequences: [65_000; 2], told: VecDeque::new(), wanted, sending: wanted, away: 0.0, due: VecDeque::new() }
        }

        /// Returns the last report.
        fn run(&mut self, seconds: u64, kbps: u32) -> Option<u32> {
            let mut last = None;
            for _ in 0..seconds * 1000 {
                self.ms += 1;
                let now = self.ms as f64 / 1000.0;
                let mut sizes = Vec::new();
                if self.ms.is_multiple_of(20) {
                    // Sound takes now more, now less.
                    sizes.push((1, None, 100 + (self.ms / 1000 % 7) as usize * 10));
                }
                if self.ms.is_multiple_of(40) {
                    // Every three seconds a picture of five times the size.
                    let bytes = self.sending as usize * 40 / 8 * if self.ms.is_multiple_of(3000) { 5 } else { 1 };
                    sizes.extend((0..bytes.div_ceil(1100)).map(|n| (0, Some(now), (bytes - n * 1100).min(1100) + 40)));
                }
                for (n, sent, size) in sizes {
                    self.sequences[n] = self.sequences[n].wrapping_add(1);
                    let from = self.free.max(now);
                    if from - now < 0.3 {
                        self.free = from + (size + 28) as f64 * 8.0 / f64::from(kbps) / 1000.0;
                        self.due.push_back((self.free + self.away, packet(n as u32, self.sequences[n], sent, size)));
                    }
                }
                let at = self.start + Duration::from_secs_f64(now);
                let arrived = self.due.partition_point(|(when, _)| *when <= now);
                for (_, packet) in self.due.drain(..arrived) {
                    self.downlink.received(&packet, at);
                }
                if let Some(report) = self.downlink.poll(at) {
                    last = Some(report);
                    self.told.push_back((self.ms + 1000, report));
                }
                while self.told.front().is_some_and(|(when, _)| *when <= self.ms) {
                    self.sending = self.told.pop_front().unwrap().1.min(self.wanted);
                }
            }
            last
        }
    }

    #[test]
    fn a_download_with_room_is_not_reported() {
        assert_eq!(Link::new(1500).run(70, 8000), None);
    }

    #[test]
    fn a_narrow_download_is_found_out_and_so_is_its_end() {
        let mut link = Link::new(1500);
        assert_eq!(link.run(10, 8000), None);
        let narrow = link.run(4, 700).expect("reported");
        assert!((350..650).contains(&narrow), "{narrow}");
        for _ in 0..20 {
            let narrow = link.run(1, 700).unwrap();
            assert!((300..750).contains(&narrow), "{narrow}");
        }
        let wide: Vec<u32> = (0..20).map(|_| link.run(1, 8000).unwrap()).collect();
        assert!(wide.is_sorted(), "nothing was wrong: {wide:?}");
        assert!(wide[19] >= 1500, "{wide:?}");
    }

    #[test]
    fn a_longer_way_is_not_a_narrower_one() {
        let mut link = Link::new(1500);
        assert_eq!(link.run(10, 8000), None);
        link.away = 0.15;
        link.run(20, 8000);
        assert_eq!(link.sending, 1500);
    }

    #[test]
    fn send_times_are_found_among_the_other_extensions() {
        let mut downlink = Downlink::new(Instant::now());
        downlink.offered(SDP);
        assert_eq!(downlink.send_time_id, Some(3));
        assert_eq!(send_time(&packet(7, 1, Some(2.5), 100), 3), Some(655_360));
        assert_eq!(send_time(&packet(7, 1, None, 100), 3), None);
        assert_eq!(send_time(&packet(7, 1, Some(2.5), 100)[..20], 3), None);
    }

    #[test]
    fn a_few_lost_packets_are_no_reason_to_ask_for_less() {
        let start = Instant::now();
        let mut downlink = Downlink::new(start);
        downlink.offered(SDP);
        let mut lossy = |every: u16, from: u16| {
            (from..from + 3000).fold(None, |last, n| {
                let at = f64::from(n) / 100.0;
                let now = start + Duration::from_secs_f64(at);
                if n % every != 0 {
                    downlink.received(&packet(7, n, Some(at), 1000), now);
                }
                downlink.poll(now).or(last)
            })
        };
        assert_eq!(lossy(20, 1), None);
        assert!(lossy(5, 3001).is_some());
    }
}
