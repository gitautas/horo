//! Two call engines in one LiveKit room: what goes into Alice's
//! [`Microphone`] has to come out of Bob's [`Speaker`], through the gate,
//! Opus, the SFU, the jitter buffer and the mixer.
//!
//! ```sh
//! scripts/test-livekit/start.sh
//! HORO_TEST_LIVEKIT=ws://127.0.0.1:7880 cargo test -p horo-rtc --test engine
//! ```

use std::{
    net::{IpAddr, Ipv4Addr},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use horo_rtc::call::{Call, CallEvent, CallOptions, Joined, Network, View};
use horo_rtc::{
    PeerConfig,
    audio::{FRAME, SAMPLE_RATE},
};
use tokio::sync::mpsc;

const KEY: &str = "devkey";
const DEV_SECRET: &str = "secret";
const TONE_HZ: f64 = 440.0;

fn server() -> Option<String> {
    match std::env::var("HORO_TEST_LIVEKIT") {
        Ok(url) if !url.is_empty() => Some(url),
        _ if std::env::var_os("CI").is_some() => panic!("HORO_TEST_LIVEKIT must be set in CI (see scripts/test-livekit)"),
        _ => {
            eprintln!("HORO_TEST_LIVEKIT not set; skipping");
            None
        }
    }
}

fn token(identity: &str, room: &str) -> String {
    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Grant<'a> {
        room: &'a str,
        room_join: bool,
        can_publish: bool,
        can_subscribe: bool,
    }
    #[derive(serde::Serialize)]
    struct Claims<'a> {
        iss: &'a str,
        sub: &'a str,
        nbf: u64,
        exp: u64,
        video: Grant<'a>,
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    let claims = Claims {
        iss: KEY,
        sub: identity,
        nbf: now - 10,
        exp: now + 600,
        video: Grant { room, room_join: true, can_publish: true, can_subscribe: true },
    };
    jsonwebtoken::encode(&Default::default(), &claims, &jsonwebtoken::EncodingKey::from_secret(DEV_SECRET.as_bytes())).unwrap()
}

fn loopback() -> Network {
    Arc::new(|name, _| PeerConfig { host_addresses: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)], ice_tcp: false, ..PeerConfig::default_for(name) })
}

fn options() -> CallOptions {
    CallOptions { network: loopback(), ..Default::default() }
}
// (`loopback` gathers on 127.0.0.1 each time it's asked: a restart gets new
// ports, as a network switch would get new addresses.)

/// Goertzel power at one frequency.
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

/// How much the tone stands out from its neighbours.
fn purity(samples: &[f32]) -> f64 {
    let tone = power_at(samples, TONE_HZ);
    let others = [0.8, 0.9, 1.1, 1.25].map(|k| power_at(samples, TONE_HZ * k));
    tone / others.into_iter().fold(f64::MIN_POSITIVE, f64::max)
}

fn rms(samples: &[f32]) -> f64 {
    (samples.iter().map(|&s| (s as f64).powi(2)).sum::<f64>() / samples.len().max(1) as f64).sqrt()
}

async fn wait_for<T>(events: &mut mpsc::UnboundedReceiver<CallEvent>, what: &str, mut check: impl FnMut(&CallEvent) -> Option<T>) -> T {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
            .unwrap_or_else(|| panic!("events ended waiting for {what}"));
        if let CallEvent::Ended(reason) = &event {
            panic!("call ended waiting for {what}: {reason}");
        }
        if let Some(found) = check(&event) {
            return found;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn what_alice_says_bob_hears_until_she_mutes() {
    let Some(url) = server() else { return };
    let room = format!("engine-{:x}", SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos());

    let Joined { call: bob, microphone: _, speaker: mut bob_speaker, events: mut bob_events, .. } =
        Call::connect(&url, &token("bob", &room), options()).await.expect("bob joins");
    let Joined { call: alice, microphone: mut alice_mic, speaker: _, events: mut alice_events, .. } =
        Call::connect(&url, &token("alice", &room), options()).await.expect("alice joins");
    assert_eq!((alice.identity.as_str(), bob.identity.as_str()), ("alice", "bob"));

    wait_for(&mut bob_events, "bob to see alice", |e| match e {
        CallEvent::Participants(p) if p.iter().any(|p| p.identity == "alice") => Some(()),
        _ => None,
    })
    .await;
    wait_for(&mut alice_events, "alice's media", |e| (*e == CallEvent::Connected).then_some(())).await;

    // A real-time 20 ms clock: Alice's tone in, Bob's mix out.
    let started = Instant::now();
    let mut clock = tokio::time::interval(Duration::from_millis(20));
    let mut sent = 0u64;
    let mut heard: Vec<f32> = Vec::new();
    let mut first_sound = None;
    let mut frame = [0f32; FRAME];
    let mut muted_at = None;
    let mut after_mute: Vec<f32> = Vec::new();
    while started.elapsed() < Duration::from_secs(12) {
        clock.tick().await;
        for (i, s) in frame.iter_mut().enumerate() {
            let t = ((sent + i as u64) % SAMPLE_RATE as u64) as f64 / SAMPLE_RATE as f64;
            *s = ((t * TONE_HZ * std::f64::consts::TAU).sin() * 0.25) as f32;
        }
        sent += FRAME as u64;
        alice_mic.push(&frame);

        bob_speaker.pull(&mut frame);
        match muted_at {
            None => {
                if first_sound.is_none() && rms(&frame) > 0.05 {
                    first_sound = Some(started.elapsed());
                }
                if first_sound.is_some() {
                    heard.extend_from_slice(&frame);
                }
                // Two seconds of sound, then mute.
                if heard.len() >= 2 * SAMPLE_RATE as usize {
                    alice.set_muted(true);
                    muted_at = Some(Instant::now());
                }
            }
            // Past the jitter buffer's tail and the idle cut-off.
            Some(at) if at.elapsed() > Duration::from_millis(1500) => {
                after_mute.extend_from_slice(&frame);
                if after_mute.len() >= SAMPLE_RATE as usize {
                    break;
                }
            }
            Some(_) => {}
        }
        // Drain what the UI would show; the level has to move.
        while let Ok(event) = alice_events.try_recv() {
            if let CallEvent::Ended(reason) = event {
                panic!("alice's call ended: {reason}");
            }
        }
    }

    let first_sound = first_sound.expect("bob never heard anything");
    let tail = &heard[heard.len() / 2..];
    let (purity, level) = (purity(tail), rms(tail));
    eprintln!("first sound after {first_sound:?}; tone purity {purity:.0}, rms {level:.3}; after mute rms {:.4}", rms(&after_mute));
    assert!(purity > 100.0, "bob heard something other than the tone (purity {purity:.1})");
    // A sine of amplitude 0.25 has an RMS of ~0.177; Opus keeps it close.
    assert!((0.12..0.25).contains(&level), "tone at the wrong level: {level:.3}");
    assert!(first_sound < Duration::from_secs(4), "first sound after {first_sound:?}");
    assert!(after_mute.len() >= SAMPLE_RATE as usize, "the run ended before a second after muting");
    assert!(rms(&after_mute) < 0.001, "still hear alice after she muted: {:.4}", rms(&after_mute));

    alice.leave().await;
    wait_for(&mut bob_events, "bob to see alice go", |e| match e {
        CallEvent::Participants(p) if p.is_empty() => Some(()),
        _ => None,
    })
    .await;
    bob.leave().await;
}

/// Alice sends the tone and Bob listens, on a real-time 20 ms clock, for
/// `seconds`; `at` runs `action` once that far in. Returns Bob's level in
/// every 100 ms and both sides' events, with when they came.
async fn run_call(
    alice: &mut Joined,
    bob: &mut Joined,
    seconds: f64,
    at: f64,
    action: impl FnOnce(&Call, &Call),
) -> (Vec<f64>, Vec<(f64, CallEvent)>, Vec<(f64, CallEvent)>) {
    run_call_with_camera(alice, bob, seconds, at, action, |_, _, _| {}).await
}

/// [`run_call`], with `each_tick` also run every 20 ms (Alice's camera, and
/// what Bob sees of it).
async fn run_call_with_camera(
    alice: &mut Joined,
    bob: &mut Joined,
    seconds: f64,
    at: f64,
    action: impl FnOnce(&Call, &Call),
    mut each_tick: impl FnMut(f64, &mut Joined, &mut Joined),
) -> (Vec<f64>, Vec<(f64, CallEvent)>, Vec<(f64, CallEvent)>) {
    let started = Instant::now();
    let mut clock = tokio::time::interval(Duration::from_millis(20));
    let mut action = Some(action);
    let (mut sent, mut frame, mut window) = (0u64, [0f32; FRAME], Vec::new());
    let (mut levels, mut alice_events, mut bob_events) = (Vec::new(), Vec::new(), Vec::new());
    while started.elapsed().as_secs_f64() < seconds {
        clock.tick().await;
        let now = started.elapsed().as_secs_f64();
        if now >= at
            && let Some(action) = action.take()
        {
            action(&alice.call, &bob.call);
        }
        for (i, s) in frame.iter_mut().enumerate() {
            let t = ((sent + i as u64) % SAMPLE_RATE as u64) as f64 / SAMPLE_RATE as f64;
            *s = ((t * TONE_HZ * std::f64::consts::TAU).sin() * 0.25) as f32;
        }
        sent += FRAME as u64;
        alice.microphone.push(&frame);
        bob.speaker.pull(&mut frame);
        each_tick(now, alice, bob);
        window.extend_from_slice(&frame);
        if window.len() >= SAMPLE_RATE as usize / 10 {
            levels.push(rms(&window));
            window.clear();
        }
        for (events, out) in [(&mut alice.events, &mut alice_events), (&mut bob.events, &mut bob_events)] {
            while let Ok(event) = events.try_recv() {
                if !matches!(event, CallEvent::Level(_) | CallEvent::Speaking(_)) {
                    out.push((now, event));
                }
            }
        }
    }
    (levels, alice_events, bob_events)
}

/// Two engines in a fresh room, Bob hearing Alice before anything happens.
async fn pair(url: &str, name: &str) -> (Joined, Joined) {
    let room = format!("{name}-{:x}", SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos());
    let bob = Call::connect(url, &token("bob", &room), options()).await.expect("bob joins");
    let alice = Call::connect(url, &token("alice", &room), options()).await.expect("alice joins");
    (alice, bob)
}

/// When Bob heard the tone again after `from`, if he did: the start of the
/// first run of 300 ms at the tone's level.
fn back_at(levels: &[f64], from: f64) -> Option<f64> {
    let first = (from * 10.0) as usize;
    (first..levels.len().saturating_sub(3)).find(|&i| levels[i..i + 3].iter().all(|&l| l > 0.12)).map(|i| i as f64 / 10.0)
}

fn reconnected(events: &[(f64, CallEvent)]) -> Option<(f64, bool)> {
    events.iter().find_map(|(at, e)| match e {
        CallEvent::Reconnected { resumed } => Some((*at, *resumed)),
        _ => None,
    })
}

fn report(name: &str, levels: &[f64], alice: &[(f64, CallEvent)], bob: &[(f64, CallEvent)]) {
    let timeline: String = levels.iter().map(|&l| if l > 0.12 { '█' } else if l > 0.01 { '▄' } else { '·' }).collect();
    eprintln!("{name}: bob heard {timeline}");
    for (who, events) in [("alice", alice), ("bob", bob)] {
        for (at, e) in events {
            eprintln!("  {at:>5.2}s {who}: {e:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_senders_network_dies_and_the_call_comes_back() {
    let Some(url) = server() else { return };
    let (mut alice, mut bob) = pair(&url, "sever-sender").await;
    let (levels, alice_events, bob_events) = run_call(&mut alice, &mut bob, 22.0, 4.0, |alice, _| alice.sever()).await;
    report("sender severed at 4 s", &levels, &alice_events, &bob_events);
    assert!(back_at(&levels, 0.0).is_some_and(|t| t < 4.0), "bob never heard alice before the cut");
    let (at, resumed) = reconnected(&alice_events).expect("alice never reconnected");
    assert!(resumed, "alice should resume her session, not rejoin");
    let back = back_at(&levels, 4.5).expect("bob never heard alice again");
    eprintln!("alice reconnected at {at:.1}s; bob heard her again at {back:.1}s");
    assert!(back < 16.0, "back only at {back:.1}s");
    // A resumed session never left: Bob saw no one go.
    assert!(!bob_events.iter().any(|(at, e)| *at > 4.0 && matches!(e, CallEvent::Participants(p) if p.is_empty())), "bob saw alice leave");
    alice.call.leave().await;
    bob.call.leave().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_listeners_network_dies_and_the_call_comes_back() {
    let Some(url) = server() else { return };
    let (mut alice, mut bob) = pair(&url, "sever-listener").await;
    let (levels, alice_events, bob_events) = run_call(&mut alice, &mut bob, 22.0, 4.0, |_, bob| bob.sever()).await;
    report("listener severed at 4 s", &levels, &alice_events, &bob_events);
    reconnected(&bob_events).expect("bob never reconnected");
    let back = back_at(&levels, 4.5).expect("bob never heard alice again");
    assert!(back < 16.0, "back only at {back:.1}s");
    alice.call.leave().await;
    bob.call.leave().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_network_change_hint_restarts_with_barely_a_gap() {
    let Some(url) = server() else { return };
    let (mut alice, mut bob) = pair(&url, "hint").await;
    let (levels, alice_events, bob_events) = run_call(&mut alice, &mut bob, 12.0, 4.0, |alice, _| alice.reconnect()).await;
    report("network change hint at 4 s", &levels, &alice_events, &bob_events);
    let (at, resumed) = reconnected(&alice_events).expect("alice never reconnected");
    assert!(resumed);
    assert!(at < 7.0, "took until {at:.1}s");
    let quiet = levels[40..90].iter().filter(|&&l| l < 0.12).count();
    eprintln!("{} of 50 tenths below the tone's level after the hint", quiet);
    assert!(quiet <= 20, "{quiet} tenths of a second lost");
    alice.call.leave().await;
    bob.call.leave().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn lost_media_with_signalling_still_up_is_noticed_and_restored() {
    let Some(url) = server() else { return };
    let (mut alice, mut bob) = pair(&url, "sever-media").await;
    let (levels, alice_events, bob_events) = run_call(&mut alice, &mut bob, 25.0, 4.0, |alice, _| alice.sever_media()).await;
    report("sender's media severed at 4 s", &levels, &alice_events, &bob_events);
    let (at, resumed) = reconnected(&alice_events).expect("alice never reconnected");
    let back = back_at(&levels, 4.5).expect("bob never heard alice again");
    eprintln!("alice reconnected at {at:.1}s (resumed: {resumed}); bob heard her again at {back:.1}s");
    assert!(back < 20.0, "back only at {back:.1}s");
    alice.call.leave().await;
    bob.call.leave().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_beyond_resuming_rejoins() {
    let Some(url) = server() else { return };
    let (mut alice, mut bob) = pair(&url, "rejoin").await;
    let (levels, alice_events, bob_events) = run_call(&mut alice, &mut bob, 18.0, 4.0, |alice, _| alice.kill_publisher()).await;
    report("sender's publisher killed at 4 s", &levels, &alice_events, &bob_events);
    let (at, resumed) = reconnected(&alice_events).expect("alice never reconnected");
    assert!(!resumed, "a dead peer connection can't be resumed");
    let back = back_at(&levels, 4.5).expect("bob never heard alice again");
    eprintln!("alice rejoined at {at:.1}s; bob heard her again at {back:.1}s");
    assert!(back < 12.0, "back only at {back:.1}s");
    alice.call.leave().await;
    bob.call.leave().await;
}

/// Both ends behind a bad network: everything they receive loses `loss` and
/// waits 20 ms plus up to `jitter` (so packets reorder), each with its own
/// random sequence.
fn impaired(loss: f64, jitter: Duration, seed: u64) -> CallOptions {
    use horo_rtc::Impairment;
    let network: Network = Arc::new(move |name, _| {
        // Each peer connection its own sequence, stable across runs.
        let salt = name.bytes().fold(seed, |h, b| h.wrapping_mul(31).wrapping_add(b as u64));
        PeerConfig {
            host_addresses: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
            ice_tcp: false,
            impairment: Some(Impairment { loss, delay: Duration::from_millis(20), jitter, seed: salt }),
            ..PeerConfig::default_for(name)
        }
    });
    CallOptions { network, ..Default::default() }
}

/// The plan's Phase 2 exit bar: 5% loss and 80 ms jitter both ways. 30 s by
/// default; `HORO_SOAK_SECONDS=1800` for the half-hour soak.
#[tokio::test(flavor = "multi_thread")]
async fn a_lossy_jittery_network_keeps_the_voice() {
    let Some(url) = server() else { return };
    let seconds: f64 = std::env::var("HORO_SOAK_SECONDS").ok().and_then(|s| s.parse().ok()).unwrap_or(30.0);
    let room = format!("impaired-{:x}", SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos());
    let jitter = Duration::from_millis(80);
    let mut bob = Call::connect(&url, &token("bob", &room), impaired(0.05, jitter, 1)).await.expect("bob joins");
    let mut alice = Call::connect(&url, &token("alice", &room), impaired(0.05, jitter, 2)).await.expect("alice joins");

    let started = Instant::now();
    let (levels, alice_events, bob_events) = run_call(&mut alice, &mut bob, seconds, f64::MAX, |_, _| {}).await;
    let stats = bob.speaker.stats();
    let reconnects: Vec<_> = alice_events.iter().chain(&bob_events).filter(|(_, e)| matches!(e, CallEvent::Reconnecting { .. })).collect();
    // From 3 s on: past joining and the jitter buffer settling.
    let settled = &levels[30.min(levels.len())..];
    let heard = settled.iter().filter(|&&l| l > 0.12).count() as f64 / settled.len().max(1) as f64;
    let timeline: String = levels.iter().take(300).map(|&l| if l > 0.12 { '█' } else if l > 0.01 { '▄' } else { '·' }).collect();
    eprintln!("5% loss, 20–100 ms delay, {:.0} s: bob heard {timeline}", started.elapsed().as_secs_f64());
    eprintln!("  tone at level {:.1}% of the time after 3 s; reconnects {reconnects:?}", heard * 100.0);
    for (target, s) in &stats {
        eprintln!(
            "  bob's buffer: target {} ms, received {} decoded {} fec {} plc {} stretched {} late {} dropped {} rebuffers {}",
            target.as_millis(), s.received, s.decoded, s.recovered, s.concealed, s.stretched, s.late, s.dropped, s.rebuffers
        );
    }
    assert!(reconnects.is_empty(), "a bad network isn't a lost one: {reconnects:?}");
    assert!(heard > 0.95, "the tone was there only {:.1}% of the time", heard * 100.0);
    assert_eq!(stats.len(), 1, "one remote track");
    let s = stats[0].1;
    assert!(s.recovered > 0, "FEC rebuilt nothing at 5% loss: {s:?}");
    alice.call.leave().await;
    bob.call.leave().await;
}

/// Alice's camera at about 15 fps, and `seen` the newest picture Bob has
/// decoded of it and when.
fn camera<'a>(picture: &'a horo_rtc::video::Frame, seen: &'a mut (u64, f64)) -> impl FnMut(f64, &mut Joined, &mut Joined) + 'a {
    move |now, alice, bob| {
        if ((now * 50.0) as u64).is_multiple_of(3) {
            alice.camera.push(picture);
        }
        if let Some(p) = bob.screens.get("alice")
            && p.seq != seen.0
        {
            *seen = (p.seq, now);
        }
    }
}

/// Alice's app exits mid-call without leaving (as restarting into an update
/// did) and comes straight back under the same identity, while her old
/// session is still in the room. The server hands her new tracks to Bob on
/// the media lines her old ones had: Bob has to end up with one Alice he can
/// hear and see, and keep her once the server finally drops the old session.
#[tokio::test(flavor = "multi_thread")]
async fn coming_back_after_dying_without_leaving() {
    let Some(url) = server() else { return };
    #[cfg(feature = "cli")]
    let _ = tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::from_default_env()).with_test_writer().try_init();
    let room = format!("crash-rejoin-{:x}", SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos());
    let mut bob = Call::connect(&url, &token("bob", &room), options()).await.expect("bob joins");
    let mut alice = Call::connect(&url, &token("alice", &room), options()).await.expect("alice joins");

    let picture = horo_rtc::video::Frame::black(320, 180);

    let mut seen = (0, f64::MAX);
    let (levels, _, _) =
        run_call_with_camera(&mut alice, &mut bob, 6.0, 1.0, |alice, _| alice.set_camera(true), camera(&picture, &mut seen)).await;
    assert!(back_at(&levels, 0.0).is_some(), "bob never heard alice before she died");
    assert!(seen.1 < 6.0, "bob never saw alice before she died");

    let Joined { call, .. } = alice;
    call.crash();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let mut alice = Call::connect(&url, &token("alice", &room), options()).await.expect("alice comes back");

    // Long enough for the server to give up on the old session too.
    let mut seen = (seen.0, f64::MAX);
    let (levels, alice_events, bob_events) =
        run_call_with_camera(&mut alice, &mut bob, 40.0, 1.0, |alice, _| alice.set_camera(true), camera(&picture, &mut seen)).await;
    report("alice died and came back", &levels, &alice_events, &bob_events);
    let last_seen = bob_events
        .iter()
        .rev()
        .find_map(|(_, e)| match e {
            CallEvent::Participants(p) => Some(p.clone()),
            _ => None,
        })
        .expect("bob never saw the participants change");
    let alices: Vec<_> = last_seen.iter().filter(|p| p.identity == "alice").collect();
    assert_eq!(alices.len(), 1, "bob ends up seeing alice {} times: {last_seen:?}", alices.len());
    assert!(alices[0].camera, "bob doesn't know alice's camera is on: {last_seen:?}");
    let back = back_at(&levels, 0.0).expect("bob never heard the new alice");
    assert!(back < 10.0, "bob heard the new alice only at {back:.1}s");
    let late = levels.len().saturating_sub(50);
    assert!(levels[late..].iter().filter(|&&l| l > 0.12).count() > 40, "bob lost alice again later: {levels:?}");
    assert!(seen.1 > 38.0, "bob's last new picture of alice was at {:.1}s of 40", seen.1);
    alice.call.leave().await;
    bob.call.leave().await;
}

/// The camera turned on while the microphone's offer is still out: it has to
/// wait for the answer, not cross it (which failed the connection and forced
/// a rejoin).
#[tokio::test(flavor = "multi_thread")]
async fn a_camera_turned_on_while_joining_waits_its_turn() {
    let Some(url) = server() else { return };
    let room = format!("camera-early-{:x}", SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos());
    let mut bob = Call::connect(&url, &token("bob", &room), options()).await.expect("bob joins");
    let mut alice = Call::connect(&url, &token("alice", &room), options()).await.expect("alice joins");
    alice.call.set_camera(true);

    let picture = horo_rtc::video::Frame::black(320, 180);
    let mut seen = (0, f64::MAX);
    let (_, alice_events, bob_events) =
        run_call_with_camera(&mut alice, &mut bob, 8.0, f64::MAX, |_, _| {}, camera(&picture, &mut seen)).await;
    report("camera on while joining", &[], &alice_events, &bob_events);
    assert!(reconnected(&alice_events).is_none(), "alice had to reconnect: {alice_events:?}");
    assert!(seen.1 > 6.0, "bob's last new picture of alice was at {:.1}s of 8", seen.1);
    alice.call.leave().await;
    bob.call.leave().await;
}

/// Alice starts sharing her screen mid-call, with Bob already in: he has
/// to see it (the server's word on who watches must not leave it paused).
#[tokio::test(flavor = "multi_thread")]
async fn a_screen_shared_mid_call_is_seen() {
    let Some(url) = server() else { return };
    #[cfg(feature = "cli")]
    let _ = tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::from_default_env()).with_test_writer().try_init();
    let (mut alice, mut bob) = pair(&url, "screen-mid-call").await;
    let picture = horo_rtc::video::Frame::black(1280, 720);
    let key = horo_rtc::call::screen_key("alice");
    let mut seen = (0u64, f64::MAX, 0u32);
    let (_, alice_events, bob_events) = run_call_with_camera(
        &mut alice,
        &mut bob,
        10.0,
        2.0,
        |alice, _| alice.set_screen(true),
        |now, alice, bob| {
            if now >= 2.0 && ((now * 50.0) as u64).is_multiple_of(3) {
                alice.screen.push(&picture);
            }
            if let Some(p) = bob.screens.get(&key)
                && p.seq != seen.0
            {
                seen = (p.seq, now, seen.2 + 1);
            }
        },
    )
    .await;
    report("screen mid-call", &[], &alice_events, &bob_events);
    eprintln!("bob saw {} pictures of alice's screen, the last at {:.1}s", seen.2, seen.1);
    assert!(seen.2 > 10 && seen.1 > 8.0, "bob barely saw alice's screen: {seen:?}");
    alice.call.leave().await;
    bob.call.leave().await;
}

/// A shared screen Bob hasn't opened is neither received nor, with nobody
/// else watching, encoded; it comes when he opens it, stops when he closes
/// it, and comes again.
#[tokio::test(flavor = "multi_thread")]
async fn an_unopened_screen_is_not_sent() {
    let Some(url) = server() else { return };
    let room = format!("unopened-screen-{:x}", SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos());
    let mut bob = Call::connect(&url, &token("bob", &room), CallOptions { screens_on_request: true, ..options() }).await.expect("bob joins");
    let mut alice = Call::connect(&url, &token("alice", &room), options()).await.expect("alice joins");
    let picture = horo_rtc::video::Frame::black(1280, 720);
    let key = horo_rtc::call::screen_key("alice");
    // When Bob got each picture, and when Alice's screen was being encoded.
    let (mut seen, mut last, mut encoding) = (Vec::new(), 0, Vec::new());
    let mut step = 0;
    let (_, alice_events, bob_events) = run_call_with_camera(
        &mut alice,
        &mut bob,
        20.0,
        2.0,
        |alice, _| alice.set_screen(true),
        |now, alice, bob| {
            for (at, view) in [(8.0, View::Size(1920, 1080)), (12.0, View::Paused), (16.0, View::Size(1920, 1080))].into_iter().skip(step) {
                if now >= at {
                    bob.call.set_view(&key, view);
                    step += 1;
                }
            }
            if now >= 2.0 && ((now * 50.0) as u64).is_multiple_of(3) {
                if alice.screen.wants() {
                    encoding.push(now);
                }
                alice.screen.push(&picture);
            }
            if let Some(p) = bob.screens.get(&key)
                && p.seq != last
            {
                last = p.seq;
                seen.push(now);
            }
        },
    )
    .await;
    report("unopened screen", &[], &alice_events, &bob_events);
    let count = |times: &[f64], from: f64, to: f64| times.iter().filter(|&&t| t >= from && t < to).count();
    eprintln!("seen by second: {:?}", (0..20).map(|s| count(&seen, s as f64, s as f64 + 1.0)).collect::<Vec<_>>());
    eprintln!("encoded by second: {:?}", (0..20).map(|s| count(&encoding, s as f64, s as f64 + 1.0)).collect::<Vec<_>>());
    assert_eq!(count(&seen, 0.0, 8.0), 0, "bob got a screen he never opened");
    assert!(count(&seen, 10.0, 12.0) > 10, "bob didn't get the screen he opened");
    assert_eq!(count(&seen, 13.0, 16.0), 0, "bob still gets the screen he closed");
    assert!(count(&seen, 18.0, 20.0) > 10, "bob didn't get the screen back");
    assert_eq!(count(&encoding, 6.0, 8.0), 0, "alice encodes a screen nobody opened");
    alice.call.leave().await;
    bob.call.leave().await;
}

/// Bob gets the layer that covers the size he shows Alice's camera at.
#[tokio::test(flavor = "multi_thread")]
async fn a_camera_comes_at_the_size_its_shown() {
    let Some(url) = server() else { return };
    let (mut alice, mut bob) = pair(&url, "view-size").await;
    alice.call.set_camera(true);
    let picture = horo_rtc::video::Frame::black(1280, 720);
    let steps = [(6.0, (320, 180)), (12.0, (640, 360)), (18.0, (1280, 720))];
    let mut step = 0;
    let mut heights = Vec::new();
    run_call_with_camera(
        &mut alice,
        &mut bob,
        24.0,
        f64::MAX,
        |_, _| {},
        |now, alice, bob| {
            if let Some(&(at, (w, h))) = steps.get(step)
                && now >= at
            {
                bob.call.set_view("alice", View::Size(w, h));
                step += 1;
            }
            if ((now * 50.0) as u64).is_multiple_of(3) {
                alice.camera.push(&picture);
            }
            heights.push((now, bob.screens.get("alice").map(|p| p.frame.height)));
        },
    )
    .await;
    let at = |t: f64| heights.iter().rev().find(|(now, _)| *now <= t).and_then(|(_, h)| *h);
    eprintln!("alice's height by second: {:?}", (0..24).map(|s| at(f64::from(s))).collect::<Vec<_>>());
    assert_eq!([at(5.9), at(11.9), at(17.9), at(23.9)], [Some(720), Some(180), Some(360), Some(720)]);
    alice.call.leave().await;
    bob.call.leave().await;
}

/// Carol joins after Bob has left Alice's screen unopened for a while, so
/// it was never encoded: she still has to get it.
#[tokio::test(flavor = "multi_thread")]
async fn a_screen_nobody_opened_reaches_a_late_joiner() {
    let Some(url) = server() else { return };
    let room = format!("late-screen-{:x}", SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos());
    let mut bob = Call::connect(&url, &token("bob", &room), CallOptions { screens_on_request: true, ..options() }).await.expect("bob joins");
    let mut alice = Call::connect(&url, &token("alice", &room), options()).await.expect("alice joins");
    let picture = horo_rtc::video::Frame::black(1280, 720);
    let key = horo_rtc::call::screen_key("alice");
    let push = |now: f64, alice: &mut Joined| {
        if ((now * 50.0) as u64).is_multiple_of(3) {
            alice.screen.push(&picture);
        }
    };
    run_call_with_camera(&mut alice, &mut bob, 7.0, 1.0, |alice, _| alice.set_screen(true), |now, alice, _| push(now, alice)).await;
    assert!(!alice.screen.wants(), "alice encodes a screen nobody opened");
    let carol = Call::connect(&url, &token("carol", &room), options()).await.expect("carol joins");
    let (mut last, mut seen) = (0, 0);
    run_call_with_camera(&mut alice, &mut bob, 8.0, f64::MAX, |_, _| {}, |now, alice, bob| {
        push(now, alice);
        assert!(bob.screens.get(&key).is_none(), "bob got a screen he never opened");
        if let Some(p) = carol.screens.get(&key)
            && p.seq != last
        {
            last = p.seq;
            seen += 1;
        }
    })
    .await;
    assert!(seen > 60, "carol saw only {seen} pictures of alice's screen");
    for joined in [alice, bob, carol] {
        joined.call.leave().await;
    }
}

/// A 720p picture as a camera might see it, a textured scene panning past
/// something that flickers, with `tick` written into its top rows, 16 blocks of a
/// bit each, to tell how late it's seen.
fn stamped(tick: u16) -> horo_rtc::video::Frame {
    let (w, h) = (1280u32, 720u32);
    let mut frame = horo_rtc::video::Frame::black(w, h);
    let shift = u32::from(tick);
    for row in 0..h {
        for col in 0..w {
            frame.data[(row * w + col) as usize] = if row < 80 {
                if tick >> (col / 80) & 1 == 1 { 235 } else { 16 }
            } else {
                let noise = |x: u32, y: u32| (x.wrapping_mul(0x9E37_79B1) ^ y.wrapping_mul(0x85EB_CA77)).wrapping_mul(0xC2B2_AE3D) >> 26;
                let flicker = if row > 480 && col > 900 { noise(col / 4 + shift * 7, row / 4) } else { 0 };
                (64 + noise((col + shift) / 8, row / 8) + flicker) as u8
            };
        }
    }
    frame
}

fn stamp(frame: &horo_rtc::video::Frame) -> u16 {
    let block = frame.width / 16;
    (0..16).filter(|i| frame.data[(block / 2 * frame.width + i * block + block / 2) as usize] > 128).fold(0, |tick, i| tick | 1 << i)
}

/// When the link narrows in [`with_a_narrow_link`], opens up again, and the
/// call ends, in seconds.
const NARROW: f64 = 8.0;
const WIDE: f64 = 23.0;
const END: f64 = 50.0;

/// One second of it: the pictures Bob saw, their greatest height and worst
/// delay (ms), what Alice sent and her estimate (kbit/s).
#[derive(Clone, Copy, Default)]
struct Second {
    seen: u32,
    height: u32,
    late: u32,
    sent: u32,
    estimate: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Link {
    AlicesUpload,
    BobsDownload,
}

/// The way from Alice to Bob narrows mid-call to `narrow_kbps`, and opens up
/// again. Returns how it went, and how much of her voice Bob heard once there
/// had been a few seconds to notice, in percent.
async fn with_a_narrow_link(url: &str, link: Link, narrow_kbps: u32) -> ([Second; 50], usize) {
    use std::sync::atomic::{AtomicU32, Ordering};
    #[cfg(feature = "cli")]
    let _ = tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::from_default_env()).with_test_writer().try_init();
    let room = format!("{link:?}-{narrow_kbps}-{:x}", SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos());
    let kbps = Arc::new(AtomicU32::new(8000));
    let bottleneck = kbps.clone();
    let network: Network = Arc::new(move |name, _| PeerConfig {
        host_addresses: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        ice_tcp: false,
        bottleneck: (link == Link::AlicesUpload && name == "alice/pub").then(|| bottleneck.clone()),
        download_bottleneck: (link == Link::BobsDownload && name == "bob/sub").then(|| bottleneck.clone()),
        ..PeerConfig::default_for(name)
    });
    let mut bob = Call::connect(url, &token("bob", &room), CallOptions { network: network.clone(), ..Default::default() }).await.expect("bob joins");
    let mut alice = Call::connect(url, &token("alice", &room), CallOptions { network, ..Default::default() }).await.expect("alice joins");
    alice.call.set_camera(true);
    let mut seconds = [Second::default(); END as usize];
    let (mut tick, mut last) = (0u16, 0);
    let (levels, alice_events, bob_events) = run_call_with_camera(
        &mut alice,
        &mut bob,
        END,
        f64::MAX,
        |_, _| {},
        |now, alice, bob| {
            kbps.store(if (NARROW..WIDE).contains(&now) { narrow_kbps } else { 8000 }, Ordering::Relaxed);
            tick += 1;
            if tick.is_multiple_of(2) {
                alice.camera.push(&stamped(tick));
            }
            let second = &mut seconds[(now as usize).min(END as usize - 1)];
            if let Some(p) = bob.screens.get("alice")
                && p.seq != last
            {
                last = p.seq;
                second.seen += 1;
                second.height = second.height.max(p.frame.height);
                second.late = second.late.max(u32::from(tick.saturating_sub(stamp(&p.frame))) * 20);
            }
            let stats = alice.camera.stats();
            second.sent = stats.layers.iter().map(|l| l.actual_bitrate_kbps).sum();
            second.estimate = stats.upload_kbps.unwrap_or(0);
        },
    )
    .await;
    report("narrow upload", &levels, &alice_events, &bob_events);
    for (s, Second { seen, height, late, sent, estimate }) in seconds.iter().enumerate() {
        eprintln!("  {s:>2}s: {seen:>2} pictures of {height}p, up to {late} ms late; sent {sent} of an estimated {estimate} kbps");
    }
    let voice = &levels[((NARROW + 5.0) * 10.0) as usize..(WIDE * 10.0) as usize];
    let heard = voice.iter().filter(|&&l| l > 0.12).count();
    let heard = heard * 100 / voice.len();
    eprintln!("  alice's voice while narrow: {heard}%");
    alice.call.leave().await;
    bob.call.leave().await;
    (seconds, heard)
}

/// An upload with less room than her camera takes: what she sends has to fit,
/// so Bob keeps a live picture and her voice, and the whole picture has to
/// come back after.
#[tokio::test(flavor = "multi_thread")]
async fn a_narrow_upload_gets_a_smaller_picture_not_a_late_one() {
    let Some(url) = server() else { return };
    let (seconds, heard) = with_a_narrow_link(&url, Link::AlicesUpload, 700).await;
    // A few seconds to notice, then steady.
    let settled = &seconds[NARROW as usize + 5..WIDE as usize];
    assert!(settled.iter().all(|s| s.sent < 750), "alice sends more than fits");
    assert!(settled.iter().filter(|s| s.seen >= 8).count() + 2 >= settled.len(), "bob's picture of alice stutters");
    assert!(settled.iter().filter(|s| s.late < 1000).count() + 2 >= settled.len(), "bob's picture of alice is late");
    assert!(heard >= 90, "alice's voice broke up: {heard}%");
    assert!(seconds[END as usize - 4..].iter().all(|s| s.height == 720), "the whole picture never came back");
}

/// The same for Bob's download: the server has to be told to send less.
#[tokio::test(flavor = "multi_thread")]
async fn a_narrow_download_gets_a_smaller_picture_not_a_late_one() {
    let Some(url) = server() else { return };
    let (seconds, heard) = with_a_narrow_link(&url, Link::BobsDownload, 700).await;
    let settled = &seconds[NARROW as usize + 5..WIDE as usize];
    assert!(settled.iter().filter(|s| s.seen >= 8).count() + 2 >= settled.len(), "bob's picture of alice stutters");
    assert!(settled.iter().filter(|s| s.late < 1000).count() + 2 >= settled.len(), "bob's picture of alice is late");
    assert!(heard >= 90, "alice's voice broke up: {heard}%");
    assert!(seconds[END as usize - 4..].iter().all(|s| s.height == 720), "the whole picture never came back");
}

/// One with hardly room for anything: the estimate sinks to next to nothing,
/// and has to find its way back.
#[tokio::test(flavor = "multi_thread")]
async fn a_very_narrow_upload_is_got_over() {
    let Some(url) = server() else { return };
    let (seconds, _) = with_a_narrow_link(&url, Link::AlicesUpload, 250).await;
    assert!(seconds[END as usize - 4..].iter().all(|s| s.sent > 1000), "alice never sent the whole picture again");
}
