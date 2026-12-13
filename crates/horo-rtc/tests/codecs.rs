//! Which codec each viewer gets. A camera sent as hardware H.264 carries a
//! VP8 backup: the server asks for it, and Alice encodes it, only while
//! someone watching can't decode H.264. Its own process, as it turns H.264
//! sending on for everything in it.
//!
//! ```sh
//! scripts/test-livekit/start.sh
//! HORO_TEST_LIVEKIT=ws://127.0.0.1:7880 cargo test -p horo-rtc --test codecs
//! ```
//!
//! Without hardware H.264 (CI's machines) there's nothing to test.

use std::{
    net::{IpAddr, Ipv4Addr},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use horo_rtc::PeerConfig;
use horo_rtc::call::{Call, CallOptions, Joined, Network};
use horo_rtc::video::{Frame, VideoCodec};

const KEY: &str = "devkey";
const DEV_SECRET: &str = "secret";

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
    let claims = Claims { iss: KEY, sub: identity, nbf: now - 10, exp: now + 600, video: Grant { room, room_join: true, can_publish: true, can_subscribe: true } };
    jsonwebtoken::encode(&Default::default(), &claims, &jsonwebtoken::EncodingKey::from_secret(DEV_SECRET.as_bytes())).unwrap()
}

/// Loopback only; `h264: false` makes a client that can't do H.264 at all
/// (as horo on Linux before VA-API, or any VP8-only client).
fn options(h264: bool) -> CallOptions {
    let network: Network = Arc::new(move |name, _| PeerConfig {
        host_addresses: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        ice_tcp: false,
        h264: (!h264).then_some(false),
        ..PeerConfig::default_for(name)
    });
    CallOptions { network, ..Default::default() }
}

/// A picture that changes every frame, so encoders have something to do.
fn picture(i: u32) -> Frame {
    let (w, h) = (640, 360);
    let mut frame = Frame::black(w, h);
    for row in 0..h {
        for col in 0..w {
            frame.data[(row * w + col) as usize] = ((col + 4 * i) % 256) as u8 ^ (row % 64) as u8;
        }
    }
    frame
}

/// Run for `seconds`, Alice's camera on; per viewer, how many new pictures
/// of Alice arrived and when the last did.
async fn watch(alice: &mut Joined, viewers: &mut [&mut Joined], seconds: f64) -> Vec<(u32, f64)> {
    let started = Instant::now();
    let mut clock = tokio::time::interval(Duration::from_millis(33));
    let mut seen = vec![(0u64, 0u32, 0f64); viewers.len()];
    let mut i = 0;
    while started.elapsed().as_secs_f64() < seconds {
        clock.tick().await;
        let now = started.elapsed().as_secs_f64();
        alice.camera.push(&picture(i));
        i += 1;
        for (viewer, seen) in viewers.iter_mut().zip(&mut seen) {
            if let Some(p) = viewer.screens.get("alice")
                && p.seq != seen.0
            {
                *seen = (p.seq, seen.1 + 1, now);
            }
            while viewer.events.try_recv().is_ok() {}
        }
        while alice.events.try_recv().is_ok() {}
    }
    seen.into_iter().map(|(_, count, last)| (count, last)).collect()
}

fn decoded_codec(viewer: &Joined) -> Option<VideoCodec> {
    viewer.screens.decoder_stats().into_iter().find(|s| s.identity == "alice").map(|s| s.codec)
}

/// Bob decodes H.264, Carol only VP8: both see Alice, each in the codec
/// they can take, and Alice encodes VP8 only because Carol is there.
#[tokio::test(flavor = "multi_thread")]
async fn each_viewer_gets_a_codec_they_can_decode() {
    let Some(url) = server() else { return };
    #[cfg(feature = "cli")]
    let _ = tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::from_default_env()).with_test_writer().try_init();
    if !horo_rtc::video::hardware_h264_available() {
        eprintln!("no hardware H.264 here; skipped");
        return;
    }
    horo_rtc::video::set_h264_sending_preferred(true);
    let room = format!("codecs-{:x}", SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos());
    let mut bob = Call::connect(&url, &token("bob", &room), options(true)).await.expect("bob joins");
    let mut carol = Call::connect(&url, &token("carol", &room), options(false)).await.expect("carol joins");
    let mut alice = Call::connect(&url, &token("alice", &room), options(true)).await.expect("alice joins");
    alice.call.set_camera(true);

    let seen = watch(&mut alice, &mut [&mut bob, &mut carol], 12.0).await;
    let layers = alice.camera.stats().layers;
    let sent: Vec<String> = layers.iter().map(|l| format!("{:?} {} {}x{} {} frames", l.rid, l.codec, l.width, l.height, l.frames_encoded)).collect();
    eprintln!("alice encoded: {sent:#?}\nbob saw {:?} ({:?}), carol saw {:?} ({:?})", seen[0], decoded_codec(&bob), seen[1], decoded_codec(&carol));

    assert!(seen[0].0 > 30 && seen[0].1 > 10.0, "bob barely saw alice: {:?}", seen[0]);
    assert!(seen[1].0 > 30 && seen[1].1 > 10.0, "carol barely saw alice: {:?}", seen[1]);
    assert_eq!(decoded_codec(&bob), Some(VideoCodec::H264), "bob can decode H.264");
    assert_eq!(decoded_codec(&carol), Some(VideoCodec::Vp8), "carol can only decode VP8");
    assert!(layers.iter().any(|l| l.codec == VideoCodec::H264 && l.frames_encoded > 0), "no H.264 was encoded");
    assert!(layers.iter().any(|l| l.codec == VideoCodec::Vp8 && l.frames_encoded > 0), "no VP8 backup was encoded");
    for joined in [alice, bob, carol] {
        joined.call.leave().await;
    }
}

/// With everyone able to decode H.264, the backup is never asked for.
#[tokio::test(flavor = "multi_thread")]
async fn no_backup_when_everyone_decodes_h264() {
    let Some(url) = server() else { return };
    if !horo_rtc::video::hardware_h264_available() {
        eprintln!("no hardware H.264 here; skipped");
        return;
    }
    horo_rtc::video::set_h264_sending_preferred(true);
    let room = format!("codecs-h264-{:x}", SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos());
    let mut bob = Call::connect(&url, &token("bob", &room), options(true)).await.expect("bob joins");
    let mut alice = Call::connect(&url, &token("alice", &room), options(true)).await.expect("alice joins");
    alice.call.set_camera(true);

    let seen = watch(&mut alice, &mut [&mut bob], 8.0).await;
    let layers = alice.camera.stats().layers;
    assert!(seen[0].0 > 30 && seen[0].1 > 6.0, "bob barely saw alice: {:?}", seen[0]);
    assert_eq!(decoded_codec(&bob), Some(VideoCodec::H264));
    assert!(layers.iter().all(|l| l.codec == VideoCodec::H264), "alice encoded more than H.264: {:?}", layers.iter().map(|l| l.codec).collect::<Vec<_>>());
    for joined in [alice, bob] {
        joined.call.leave().await;
    }
}

/// A shared screen has the same backup as the camera: someone who can't
/// decode H.264 still sees it, started before they join or after.
#[tokio::test(flavor = "multi_thread")]
async fn a_shared_screen_reaches_a_viewer_without_h264() {
    let Some(url) = server() else { return };
    #[cfg(feature = "cli")]
    let _ = tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::from_default_env()).with_test_writer().try_init();
    if !horo_rtc::video::hardware_h264_available() {
        eprintln!("no hardware H.264 here; skipped");
        return;
    }
    horo_rtc::video::set_h264_sending_preferred(true);
    let room = format!("codecs-screen-{:x}", SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos());
    let key = horo_rtc::call::screen_key("alice");
    let mut carol = Call::connect(&url, &token("carol", &room), options(false)).await.expect("carol joins");
    let mut alice = Call::connect(&url, &token("alice", &room), options(true)).await.expect("alice joins");
    alice.call.set_screen(true);

    let carol_saw = watch_screen(&mut alice, &mut carol, &key, 10.0).await;
    let mut dave = Call::connect(&url, &token("dave", &room), options(false)).await.expect("dave joins");
    let dave_saw = watch_screen(&mut alice, &mut dave, &key, 10.0).await;
    let layers = alice.screen.stats().layers;
    let sent: Vec<String> = layers.iter().map(|l| format!("{} {} frames", l.codec, l.frames_encoded)).collect();
    eprintln!("alice encoded: {sent:?}; carol saw {carol_saw:?}, dave saw {dave_saw:?}");

    assert!(carol_saw.0 > 30 && carol_saw.1 > 8.0, "carol barely saw alice's screen: {carol_saw:?}");
    assert!(dave_saw.0 > 30 && dave_saw.1 > 8.0, "dave, joining later, barely saw alice's screen: {dave_saw:?}");

    // Stopped and started again, it comes back.
    alice.call.set_screen(false);
    watch_screen(&mut alice, &mut carol, &key, 2.0).await;
    alice.call.set_screen(true);
    let again = watch_screen(&mut alice, &mut carol, &key, 8.0).await;
    assert!(again.0 > 30 && again.1 > 6.0, "carol barely saw the screen shared again: {again:?}");

    // With nobody left watching, the next to join still gets it.
    for joined in [carol, dave] {
        joined.call.leave().await;
    }
    tokio::time::sleep(Duration::from_secs(7)).await;
    let mut bob = Call::connect(&url, &token("bob", &room), options(true)).await.expect("bob joins");
    let bob_saw = watch_screen(&mut alice, &mut bob, &key, 10.0).await;
    assert!(bob_saw.0 > 30 && bob_saw.1 > 8.0, "bob, joining an unwatched screen, barely saw it: {bob_saw:?}");
    for joined in [alice, bob] {
        joined.call.leave().await;
    }
}

/// As [`watch`], for Alice's shared screen and one viewer.
async fn watch_screen(alice: &mut Joined, viewer: &mut Joined, key: &str, seconds: f64) -> (u32, f64) {
    let started = Instant::now();
    let mut clock = tokio::time::interval(Duration::from_millis(33));
    let (mut seq, mut count, mut last) = (0, 0, 0.0);
    let mut i = 0;
    while started.elapsed().as_secs_f64() < seconds {
        clock.tick().await;
        alice.screen.push(&picture(i));
        i += 1;
        if let Some(p) = viewer.screens.get(key)
            && p.seq != seq
        {
            (seq, count, last) = (p.seq, count + 1, started.elapsed().as_secs_f64());
        }
        while viewer.events.try_recv().is_ok() {}
        while alice.events.try_recv().is_ok() {}
    }
    (count, last)
}
