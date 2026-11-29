//! The jitter buffer: one remote speaker's packets in, a steady 20 ms frame
//! out, whatever the network did on the way.
//!
//! Packets arrive late, early, out of order, twice, or not at all. The
//! buffer holds them by RTP time and plays them back on the audio device's
//! clock, keeping just enough delay to ride out the jitter it has measured:
//!
//! - **Delay.** The target is one frame plus three times the smoothed
//!   inter-arrival jitter (RFC 3550 §A.8), between 20 and 300 ms. Playback
//!   starts once that much is buffered.
//! - **Running dry.** When the next frame hasn't arrived and nothing after it
//!   has either, it is probably just late: a frame is concealed *without*
//!   moving the playhead, which adds 20 ms of delay (NetEQ's "expand"). That
//!   is how the delay grows when the network gets worse, and it gives the
//!   next packet time to arrive.
//! - **Loss.** A frame that is missing while later ones have arrived is
//!   lost: rebuilt from the FEC in the packet after it if that's there,
//!   concealed by Opus otherwise.
//! - **Too much delay.** When more than the target plus three frames has
//!   piled up (a burst after a stall, or a sender clock running fast), a
//!   frame is dropped to bring the delay back down.
//! - **Silence.** After 200 ms of running dry, playback pauses and
//!   rebuffers rather than inventing sound.
//! - **DTX.** A sender with discontinuous transmission (livekit-client's
//!   default, so Element Call's) stops sending while its speaker is quiet,
//!   bar a 1–2 byte packet every 400 ms. After one of those, a missing frame
//!   isn't late: Opus plays comfort noise and the playhead keeps time, so
//!   speech resuming lands where it should instead of after a rebuffer.
//!
//! Time comes in as an argument everywhere, so a whole call's worth of
//! network can be simulated in a test.
//!
//! Not yet: time-stretching (NetEQ's accelerate/expand), which would change
//! the delay without dropping or inventing whole frames.

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use super::{
    FRAME, FRAME_DURATION, SAMPLE_RATE,
    codec::{CodecError, Decoder},
};

const MIN_TARGET: Duration = FRAME_DURATION;
const MAX_TARGET: Duration = Duration::from_millis(300);
/// How much past the target is tolerated before frames are dropped.
const SLACK: Duration = Duration::from_millis(60);
/// Running dry for longer than this (200 ms) is inventing sound: rebuffer.
const MAX_STRETCHED: u32 = 10;
/// A forward RTP gap this large (200 ms) means the sender muted/paused or
/// the SFU resynced timestamps: snap to the new stream instead of concealing.
const MAX_GAP: u64 = MAX_STRETCHED as u64 * FRAME_U64;
/// A backward RTP jump larger than this (2 s) is a timestamp reset from the
/// SFU or sender, not a late packet.
const MAX_BACKWARD_LATE: u64 = 2 * SAMPLE_RATE as u64;
/// An Opus packet this small carries no audio: the sender is in DTX.
const DTX_MAX_LEN: usize = 2;
/// DTX sends a packet every 400 ms; a second without one, the sender is gone.
const MAX_SILENT: u32 = 50;
const FRAME_U64: u64 = FRAME as u64;

/// What came out of one [`JitterBuffer::pop`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Played {
    /// Waiting for enough audio to start (or restart): the frame is silence.
    Buffering,
    /// A real frame.
    Decoded,
    /// The frame was lost and rebuilt from the next packet's FEC.
    Recovered,
    /// The frame was lost and invented by packet-loss concealment.
    Concealed,
    /// Nothing had arrived yet: a frame was invented and the playhead held,
    /// adding 20 ms of delay.
    Stretched,
    /// The sender is in DTX: comfort noise, on time.
    Silent,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JitterStats {
    pub received: u64,
    pub decoded: u64,
    pub recovered: u64,
    pub concealed: u64,
    /// Frames invented while waiting for late packets (each adds 20 ms).
    pub stretched: u64,
    /// Arrived after their time had already been played (or concealed).
    pub late: u64,
    pub duplicates: u64,
    /// Thrown away to bring the delay down.
    pub dropped: u64,
    /// Times playback stopped to rebuffer.
    pub rebuffers: u64,
    /// Frames of comfort noise while the sender was in DTX.
    pub silent: u64,
}

pub struct JitterBuffer {
    decoder: Decoder,
    /// Packets by RTP time (48 kHz samples).
    packets: BTreeMap<u64, Vec<u8>>,
    /// The RTP time of the next frame to play, once playing.
    next: Option<u64>,
    /// RFC 3550 interarrival jitter, in seconds.
    jitter: f64,
    /// The newest packet's arrival time and RTP time.
    last_arrival: Option<(Instant, u64)>,
    stretched_in_a_row: u32,
    /// The last packet played was a DTX one: gaps are silence, not lateness.
    in_dtx: bool,
    silent_in_a_row: u32,
    stats: JitterStats,
}

impl JitterBuffer {
    pub fn new() -> Result<JitterBuffer, CodecError> {
        Ok(JitterBuffer {
            decoder: Decoder::new()?,
            packets: BTreeMap::new(),
            next: None,
            jitter: 0.0,
            last_arrival: None,
            stretched_in_a_row: 0,
            in_dtx: false,
            silent_in_a_row: 0,
            stats: JitterStats::default(),
        })
    }

    pub fn stats(&self) -> JitterStats {
        self.stats
    }

    /// The delay the buffer is aiming for.
    pub fn target_delay(&self) -> Duration {
        let target = FRAME_DURATION.as_secs_f64() + 3.0 * self.jitter;
        Duration::from_secs_f64(target).clamp(MIN_TARGET, MAX_TARGET)
    }

    /// How much audio is waiting, counted from the next frame to play.
    pub fn buffered(&self) -> Duration {
        let (Some(&first), Some(&last)) = (self.packets.keys().next(), self.packets.keys().next_back()) else {
            return Duration::ZERO;
        };
        let start = self.next.unwrap_or(first);
        if last < start {
            return Duration::ZERO;
        }
        samples_to_duration(last - start + FRAME_U64)
    }

    /// A packet arrived. `rtp_time` counts samples at 48 kHz.
    pub fn push(&mut self, rtp_time: u64, packet: Vec<u8>, now: Instant) {
        self.stats.received += 1;
        if let Some(next) = self.next
            && rtp_time < next
        {
            if next - rtp_time > MAX_BACKWARD_LATE {
                // RTP timestamp jumped backwards (e.g. SFU resync after mute/unmute):
                // reset the playhead so we don't drop every future packet as late.
                self.next = None;
                self.packets.clear();
                self.last_arrival = None;
                self.in_dtx = false;
                self.stretched_in_a_row = 0;
                self.silent_in_a_row = 0;
                self.stats.rebuffers += 1;
            } else {
                self.stats.late += 1;
                return;
            }
        }
        if self.packets.contains_key(&rtp_time) {
            self.stats.duplicates += 1;
            return;
        }

        // RFC 3550 §A.8, on packets newer than any seen: how much the
        // spacing of arrivals differs from the spacing of RTP times.
        match self.last_arrival {
            Some((then, last_rtp)) if rtp_time > last_rtp => {
                let arrival = now.saturating_duration_since(then).as_secs_f64();
                let sent = (rtp_time - last_rtp) as f64 / SAMPLE_RATE as f64;
                let d = (arrival - sent).abs();
                self.jitter += (d - self.jitter) / 16.0;
                self.last_arrival = Some((now, rtp_time));
            }
            None => self.last_arrival = Some((now, rtp_time)),
            _ => {}
        }

        self.packets.insert(rtp_time, packet);
    }

    /// The next 20 ms of this speaker, on the audio device's clock.
    pub fn pop(&mut self, out: &mut [f32; FRAME]) -> Result<Played, CodecError> {
        let Some(mut next) = self.next else {
            // Not playing: start once the target delay is buffered.
            if self.buffered() >= self.target_delay() {
                self.next = self.packets.keys().next().copied();
                return self.pop(out);
            }
            out.fill(0.0);
            return Ok(Played::Buffering);
        };

        // If the earliest queued packet jumped far ahead (e.g. after a brief
        // mute/PTT pause or SFU timestamp resync), snap to it rather than
        // concealing through a dead gap.
        // A sender in DTX leaves ~400 ms between packets, which shows up here
        // as a gap about as long as the target delay: with a deep buffer
        // (up to MAX_TARGET) that's normal, so only a gap past it counts.
        let max_gap = MAX_GAP.max((self.target_delay() + SLACK).as_micros() as u64 * u64::from(SAMPLE_RATE) / 1_000_000);
        if let Some(&first) = self.packets.keys().next()
            && first.saturating_sub(next) >= max_gap
        {
            self.stats.rebuffers += 1;
            self.next = None;
            self.stretched_in_a_row = 0;
            self.in_dtx = false;
            self.silent_in_a_row = 0;
            return self.pop(out);
        }

        // We've been holding the playhead (stretching) and audio has come
        // back further on, out of step with the old timestamps: the sender
        // or the SFU restarted its RTP clock (a PTT release, mute/unmute).
        // Those missing timestamps were never sent, and the stretch already
        // spent the time, so pick up at the new audio rather than conceal
        // through the gap, which would only invent sound and add delay.
        // Frames lost on the same clock stay a whole number of frames apart
        // and are still filled (FEC or concealment) below.
        if self.stretched_in_a_row > 0
            && let Some(&first) = self.packets.keys().next()
            && first >= next + FRAME_U64
            && (first - next) % FRAME_U64 != 0
        {
            next = first;
        }

        // Too much waiting: skip a frame to bring the delay back down.
        if self.buffered() > self.target_delay() + SLACK
            && let Some(&ts) = self.packets.range(next..next + FRAME_U64).next().map(|(k, _)| k)
        {
            self.packets.remove(&ts);
            self.stats.dropped += 1;
            next = ts + FRAME_U64;
        }

        // Match any packet in the current 20 ms frame window `[next, next + FRAME_U64)`
        // rather than requiring exact equality with `next`. LiveKit's SFU can shift
        // RTP timestamp phase by a non-multiple of 960 samples after mute/unmute;
        // snapping `next` to `ts + FRAME_U64` re-locks immediately instead of
        // concealing forever.
        let current_ts = self.packets.range(next..next + FRAME_U64).next().map(|(&k, _)| k);
        let next_window_ts = self.packets.range(next + FRAME_U64..next + 2 * FRAME_U64).next().map(|(&k, _)| k);
        let ahead = self.packets.range(next + FRAME_U64..).next().is_some();

        let (played, advance_to) = if let Some(ts) = current_ts {
            let packet = self.packets.remove(&ts).unwrap();
            self.decoder.decode(&packet, out)?;
            self.stats.decoded += 1;
            self.in_dtx = packet.len() <= DTX_MAX_LEN;
            self.silent_in_a_row = 0;
            (Played::Decoded, ts + FRAME_U64)
        } else if self.in_dtx && self.silent_in_a_row < MAX_SILENT {
            // The sender is quiet and said so: comfort noise, on time.
            self.decoder.conceal(out)?;
            self.stats.silent += 1;
            self.silent_in_a_row += 1;
            (Played::Silent, next + FRAME_U64)
        } else if let Some(following_ts) = next_window_ts {
            let following = &self.packets[&following_ts];
            self.decoder.recover(following, out)?;
            self.stats.recovered += 1;
            (Played::Recovered, following_ts)
        } else if ahead {
            // Later frames are here and this one isn't: it's lost.
            self.decoder.conceal(out)?;
            self.stats.concealed += 1;
            (Played::Concealed, next + FRAME_U64)
        } else if self.stretched_in_a_row >= MAX_STRETCHED || self.in_dtx {
            // Nothing for 200 ms: the speaker stopped or the path is gone.
            // Stop inventing sound and wait for real audio again.
            self.stats.rebuffers += 1;
            self.next = None;
            self.stretched_in_a_row = 0;
            self.in_dtx = false;
            self.silent_in_a_row = 0;
            self.packets.clear();
            out.fill(0.0);
            return Ok(Played::Buffering);
        } else {
            // Running dry: the frame is probably late. Hold the playhead.
            self.decoder.conceal(out)?;
            self.stats.stretched += 1;
            self.stretched_in_a_row += 1;
            self.next = Some(next);
            return Ok(Played::Stretched);
        };

        self.stretched_in_a_row = 0;
        self.next = Some(advance_to);
        // Anything older than what's next will never play.
        self.packets = self.packets.split_off(&advance_to);
        Ok(played)
    }
}

fn samples_to_duration(samples: u64) -> Duration {
    Duration::from_secs_f64(samples as f64 / SAMPLE_RATE as f64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::codec::Encoder;

    /// A deterministic network: per-packet delay and loss from a seeded LCG.
    struct Network {
        state: u64,
    }

    impl Network {
        fn new(seed: u64) -> Network {
            Network { state: seed }
        }
        fn uniform(&mut self) -> f64 {
            self.state = self.state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.state >> 11) as f64 / (1u64 << 53) as f64
        }
    }

    struct Outcome {
        stats: JitterStats,
        /// How strongly the played audio is 440 Hz: its energy there over the
        /// strongest of its neighbours. Concealment's small phase jumps barely
        /// touch this, where they would fool a zero-crossing count.
        purity: f64,
        rms: f64,
        max_delay: Duration,
        buffering_after_start: usize,
    }

    /// Goertzel: the signal's power at one frequency.
    fn power_at(samples: &[f32], hz: f64) -> f64 {
        let w = std::f64::consts::TAU * hz / SAMPLE_RATE as f64;
        let coeff = 2.0 * w.cos();
        let (mut s1, mut s2) = (0.0, 0.0);
        for &x in samples {
            let s0 = x as f64 + coeff * s1 - s2;
            s2 = s1;
            s1 = s0;
        }
        s1 * s1 + s2 * s2 - coeff * s1 * s2
    }

    /// Send `seconds` of a 440 Hz tone across a simulated network and play
    /// it out on a 20 ms clock.
    fn simulate(seconds: u32, base_delay_ms: f64, jitter_ms: f64, loss: f64, seed: u64) -> Outcome {
        let mut encoder = Encoder::new().unwrap();
        let mut buffer = JitterBuffer::new().unwrap();
        let mut net = Network::new(seed);
        let start = Instant::now();
        let frames = (seconds * 50) as u64;

        // Every packet's arrival, then delivered in arrival order.
        let mut arrivals = Vec::new();
        for i in 0..frames {
            let pcm: [f32; FRAME] = std::array::from_fn(|n| {
                let t = ((i * FRAME_U64 + n as u64) % SAMPLE_RATE as u64) as f64 / SAMPLE_RATE as f64;
                ((t * 440.0 * std::f64::consts::TAU).sin() * 0.25) as f32
            });
            let packet = encoder.encode(&pcm).unwrap();
            if net.uniform() < loss {
                continue;
            }
            let sent = Duration::from_millis(i * 20);
            let delay = base_delay_ms + net.uniform() * jitter_ms;
            arrivals.push((sent + Duration::from_secs_f64(delay / 1000.0), i * FRAME_U64, packet));
        }
        arrivals.sort_by_key(|a| a.0);

        let mut out = [0f32; FRAME];
        let mut played = Vec::new();
        let mut started = false;
        let mut buffering_after_start = 0;
        let mut max_delay = Duration::ZERO;
        let mut next_arrival = 0;
        // The device clock: a pull every 20 ms, until the stream has played out.
        for tick in 0u64.. {
            if next_arrival == arrivals.len() && buffer.buffered() == Duration::ZERO {
                break;
            }
            let now = Duration::from_millis(tick * 20);
            while next_arrival < arrivals.len() && arrivals[next_arrival].0 <= now {
                let (at, rtp, packet) = arrivals[next_arrival].clone();
                buffer.push(rtp, packet, start + at);
                next_arrival += 1;
            }
            match buffer.pop(&mut out).unwrap() {
                Played::Buffering if started => buffering_after_start += 1,
                Played::Buffering => {}
                _ => {
                    started = true;
                    played.extend_from_slice(&out);
                }
            }
            if started {
                max_delay = max_delay.max(buffer.buffered());
            }
        }

        // Judge the middle: skip the decoder's ramp-up and the tail.
        let middle = &played[played.len() / 4..played.len() * 3 / 4];
        let tone = power_at(middle, 440.0);
        let neighbours = [330.0, 400.0, 480.0, 550.0, 880.0].map(|f| power_at(middle, f));
        let purity = tone / neighbours.iter().cloned().fold(f64::MIN_POSITIVE, f64::max);
        let rms = (middle.iter().map(|s| (*s as f64).powi(2)).sum::<f64>() / middle.len() as f64).sqrt();
        Outcome { stats: buffer.stats(), purity, rms, max_delay, buffering_after_start }
    }

    #[test]
    fn a_clean_network_plays_every_frame_with_minimal_delay() {
        let o = simulate(5, 30.0, 0.0, 0.0, 1);
        assert_eq!(o.stats.decoded, 250);
        assert_eq!((o.stats.concealed, o.stats.recovered, o.stats.late, o.stats.dropped), (0, 0, 0, 0), "{:?}", o.stats);
        assert!(o.purity > 100.0, "not a clean 440 Hz: purity {:.0}", o.purity);
        assert!(o.max_delay <= Duration::from_millis(60), "{:?}", o.max_delay);
    }

    #[test]
    fn jitter_raises_the_delay_instead_of_breaking_up() {
        // Up to 80 ms of jitter: packets reorder and bunch.
        let o = simulate(10, 30.0, 80.0, 0.0, 2);
        assert!(o.purity > 100.0, "not a clean 440 Hz: purity {:.0}", o.purity);
        // The delay grows to cover the jitter: almost nothing arrives too
        // late to play, and nothing that arrived is wasted on the way there.
        assert!(o.stats.late <= 5, "{:?}", o.stats);
        assert!(o.stats.decoded >= 490, "{:?}", o.stats);
        assert_eq!(o.buffering_after_start, 0, "it never stalls");
        assert!(o.max_delay <= Duration::from_millis(300), "{:?}", o.max_delay);
    }

    /// The Phase 2 exit bar, as the call test applies it: 20 ms plus up to
    /// 80 ms (packets reorder) and 5% loss, for half a minute.
    #[test]
    fn five_percent_loss_with_80_ms_of_jitter() {
        let o = simulate(30, 20.0, 80.0, 0.05, 4);
        eprintln!("5% + 80 ms: {:?}, purity {:.0}, max delay {:?}, stalls {}", o.stats, o.purity, o.max_delay, o.buffering_after_start);
        assert_eq!(o.buffering_after_start, 0, "it never stalls: {:?}", o.stats);
        assert!(o.stats.dropped < 15 && o.stats.stretched < 15, "it thrashes: {:?}", o.stats);
        assert!(o.purity > 30.0, "purity {:.0}", o.purity);
    }

    #[test]
    fn loss_is_rebuilt_or_concealed_and_the_tone_survives() {
        let o = simulate(10, 30.0, 10.0, 0.05, 3);
        let lost = 500 - o.stats.received;
        assert!(lost > 10, "the network should have lost some: {lost}");
        assert_eq!(o.stats.recovered + o.stats.concealed, lost, "every lost frame is filled: {:?}", o.stats);
        assert!(o.stats.recovered > 0, "FEC rebuilds some: {:?}", o.stats);
        assert!(o.purity > 30.0, "not a 440 Hz tone any more: purity {:.0}", o.purity);
        eprintln!("5% loss: {:?}, purity {:.0}, rms {:.3}", o.stats, o.purity, o.rms);
        // 0.25 amplitude sine: RMS ~0.177. Concealment keeps it close.
        assert!(o.rms > 0.14, "{}", o.rms);
        assert_eq!(o.buffering_after_start, 0, "once started, a frame every tick");
    }

    #[test]
    fn duplicates_and_late_packets_are_ignored() {
        let mut encoder = Encoder::new().unwrap();
        let mut buffer = JitterBuffer::new().unwrap();
        let now = Instant::now();
        let packet = |encoder: &mut Encoder| encoder.encode(&[0.1; FRAME]).unwrap();
        let p0 = packet(&mut encoder);
        buffer.push(0, p0.clone(), now);
        buffer.push(0, p0, now);
        assert_eq!(buffer.stats().duplicates, 1);

        let mut out = [0f32; FRAME];
        assert_eq!(buffer.pop(&mut out).unwrap(), Played::Decoded);
        // Frame 0 has played: another copy of it is late, not a duplicate.
        buffer.push(0, packet(&mut encoder), now);
        assert_eq!(buffer.stats().late, 1);
    }

    #[test]
    fn a_long_silence_rebuffers_instead_of_inventing_sound() {
        let mut encoder = Encoder::new().unwrap();
        let mut buffer = JitterBuffer::new().unwrap();
        let now = Instant::now();
        for i in 0..5u64 {
            buffer.push(i * FRAME_U64, encoder.encode(&[0.1; FRAME]).unwrap(), now + Duration::from_millis(i * 20));
        }
        let mut out = [0f32; FRAME];
        let mut kinds = Vec::new();
        for _ in 0..20 {
            kinds.push(buffer.pop(&mut out).unwrap());
        }
        let stretched = kinds.iter().filter(|k| **k == Played::Stretched).count();
        assert_eq!(stretched as u32, MAX_STRETCHED, "{kinds:?}");
        assert_eq!(*kinds.last().unwrap(), Played::Buffering);
        assert_eq!(buffer.stats().rebuffers, 1);
    }

    /// Speech, two seconds of DTX (a 1-byte packet every 400 ms, as WebRTC
    /// sends), speech again: the gap plays as silence on time, with no
    /// stretching, rebuffering or dropping, and the speech after it is clean.
    #[test]
    fn dtx_silence_keeps_time_and_speech_resumes_cleanly() {
        let mut encoder = Encoder::new().unwrap();
        let mut buffer = JitterBuffer::new().unwrap();
        let start = Instant::now();
        let tone = |i: u64| -> [f32; FRAME] {
            std::array::from_fn(|n| {
                let t = ((i * FRAME_U64 + n as u64) % SAMPLE_RATE as u64) as f64 / SAMPLE_RATE as f64;
                ((t * 440.0 * std::f64::consts::TAU).sin() * 0.25) as f32
            })
        };
        // The TOC byte of a real packet, alone: a DTX frame.
        let dtx = vec![encoder.encode(&tone(0)).unwrap()[0] & !0x03];
        let mut out = [0f32; FRAME];
        let mut kinds = Vec::new();
        let mut resumed = Vec::new();
        // 1 s speech, 2 s DTX, 1 s speech; 30 ms on the wire, a pull every 20 ms.
        for i in 0..200u64 {
            let packet = match i {
                50..150 if (i - 50) % 20 == 0 => Some(dtx.clone()),
                50..150 => None,
                _ => Some(encoder.encode(&tone(i)).unwrap()),
            };
            if let Some(packet) = packet {
                buffer.push(i * FRAME_U64, packet, start + Duration::from_millis(i * 20 + 30));
            }
            let kind = buffer.pop(&mut out).unwrap();
            kinds.push(kind);
            if i >= 170 {
                resumed.extend_from_slice(&out);
            }
        }
        let s = buffer.stats();
        assert_eq!((s.stretched, s.rebuffers, s.dropped, s.concealed), (0, 0, 0, 0), "{s:?}");
        assert!(s.silent >= 90, "the gap plays as silence: {s:?}");
        let purity = power_at(&resumed, 440.0) / [330.0, 400.0, 480.0, 550.0].map(|f| power_at(&resumed, f)).into_iter().fold(f64::MIN_POSITIVE, f64::max);
        assert!(purity > 100.0, "speech after DTX isn't clean: purity {purity:.0}");
        // On time: the frame played at the last tick is the one sent then,
        // less the start-up delay, with no stretch added in the gap.
        assert!(buffer.buffered() <= Duration::from_millis(60), "{:?}", buffer.buffered());
    }

    #[test]
    fn a_burst_after_a_stall_is_trimmed_back_to_the_target() {
        let mut encoder = Encoder::new().unwrap();
        let mut buffer = JitterBuffer::new().unwrap();
        let start = Instant::now();
        let mut out = [0f32; FRAME];
        // Steady for a second...
        for i in 0..50u64 {
            buffer.push(i * FRAME_U64, encoder.encode(&[0.1; FRAME]).unwrap(), start + Duration::from_millis(i * 20 + 20));
            buffer.pop(&mut out).unwrap();
        }
        // ...then 400 ms of packets land at once.
        let burst = start + Duration::from_millis(1100);
        for i in 50..70u64 {
            buffer.push(i * FRAME_U64, encoder.encode(&[0.1; FRAME]).unwrap(), burst);
        }
        let before = buffer.buffered();
        for _ in 0..15 {
            buffer.pop(&mut out).unwrap();
        }
        assert!(buffer.stats().dropped > 0, "{:?}", buffer.stats());
        assert!(buffer.buffered() < before, "{:?} -> {:?}", before, buffer.buffered());
        assert!(buffer.buffered() <= buffer.target_delay() + SLACK + FRAME_DURATION, "{:?}", buffer.buffered());
    }

    #[test]
    fn phase_shifted_rtp_after_mute_unmute_keeps_decoding() {
        let mut encoder = Encoder::new().unwrap();
        let mut buffer = JitterBuffer::new().unwrap();
        let start = Instant::now();
        let mut out = [0f32; FRAME];
        // Normal speech for 20 frames.
        for i in 0..20u64 {
            buffer.push(i * FRAME_U64, encoder.encode(&[0.2; FRAME]).unwrap(), start + Duration::from_millis(i * 20));
            assert_eq!(buffer.pop(&mut out).unwrap(), Played::Decoded);
        }
        // Brief mute/PTT release (3 frames, < MAX_STRETCHED), then resume with
        // an SFU-resynced timestamp that is NOT a multiple of 960 (+137 samples).
        for _ in 0..3 {
            assert_eq!(buffer.pop(&mut out).unwrap(), Played::Stretched);
        }
        let base = 23 * FRAME_U64 + 137;
        let mut decoded_after = 0;
        for i in 0..20u64 {
            buffer.push(base + i * FRAME_U64, encoder.encode(&[0.2; FRAME]).unwrap(), start + Duration::from_millis((23 + i) * 20));
            if buffer.pop(&mut out).unwrap() == Played::Decoded {
                decoded_after += 1;
            }
        }
        assert!(decoded_after >= 18, "expected phase-shifted stream to decode, got {decoded_after} ({:?})", buffer.stats());
    }

    #[test]
    fn backward_rtp_jump_resets_instead_of_dropping_all_packets() {
        let mut encoder = Encoder::new().unwrap();
        let mut buffer = JitterBuffer::new().unwrap();
        let start = Instant::now();
        let mut out = [0f32; FRAME];
        let high_base = 10 * SAMPLE_RATE as u64;
        for i in 0..5u64 {
            buffer.push(high_base + i * FRAME_U64, encoder.encode(&[0.2; FRAME]).unwrap(), start + Duration::from_millis(i * 20));
            assert_eq!(buffer.pop(&mut out).unwrap(), Played::Decoded);
        }
        // Timestamp resets back to 0 (> 2 s backwards).
        let mut decoded_after = 0;
        for i in 0..10u64 {
            buffer.push(i * FRAME_U64, encoder.encode(&[0.2; FRAME]).unwrap(), start + Duration::from_millis((5 + i) * 20));
            if buffer.pop(&mut out).unwrap() == Played::Decoded {
                decoded_after += 1;
            }
        }
        assert!(decoded_after >= 8, "expected backward reset to recover, got {decoded_after} ({:?})", buffer.stats());
    }
}
