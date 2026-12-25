//! horo-core against a real homeserver.
//!
//! These drive the core the way a UI does — sign up, sign in, create rooms,
//! send messages — and check what comes back through the [`EventSink`]. They
//! need a disposable Synapse:
//!
//! ```sh
//! scripts/test-homeserver/start.sh
//! HORO_TEST_HOMESERVER=http://localhost:8008 cargo test -p horo-core --test homeserver
//! ```
//!
//! Without `HORO_TEST_HOMESERVER` every test passes without doing anything, so
//! a plain `cargo test` stays offline. CI sets it, and there a missing server
//! is a failure, not a skip.

use std::{
    collections::HashSet,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use horo_core::{
    AppState, Event, EventSink, Host,
    dto::{ContentDto, Diff, RegisterAuth, RegisterStep, RoomMembership, RoomSummary, SendOptions, SendStateDto, SessionInfo, TimelineItemDto},
    matrix::{auth, media, profile, rooms, search::{Query, Search}, session, spaces, timeline},
    verification::{self, RequestState, SasEmoji, SasStage, VerificationRequestDto},
};
use matrix_sdk::{
    room::{IncludeRelations, RelationsOptions, power_levels::RoomPowerLevelChanges},
    ruma::{
        EventId, OwnedRoomId, RoomId,
        api::client::room::get_room_event,
        events::{relation::RelationType, room::message::RoomMessageEventContent},
    },
};
use tokio::sync::Notify;

/// How long to wait for the server to reflect a change before giving up.
const PATIENCE: Duration = Duration::from_secs(30);
const PASSWORD: &str = "correct horse battery staple";

fn homeserver() -> Option<String> {
    match std::env::var("HORO_TEST_HOMESERVER") {
        Ok(url) if !url.is_empty() => Some(url),
        _ if std::env::var_os("CI").is_some() => {
            panic!("HORO_TEST_HOMESERVER must be set in CI (see scripts/test-homeserver)")
        }
        _ => {
            eprintln!("HORO_TEST_HOMESERVER not set; skipping");
            None
        }
    }
}

/// A way to `server` that hangs up on reads of a room's state while the switch
/// is on, and lets everything else through.
fn losing_room_state(server: &str) -> (String, Arc<std::sync::atomic::AtomicBool>) {
    use std::{
        io::{Read, Write},
        net::{Shutdown, TcpListener, TcpStream},
        sync::atomic::{AtomicBool, Ordering},
    };

    let server = server.trim_start_matches("http://").trim_end_matches('/').to_owned();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let losing = Arc::new(AtomicBool::new(false));
    let switch = losing.clone();
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let mut client = client.unwrap();
            let mut upstream = TcpStream::connect(&server).unwrap();
            let (mut answers, mut back) = (upstream.try_clone().unwrap(), client.try_clone().unwrap());
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut answers, &mut back);
                let _ = back.shutdown(Shutdown::Both);
            });
            let losing = losing.clone();
            std::thread::spawn(move || {
                let mut chunk = [0; 16 * 1024];
                while let Ok(n @ 1..) = client.read(&mut chunk) {
                    let line = chunk[..n].split(|b| *b == b'\r').next().unwrap_or_default();
                    let reads_state = line.starts_with(b"GET ") && line.ends_with(b"/state HTTP/1.1");
                    if (reads_state && losing.load(Ordering::SeqCst)) || upstream.write_all(&chunk[..n]).is_err() {
                        break;
                    }
                }
                let _ = upstream.shutdown(Shutdown::Both);
            });
        }
    });
    (url, switch)
}

/// An [`EventSink`] that keeps everything it is given, for tests to wait on.
#[derive(Default)]
struct Recorder {
    events: Mutex<Vec<Event>>,
    arrived: Notify,
    opened: Mutex<Vec<String>>,
}

impl EventSink for Recorder {
    fn emit(&self, event: Event) {
        self.events.lock().unwrap().push(event);
        self.arrived.notify_waiters();
    }

    fn open_url(&self, url: &str) -> Result<(), String> {
        self.opened.lock().unwrap().push(url.to_owned());
        Ok(())
    }
}

impl Recorder {
    /// Wait until `check` finds what it is looking for in the events so far.
    async fn wait_for<T>(&self, what: &str, mut check: impl FnMut(&[Event]) -> Option<T>) -> T {
        let deadline = tokio::time::Instant::now() + PATIENCE;
        loop {
            // Register interest before looking, so an event landing between
            // the check and the wait still wakes us.
            let arrived = self.arrived.notified();
            if let Some(found) = check(&self.events.lock().unwrap()) {
                return found;
            }
            if tokio::time::timeout_at(deadline, arrived).await.is_err() {
                panic!("timed out waiting for {what}");
            }
        }
    }
}

/// One signed-in person: their own state, data directory and event log, the
/// way one running copy of the app has them.
struct Person {
    state: AppState,
    recorder: Arc<Recorder>,
    host: Host,
    data_dir: tempfile::TempDir,
    info: SessionInfo,
}

impl Person {
    /// Sign up a brand-new account through the app's own registration flow.
    async fn register(server: &str, name: &str) -> Person {
        session::use_file_storage();

        let recorder = Arc::new(Recorder::default());
        let host: Host = recorder.clone();
        let state = AppState::default();
        let data_dir = tempfile::tempdir().unwrap();
        // Unique per run, since the server outlives the test process.
        let username = format!("{name}-{}", unique());

        // The first request asks which flows the server accepts; this one
        // offers `m.login.dummy`, which the app answers on its own.
        let step = auth::register(
            host.clone(), &state, data_dir.path(), server, &username, PASSWORD, None, None,
        )
        .await
        .expect("registration should start");
        let RegisterStep::NeedsAuth { challenge } = step else {
            panic!("expected the server to ask for auth first");
        };
        let session = Some(challenge.session.clone().expect("a UIA session"));

        let step = auth::register(
            host.clone(),
            &state,
            data_dir.path(),
            server,
            &username,
            PASSWORD,
            session,
            Some(RegisterAuth::Dummy),
        )
        .await
        .expect("registration should finish");
        let RegisterStep::Done { session: info } = step else {
            panic!("expected registration to sign in");
        };

        Person { state, recorder, host, data_dir, info }
    }

    fn dir(&self) -> &Path {
        self.data_dir.path()
    }

    async fn core(&self) -> Arc<horo_core::MatrixCore> {
        self.state.core().await.expect("signed in")
    }

    async fn create_room(&self, name: &str) -> OwnedRoomId {
        let new = serde_json::from_value(serde_json::json!({ "name": name })).unwrap();
        let created = rooms::create(&*self.core().await, new).await.expect("room created");
        RoomId::parse(&created.room_id).unwrap()
    }

    async fn send(&self, room_id: &RoomId, body: &str) {
        let options: SendOptions = serde_json::from_value(serde_json::json!({ "body": body })).unwrap();
        timeline::send(&*self.core().await, room_id, options).await.expect("message sent");
    }

    /// Wait for the room list to hold `room_id`, and return its summary.
    async fn wait_for_room(&self, room_id: &RoomId, what: &str, want: impl Fn(&RoomSummary) -> bool) -> RoomSummary {
        let id = room_id.as_str().to_owned();
        self.recorder
            .wait_for(what, |events| {
                // Replay every batch, as the frontend does, then look.
                let mut list: Vec<RoomSummary> = Vec::new();
                for event in events {
                    if let Event::Rooms(update) = event {
                        for diff in &update.diffs {
                            apply(&mut list, diff);
                        }
                    }
                }
                list.into_iter().find(|room| room.id == id && want(room))
            })
            .await
    }

    /// Wait for a message of ours to fail, and return its transaction ID and
    /// whether it's tried again without being asked.
    async fn wait_for_failure(&self, room_id: &RoomId, body: &str) -> (String, bool) {
        let failed = |item: &TimelineItemDto| {
            let event = item.event.as_ref().filter(|_| text_of(item) == Some(body))?;
            let Some(SendStateDto::Failed { is_recoverable, .. }) = event.send_state else { return None };
            Some((event.transaction_id.clone()?, is_recoverable))
        };
        self.recorder
            .wait_for(&format!("{body:?} to fail"), |events| {
                events.iter().find_map(|event| match event {
                    Event::Timeline(update) if update.room_id == room_id.as_str() => update.diffs.iter().flat_map(diff_values).find_map(failed),
                    _ => None,
                })
            })
            .await
    }

    /// Wait until `check` finds what it is looking for in a timeline that
    /// `opened` with these items, as the interface would have it by then.
    async fn wait_for_items<T>(&self, room_id: &RoomId, opened: &[TimelineItemDto], what: &str, check: impl Fn(&[TimelineItemDto]) -> Option<T>) -> T {
        self.recorder
            .wait_for(what, |events| {
                let mut items = opened.to_vec();
                for event in events {
                    if let Event::Timeline(update) = event
                        && update.room_id == room_id.as_str()
                    {
                        update.diffs.iter().for_each(|diff| apply(&mut items, diff));
                    }
                }
                check(&items)
            })
            .await
    }

    /// Wait for a text message with this body in an open timeline.
    async fn wait_for_message(&self, room_id: &RoomId, body: &str) -> TimelineItemDto {
        let key = room_id.as_str().to_owned();
        self.recorder
            .wait_for(&format!("message {body:?}"), |events| {
                events.iter().find_map(|event| match event {
                    Event::Timeline(update) if update.room_id == key => {
                        update.diffs.iter().flat_map(diff_values).find(|item| text_of(item) == Some(body)).cloned()
                    }
                    _ => None,
                })
            })
            .await
    }
}

/// A room both are in, made by `host` as `new` says. Neither has opened it.
async fn shared_room(host: &Person, guest: &Person, new: serde_json::Value) -> OwnedRoomId {
    let created = rooms::create(&*host.core().await, serde_json::from_value(new).unwrap()).await.expect("room created");
    let room_id = RoomId::parse(&created.room_id).unwrap();
    rooms::invite(&*host.core().await, &room_id, &guest.info.user_id).await.expect("invite");
    guest.wait_for_room(&room_id, "the invite", |r| r.membership == RoomMembership::Invited).await;
    rooms::join(&*guest.core().await, room_id.as_str(), &[]).await.expect("join");
    guest.wait_for_room(&room_id, "the join", |r| r.membership == RoomMembership::Joined).await;
    room_id
}

fn unique() -> String {
    static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    // The clock alone repeats across tests running side by side.
    format!("{nanos:x}{:x}{:x}", std::process::id(), COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
}

fn apply<T: Clone>(list: &mut Vec<T>, diff: &Diff<T>) {
    match diff {
        Diff::Append { values } => list.extend(values.iter().cloned()),
        Diff::Clear => list.clear(),
        Diff::PushFront { value } => list.insert(0, value.clone()),
        Diff::PushBack { value } => list.push(value.clone()),
        Diff::PopFront => {
            if !list.is_empty() {
                list.remove(0);
            }
        }
        Diff::PopBack => {
            list.pop();
        }
        Diff::Insert { index, value } => list.insert((*index).min(list.len()), value.clone()),
        Diff::Set { index, value } => {
            if let Some(slot) = list.get_mut(*index) {
                *slot = value.clone();
            }
        }
        Diff::Remove { index } => {
            if *index < list.len() {
                list.remove(*index);
            }
        }
        Diff::Truncate { length } => list.truncate(*length),
        Diff::Reset { values } => *list = values.clone(),
    }
}

/// Every item a diff carries, whatever its position.
fn diff_values<T>(diff: &Diff<T>) -> Box<dyn Iterator<Item = &T> + '_> {
    match diff {
        Diff::Append { values } | Diff::Reset { values } => Box::new(values.iter()),
        Diff::PushFront { value }
        | Diff::PushBack { value }
        | Diff::Insert { value, .. }
        | Diff::Set { value, .. } => Box::new(std::iter::once(value)),
        _ => Box::new(std::iter::empty()),
    }
}

/// How many voted in a poll, and whether it's over.
fn votes_of(item: &TimelineItemDto) -> Option<(usize, bool)> {
    match &item.event.as_ref()?.content {
        ContentDto::Poll { total_votes, ended, .. } => Some((*total_votes, *ended)),
        _ => None,
    }
}

fn text_of(item: &TimelineItemDto) -> Option<&str> {
    match &item.event.as_ref()?.content {
        ContentDto::Text { body, .. } | ContentDto::File { body, .. } => Some(body),
        _ => None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn registering_signs_in_and_survives_a_restart() {
    let Some(server) = homeserver() else { return };
    let alice = Person::register(&server, "alice").await;

    assert!(alice.info.user_id.starts_with("@alice-"), "{}", alice.info.user_id);
    assert!(alice.info.insecure_storage, "tests must keep secrets out of the keychain");

    // The sync service starts with the session and says so.
    alice
        .recorder
        .wait_for("sync to run", |events| {
            events.iter().any(|e| {
                matches!(e, Event::SyncStatus(s) if s.state == horo_core::dto::SyncState::Running)
            })
            .then_some(())
        })
        .await;

    // Quit, as closing the window does, then start again from disk alone.
    alice.state.take().await.expect("a live session").shutdown().await;

    let relaunched = AppState::default();
    let restored = auth::restore(alice.host.clone(), &relaunched, alice.dir())
        .await
        .expect("restore should succeed")
        .expect("a saved session to restore");
    assert_eq!(restored.user_id, alice.info.user_id);
    assert_eq!(restored.device_id, alice.info.device_id);

    // Restoring twice must hand back the live session, not build a second one
    // on the same store.
    let again = auth::restore(alice.host.clone(), &relaunched, alice.dir()).await.unwrap().unwrap();
    assert_eq!(again.device_id, restored.device_id);

    auth::logout(&relaunched, alice.dir(), true).await.expect("logout");
    assert!(
        auth::restore(alice.host.clone(), &AppState::default(), alice.dir()).await.unwrap().is_none(),
        "nothing should be left to restore after signing out"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn password_login_reaches_the_same_account() {
    let Some(server) = homeserver() else { return };
    let alice = Person::register(&server, "login").await;
    let localpart = alice.info.user_id.trim_start_matches('@').split(':').next().unwrap().to_owned();

    let other_dir = tempfile::tempdir().unwrap();
    let state = AppState::default();
    let host: Host = Arc::new(Recorder::default());

    let wrong = auth::login_password(host.clone(), &state, other_dir.path(), &server, &localpart, "nope").await;
    match wrong {
        Err(horo_core::Error::Auth(message)) => assert_eq!(message, "wrong username or password"),
        other => panic!("expected an auth error, got {other:?}"),
    }

    let info = auth::login_password(host, &state, other_dir.path(), &server, &localpart, PASSWORD)
        .await
        .expect("login");
    assert_eq!(info.user_id, alice.info.user_id);
    assert_ne!(info.device_id, alice.info.device_id, "a second login is a second device");

    if let Some(core) = state.take().await {
        core.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_room_appears_in_the_room_list() {
    let Some(server) = homeserver() else { return };
    let alice = Person::register(&server, "rooms").await;

    let room_id = alice.create_room("tea party").await;
    let summary = alice.wait_for_room(&room_id, "the new room", |r| r.name == "tea party").await;
    assert_eq!(summary.membership, RoomMembership::Joined);
    assert!(!summary.is_space);

    // A snapshot taken now must agree with the stream that produced it.
    let core = alice.core().await;
    let mirror = core.rooms.lock().await;
    assert!(mirror.rooms.iter().any(|r| r.id == room_id.as_str()));
    assert!(mirror.seq > 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn messages_reach_the_other_person() {
    let Some(server) = homeserver() else { return };
    let alice = Person::register(&server, "sender").await;
    let bob = Person::register(&server, "receiver").await;

    let room_id = alice.create_room("hello").await;
    rooms::invite(&*alice.core().await, &room_id, &bob.info.user_id).await.expect("invite");

    bob.wait_for_room(&room_id, "the invite", |r| r.membership == RoomMembership::Invited).await;
    rooms::join(&*bob.core().await, room_id.as_str(), &[]).await.expect("join");
    bob.wait_for_room(&room_id, "the join", |r| r.membership == RoomMembership::Joined).await;

    // Both open the room, as selecting it in the sidebar does.
    timeline::open(&alice.host, &alice.core().await, &room_id, None).await.expect("alice's timeline");
    timeline::open(&bob.host, &bob.core().await, &room_id, None).await.expect("bob's timeline");

    alice.send(&room_id, "hi bob~").await;

    let mine = alice.wait_for_message(&room_id, "hi bob~").await;
    assert!(mine.event.as_ref().unwrap().is_own);

    let theirs = bob.wait_for_message(&room_id, "hi bob~").await;
    let event = theirs.event.as_ref().unwrap();
    assert!(!event.is_own);
    assert_eq!(event.sender, alice.info.user_id);
}

/// Only the room on screen has a timeline. Forwarding to any other arrives all
/// the same, encrypted if that room is, and says so when it's refused.
#[tokio::test(flavor = "multi_thread")]
async fn forwarding_reaches_rooms_that_arent_open() {
    let Some(server) = homeserver() else { return };
    let alice = Person::register(&server, "friend").await;
    let bob = Person::register(&server, "forwarder").await;
    let lounge = shared_room(&alice, &bob, serde_json::json!({ "name": "lounge" })).await;
    let secret = shared_room(&alice, &bob, serde_json::json!({ "name": "secret", "encrypted": true })).await;
    let (theirs, ours) = (alice.core().await, bob.core().await);
    timeline::open(&alice.host, &theirs, &lounge, None).await.expect("alice's lounge");
    timeline::open(&alice.host, &theirs, &secret, None).await.expect("alice's secret room");

    timeline::forward(&ours, &lounge, "have a look").await.expect("forwarded to the lounge");
    alice.wait_for_message(&lounge, "have a look").await;

    timeline::forward(&ours, &secret, "between us").await.expect("forwarded to the secret room");
    let id = alice.wait_for_message(&secret, "between us").await.event.unwrap().event_id.unwrap();
    let request = get_room_event::v3::Request::new(secret.clone(), EventId::parse(id).unwrap());
    let stored = theirs.client.send(request).await.expect("the event as the server has it").event;
    assert_eq!(stored.get_field::<String>("type").unwrap().as_deref(), Some("m.room.encrypted"));

    // Only Alice may write here now. Being refused leaves nothing behind that
    // would hold up what Bob sends once he may again.
    let room = theirs.room(&lounge).unwrap();
    let who_can_send = |level| room.apply_power_level_changes(RoomPowerLevelChanges { events_default: Some(level), ..Default::default() });
    who_can_send(100).await.expect("only alice can send");
    timeline::forward(&ours, &lounge, "not allowed").await.expect_err("the server refuses it");
    who_can_send(0).await.expect("everyone can send");

    // Open, it shows on its way out like any other message.
    timeline::open(&bob.host, &ours, &lounge, None).await.expect("bob's lounge");
    timeline::forward(&ours, &lounge, "one more").await.expect("forwarded to the open lounge");
    let echo = bob.wait_for_message(&lounge, "one more").await.event.unwrap();
    assert!(matches!(echo.send_state, Some(SendStateDto::NotSentYet { .. })), "{echo:?}");
    alice.wait_for_message(&lounge, "one more").await;
}

/// The box can be typed in before the room's timeline has opened, and a voice
/// message can finish after it's closed. Both go out all the same, into the
/// thread they were made in.
#[tokio::test(flavor = "multi_thread")]
async fn sending_doesnt_need_an_open_timeline() {
    let Some(server) = homeserver() else { return };
    let alice = Person::register(&server, "patient").await;
    let bob = Person::register(&server, "hasty").await;
    let room_id = shared_room(&alice, &bob, serde_json::json!({ "name": "early" })).await;
    let (theirs, ours) = (alice.core().await, bob.core().await);
    timeline::open(&alice.host, &theirs, &room_id, None).await.expect("alice's timeline");

    bob.send(&room_id, "sent before opening").await;
    let root = alice.wait_for_message(&room_id, "sent before opening").await.event.unwrap().event_id.unwrap();

    let reply = serde_json::from_value(serde_json::json!({ "body": "in the thread", "threadRoot": root })).unwrap();
    timeline::send(&ours, &room_id, reply).await.expect("a reply in the thread");
    timeline::send_voice(&ours, &room_id, Some(&root), b"OggS".to_vec(), Duration::from_secs(1), vec![0.5]).await.expect("a voice message");

    // From the server: an open thread isn't told what others add to it.
    let (room, root) = (theirs.room(&room_id).unwrap(), EventId::parse(root).unwrap());
    let deadline = tokio::time::Instant::now() + PATIENCE;
    loop {
        let thread = RelationsOptions { include_relations: IncludeRelations::RelationsOfType(RelationType::Thread), ..Default::default() };
        if room.relations(root.clone(), thread).await.expect("the thread").chunk.len() == 2 {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for both in the thread");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// What the message box sends: some files and then the text, in turn. Another
/// room is opened on the way, which closes the thread, and one of the files is
/// gone from the disk. The others and the text still arrive, in that order.
#[tokio::test(flavor = "multi_thread")]
async fn files_then_text_arrive_in_order() {
    let Some(server) = homeserver() else { return };
    let alice = Person::register(&server, "reader").await;
    let bob = Person::register(&server, "sender").await;
    let room_id = shared_room(&alice, &bob, serde_json::json!({ "name": "files" })).await;
    let (theirs, ours) = (alice.core().await, bob.core().await);
    timeline::open(&alice.host, &theirs, &room_id, None).await.expect("alice's timeline");
    bob.send(&room_id, "files go here").await;
    let root = alice.wait_for_message(&room_id, "files go here").await.event.unwrap().event_id.unwrap();

    timeline::open(&bob.host, &ours, &room_id, Some(root.clone())).await.expect("bob's thread");
    for name in ["one.txt", "gone.mov", "two.txt", "three.txt"] {
        let path = bob.dir().join(name);
        if name != "gone.mov" {
            std::fs::write(&path, name).unwrap();
        }
        // Making a preview of a video that isn't there once never ended on a Mac.
        let sent = timeline::send_attachment(&ours, &room_id, Some(&root), &path.to_string_lossy(), None).await;
        assert_eq!(sent.is_ok(), name != "gone.mov", "{name}: {sent:?}");
        timeline::close(&ours, &room_id, Some(&root)).await.unwrap();
    }
    let text = serde_json::from_value(serde_json::json!({ "body": "and the text", "threadRoot": root })).unwrap();
    timeline::send(&ours, &room_id, text).await.expect("the text");

    let (room, root) = (theirs.room(&room_id).unwrap(), EventId::parse(root).unwrap());
    let deadline = tokio::time::Instant::now() + PATIENCE;
    loop {
        let thread = RelationsOptions { include_relations: IncludeRelations::RelationsOfType(RelationType::Thread), ..Default::default() };
        let newest_first = room.relations(root.clone(), thread).await.expect("the thread").chunk;
        let arrived: Vec<String> = newest_first
            .iter()
            .rev()
            .map(|event| event.raw().get_field::<serde_json::Value>("content").unwrap().unwrap()["body"].as_str().unwrap().to_owned())
            .collect();
        if arrived.len() == 4 {
            assert_eq!(arrived, ["one.txt", "two.txt", "three.txt", "and the text"]);
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "timed out with only {arrived:?} there");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Messages from before Bob ever opened the room: not in his store until
/// a search goes and gets it, then found, opened where it was said, and not
/// fetched again.
#[tokio::test(flavor = "multi_thread")]
async fn search_reaches_back_past_what_was_loaded() {
    let Some(server) = homeserver() else { return };
    let alice = Person::register(&server, "historian").await;
    let bob = Person::register(&server, "searcher").await;
    let room_id = alice.create_room("archive").await;
    rooms::invite(&*alice.core().await, &room_id, &bob.info.user_id).await.expect("invite");
    bob.wait_for_room(&room_id, "the invite", |r| r.membership == RoomMembership::Invited).await;
    rooms::join(&*bob.core().await, room_id.as_str(), &[]).await.expect("join");
    bob.wait_for_room(&room_id, "the join", |r| r.membership == RoomMembership::Joined).await;

    // Straight to the server, so nothing but the search brings it to Bob.
    let core = alice.core().await;
    let room = core.room(&room_id).unwrap();
    let send = |body: String| {
        let room = room.clone();
        async move { room.send(RoomMessageEventContent::text_plain(body)).await.expect("send").response.event_id }
    };
    let needle = send("the buried Treasure map".into()).await;
    for i in 0..130 {
        send(format!("filler {i}")).await;
    }

    let core = bob.core().await;
    let query = Query { terms: vec!["treas".into()], ..Query::default() };
    let search = Search::new(core.clone());
    let mut steps = 0;
    let progress = loop {
        let progress = search.fetch_older(Some(&room_id)).await.expect("a step back");
        steps += 1;
        if progress.finished || steps > 20 {
            break progress;
        }
    };
    assert!(progress.finished && progress.failed == 0, "{progress:?}");
    assert!(steps >= 2, "130 messages are more than a page");
    let found = search.find(&query, None, 50).await.expect("search");
    assert_eq!(found.total, 1);
    assert_eq!(found.hits[0].event_id, needle.as_str());
    assert_eq!(&found.hits[0].snippet[found.hits[0].matched[0].clone()], "Treas");
    assert!(found.hits[0].sender_name.is_some());

    // Another search starts from what the first one got.
    let again = Search::new(core.clone());
    assert_eq!(again.find(&query, Some(&room_id), 50).await.unwrap().total, 1);
    assert!(again.fetch_older(Some(&room_id)).await.unwrap().finished, "at most one look at what's new");

    // Opened where it was said, then on towards now.
    let view = timeline::around(needle.as_str());
    let items = timeline::open(&bob.host, &core, &room_id, Some(view.clone())).await.expect("the view around it");
    assert!(items.iter().any(|i| text_of(i) == Some("the buried Treasure map")));
    assert!(!items.iter().any(|i| text_of(i) == Some("filler 129")), "only what's near it");
    for _ in 0..10 {
        if timeline::paginate_forward(&core, &room_id, Some(&view)).await.expect("newer messages") {
            break;
        }
    }
    let items = timeline::open(&bob.host, &core, &room_id, Some(view)).await.unwrap();
    assert!(items.iter().any(|i| text_of(i) == Some("filler 129")));

    // A deleted message is gone from the search too.
    room.redact(&needle, None, None).await.expect("redact");
    timeline::open(&bob.host, &core, &room_id, None).await.expect("bob's timeline");
    let mut left = 1;
    for _ in 0..50 {
        left = search.find(&query, None, 50).await.unwrap().total;
        if left == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    assert_eq!(left, 0);
}

/// A change to your packs shows as soon as it's saved, and the next one adds
/// to it. Sync would bring each one back a moment later, so it's stopped here:
/// what shows has to come from the server.
#[tokio::test(flavor = "multi_thread")]
async fn pack_changes_show_at_once_and_add_up() {
    use horo_core::matrix::packs::{self, PackEdit, PackSource, PackTarget, ReadFrom};

    let Some(server) = homeserver() else { return };
    let alice = Person::register(&server, "packs").await;
    let room_id = alice.create_room("pack room").await;
    alice.wait_for_room(&room_id, "the new room", |r| r.name == "pack room").await;
    let core = alice.core().await;
    core.sync_service.stop().await;

    let image = |shortcode: &str| PackEdit::PutImage {
        shortcode: shortcode.into(),
        url: "mxc://localhost/x".into(),
        body: None,
        is_emoticon: true,
        is_sticker: true,
        width: None,
        height: None,
        size: None,
        mimetype: None,
    };

    // The one pack of hers that's in her account and not in a room.
    let own = PackTarget { room_id: None, state_key: None };
    for edit in [image("one"), PackEdit::SetName { name: "old name".into() }] {
        packs::edit(&core, own.clone(), edit).await.expect("her own pack changed");
    }
    // Images still being added while the pack is renamed.
    let (added, renamed) = tokio::join!(
        packs::edit(&core, own.clone(), image("two")),
        packs::edit(&core, own.clone(), PackEdit::SetName { name: "new name".into() }),
    );
    added.expect("another image");
    renamed.expect("a new name");
    // And two in a room, both switched on for everywhere.
    for key in ["first", "second"] {
        let target = PackTarget { room_id: Some(room_id.to_string()), state_key: Some(key.into()) };
        packs::edit(&core, target, image(key)).await.expect("a pack in a room");
        packs::set_everywhere(&core, &room_id, key, true).await.expect("switched on");
    }

    let settings = packs::all(&core).await.expect("what settings lists");
    let picker = packs::available(&core, Some(&room_id), ReadFrom::Server).await.expect("what the picker lists");
    for listed in [settings, picker] {
        let own = listed.iter().find(|p| p.source == PackSource::User).expect("her own pack");
        assert_eq!(own.display_name, "new name");
        assert_eq!(own.images.iter().map(|i| i.shortcode.as_str()).collect::<Vec<_>>(), ["one", "two"]);
        let mut everywhere: Vec<_> = listed.iter().filter(|p| p.everywhere).filter_map(|p| p.state_key.as_deref()).collect();
        everywhere.sort_unstable();
        assert_eq!(everywhere, ["first", "second"]);
    }
}

/// Packs in a room are only on the server. If it can't say what's in one, a
/// change to it has to fail: saved anyway, it would be all that's left.
#[tokio::test(flavor = "multi_thread")]
async fn a_pack_that_cant_be_read_isnt_overwritten() {
    use horo_core::matrix::packs::{self, PackEdit, PackTarget};
    use std::sync::atomic::Ordering;

    let Some(server) = homeserver() else { return };
    let (server, losing) = losing_room_state(&server);
    let alice = Person::register(&server, "unread").await;
    let room_id = alice.create_room("pack room").await;
    alice.wait_for_room(&room_id, "the new room", |r| r.name == "pack room").await;
    let core = alice.core().await;

    let target = PackTarget { room_id: Some(room_id.to_string()), state_key: Some("pack".into()) };
    let name = |name: &str| PackEdit::SetName { name: name.into() };
    let image = |shortcode: &str| PackEdit::PutImage {
        shortcode: shortcode.into(),
        url: "mxc://localhost/x".into(),
        body: None,
        is_emoticon: true,
        is_sticker: true,
        width: None,
        height: None,
        size: None,
        mimetype: None,
    };
    let holds = async || {
        let (listed, _) = packs::for_room(&core, &room_id).await.expect("the room's packs");
        listed.into_iter().map(|p| (p.display_name, p.images.into_iter().map(|i| i.shortcode).collect::<Vec<_>>())).collect::<Vec<_>>()
    };
    for edit in [name("old name"), image("one")] {
        packs::edit(&core, target.clone(), edit).await.expect("a pack in a room");
    }

    losing.store(true, Ordering::SeqCst);
    let renamed = packs::edit(&core, target.clone(), name("new name")).await;
    let added = packs::edit(&core, target.clone(), image("two")).await;
    losing.store(false, Ordering::SeqCst);
    assert_eq!(holds().await, [("old name".to_owned(), vec!["one".to_owned()])]);
    assert!(renamed.is_err() && added.is_err(), "the changes should say they failed");

    packs::edit(&core, target, name("new name")).await.expect("a rename once it can be read again");
    assert_eq!(holds().await, [("new name".to_owned(), vec!["one".to_owned()])]);
}

/// Every way a picture reaches the server, checked by downloading what the
/// server was given from someone else's account.
#[tokio::test(flavor = "multi_thread")]
async fn no_uploaded_picture_says_where_it_was_taken() {
    let Some(server) = homeserver() else { return };
    let alice = Person::register(&server, "photographer").await;
    let bob = Person::register(&server, "viewer").await;

    let room_id = alice.create_room("holiday").await;
    rooms::invite(&*alice.core().await, &room_id, &bob.info.user_id).await.expect("invite");
    bob.wait_for_room(&room_id, "the invite", |r| r.membership == RoomMembership::Invited).await;
    rooms::join(&*bob.core().await, room_id.as_str(), &[]).await.expect("join");
    bob.wait_for_room(&room_id, "the join", |r| r.membership == RoomMembership::Joined).await;
    timeline::open(&bob.host, &bob.core().await, &room_id, None).await.expect("bob's timeline");
    timeline::open(&alice.host, &alice.core().await, &room_id, None).await.expect("alice's timeline");

    let photo = photo_with_location();
    let path = alice.dir().join("beach.jpg");
    std::fs::write(&path, &photo).unwrap();
    let path = path.to_str().unwrap();
    let core = alice.core().await;

    timeline::send_attachment(&core, &room_id, None, path, None).await.expect("a file sent");
    timeline::send_attachment_data(&core, &room_id, None, "pasted.jpg", Some("image/jpeg"), photo.clone(), None).await.expect("a paste sent");
    let uploaded = profile::upload_media(&core, path).await.expect("a cover uploaded");
    let banner = spaces::upload_banner(&core, photo.clone(), "image/jpeg").await.expect("a banner uploaded");
    let mut urls = vec![("cover", uploaded.url), ("banner", banner)];
    for name in ["beach.jpg", "pasted.jpg"] {
        let url = bob.recorder.wait_for(name, |events| events.iter().find_map(|event| match event {
            Event::Timeline(update) => update.diffs.iter().flat_map(diff_values).find_map(|item| match &item.event.as_ref()?.content {
                ContentDto::Image { body, media } if body == name => media.mxc.clone(),
                _ => None,
            }),
            _ => None,
        }));
        urls.push((name, url.await));
    }
    rooms::upload_avatar(&core, &room_id, photo.clone(), "image/jpeg").await.expect("a room photo uploaded");
    let first = bob.wait_for_room(&room_id, "the room photo", |r| r.avatar_url.is_some()).await.avatar_url.unwrap();
    urls.push(("room photo", first.clone()));
    // A space is a room to the server, so this one can have its icon set too.
    spaces::upload_avatar(&core, &room_id, photo.clone(), "image/jpeg").await.expect("a space icon uploaded");
    let second = bob.wait_for_room(&room_id, "the space icon", |r| r.avatar_url.as_ref().is_some_and(|u| *u != first)).await;
    urls.push(("space icon", second.avatar_url.unwrap()));

    for (what, url) in urls {
        let bytes = media::fetch(&bob.core().await.client, &url, None, None).await.expect(what).bytes;
        assert!(bytes.starts_with(&[0xFF, 0xD8]), "{what} is still a JPEG");
        assert!(!bytes.windows(LATITUDE.len()).any(|w| w == LATITUDE), "{what} says where it was taken");
        assert!(bytes.windows(ORIENTATION.len()).any(|w| w == ORIENTATION), "{what} lost its orientation");
        assert!(bytes.ends_with(&photo[photo.len() - 200..]), "{what} is a different picture");
    }
}

/// The GPS latitude 54° 41′ 13″, and orientation 6, as EXIF stores them.
const LATITUDE: &[u8] = &[0, 0, 0, 54, 0, 0, 0, 1, 0, 0, 0, 41, 0, 0, 0, 1, 0, 0, 0, 13, 0, 0, 0, 1];
const ORIENTATION: &[u8] = b"\x01\x12\0\x03\0\0\0\x01\0\x06\0\0";

fn photo_with_location() -> Vec<u8> {
    use image::ImageEncoder;

    let mut exif = b"MM\0*\0\0\0\x08\0\x02".to_vec();
    exif.extend(ORIENTATION);
    exif.extend(b"\x88\x25\0\x04\0\0\0\x01\0\0\0\x26\0\0\0\0"); // GPS, at 38
    exif.extend(b"\0\x01\0\x02\0\x05\0\0\0\x03\0\0\0\x38\0\0\0\0"); // latitude, at 56
    exif.extend(LATITUDE);
    let pixels: Vec<u8> = (0..64 * 48 * 3).map(|i| (i * 7 % 251) as u8).collect();
    let mut jpeg = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new(&mut jpeg);
    encoder.set_exif_metadata(exif).unwrap();
    encoder.write_image(&pixels, 64, 48, image::ExtendedColorType::Rgb8).unwrap();
    assert!(jpeg.windows(LATITUDE.len()).any(|w| w == LATITUDE));
    jpeg
}

/// The server refuses two messages. The next one goes out all the same, and
/// the refused ones can be sent again or removed.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_message_doesnt_hold_up_the_next() {
    use matrix_sdk::room::power_levels::RoomPowerLevelChanges;

    let Some(server) = homeserver() else { return };
    let alice = Person::register(&server, "strict").await;
    let bob = Person::register(&server, "refused").await;
    let room_id = shared_room(&alice, &bob, serde_json::json!({ "name": "announcements" })).await;
    let (theirs, ours) = (alice.core().await, bob.core().await);
    timeline::open(&alice.host, &theirs, &room_id, None).await.expect("alice's timeline");
    timeline::open(&bob.host, &ours, &room_id, None).await.expect("bob's timeline");
    let room = theirs.room(&room_id).unwrap();
    let who_can_send = |level| room.apply_power_level_changes(RoomPowerLevelChanges { events_default: Some(level), ..Default::default() });

    who_can_send(100).await.expect("only alice can send");
    bob.send(&room_id, "worth repeating").await;
    bob.send(&room_id, "never mind").await;
    let (again, retried) = bob.wait_for_failure(&room_id, "worth repeating").await;
    assert!(!retried, "nobody is told it will go out by itself");
    let (unwanted, _) = bob.wait_for_failure(&room_id, "never mind").await;

    who_can_send(0).await.expect("everyone can send");
    bob.send(&room_id, "allowed again").await;
    alice.wait_for_message(&room_id, "allowed again").await;
    alice.send(&room_id, "noted").await;
    bob.wait_for_room(&room_id, "alice's answer in the room list", |room| room.latest.as_ref().is_some_and(|l| l.body == "noted")).await;

    timeline::retry_unsent(&ours, &room_id, &again).await.expect("sent again");
    alice.wait_for_message(&room_id, "worth repeating").await;

    timeline::remove_unsent(&ours, &room_id, &unwanted).await.expect("removed");
    timeline::remove_unsent(&ours, &room_id, &unwanted).await.expect_err("nothing is left to remove");
    let deadline = tokio::time::Instant::now() + PATIENCE;
    while timeline::open(&bob.host, &ours, &room_id, None).await.unwrap().iter().any(|i| text_of(i) == Some("never mind")) {
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for it to leave bob's timeline");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// What isn't a message has no row to say it was refused: it's taken back, so
/// nobody is left thinking the others see it.
#[tokio::test(flavor = "multi_thread")]
async fn refused_edits_reactions_and_votes_are_taken_back() {
    use horo_core::Refused;
    use matrix_sdk::{QueueWedgeError, room::power_levels::RoomPowerLevelChanges};

    let Some(server) = homeserver() else { return };
    let alice = Person::register(&server, "chair").await;
    let bob = Person::register(&server, "heckler").await;
    let room_id = shared_room(&alice, &bob, serde_json::json!({ "name": "minutes" })).await;
    let (theirs, ours) = (alice.core().await, bob.core().await);
    // Enough that opening the room doesn't bring it all.
    timeline::open(&alice.host, &theirs, &room_id, None).await.expect("alice's timeline");
    for n in 1..=50 {
        alice.send(&room_id, &format!("item {n}")).await;
    }
    bob.wait_for_room(&room_id, "the last item", |r| r.latest.as_ref().is_some_and(|l| l.body == "item 50")).await;
    let opened = timeline::open(&bob.host, &ours, &room_id, None).await.expect("bob's timeline");
    while !timeline::paginate_back(&ours, &room_id, None).await.expect("older messages") {}
    bob.send(&room_id, "first draft").await;
    timeline::send_poll(&ours, &room_id, None, "lunch?".into(), vec!["soup".into(), "salad".into()]).await.expect("poll");
    let sent = |item: &TimelineItemDto| item.event.as_ref().and_then(|e| e.event_id.clone());
    let draft = bob.wait_for_items(&room_id, &opened, "the draft to be sent", |items| items.iter().find(|i| text_of(i) == Some("first draft")).and_then(sent)).await;
    let poll = bob.wait_for_items(&room_id, &opened, "the poll to be sent", |items| items.iter().find(|i| votes_of(i).is_some()).and_then(sent)).await;

    let room = theirs.room(&room_id).unwrap();
    room.apply_power_level_changes(RoomPowerLevelChanges { events_default: Some(100), ..Default::default() }).await.expect("only alice can send");

    timeline::toggle_reaction(&ours, &room_id, None, &draft, "👍").await.expect("in line");
    timeline::vote_poll(&ours, &room_id, None, &poll, "opt-0".into()).await.expect("in line");
    timeline::edit(&ours, &room_id, None, &draft, "second draft", false).await.expect("in line");
    timeline::end_poll(&ours, &room_id, None, &poll, "over".into()).await.expect("in line");
    let as_before = |items: &[TimelineItemDto]| {
        let draft = items.iter().find(|i| text_of(i) == Some("first draft"))?.event.as_ref()?;
        let (votes, ended) = items.iter().find_map(votes_of)?;
        // What was paged in is still there to scroll through.
        let oldest = items.iter().any(|i| text_of(i) == Some("item 1"));
        (oldest && !draft.is_edited && draft.reactions.is_empty() && votes == 0 && !ended).then_some(())
    };
    for what in [Refused::Reaction, Refused::Vote, Refused::Edit, Refused::PollEnd] {
        bob.recorder
            .wait_for(&format!("{what:?} to be refused"), |events| {
                events.iter().any(|e| matches!(e, Event::Refused { room_id: room, what: w } if *room == room_id.as_str() && *w == what)).then_some(())
            })
            .await;
    }
    bob.wait_for_items(&room_id, &opened, "everything to look as before", as_before).await;

    // Refused while nobody was there to notice: taken back on opening the room.
    timeline::close(&ours, &room_id, None).await.unwrap();
    timeline::open(&bob.host, &ours, &room_id, None).await.expect("bob's timeline");
    let queue = ours.room(&room_id).unwrap().send_queue();
    queue.set_enabled(false);
    timeline::edit(&ours, &room_id, None, &draft, "third draft", false).await.expect("in line");
    let store = ours.client.state_store();
    let waiting = store.load_send_queue_requests(&room_id).await.unwrap();
    assert_eq!(waiting.len(), 1, "only the edit is left");
    let refused = QueueWedgeError::GenericApiError { msg: "no".into() };
    store.update_send_queue_request_status(&room_id, &waiting[0].transaction_id, Some(refused)).await.unwrap();
    timeline::close(&ours, &room_id, None).await.unwrap();
    let items = timeline::open(&bob.host, &ours, &room_id, None).await.expect("bob's timeline");
    assert!(items.iter().any(|i| text_of(i) == Some("first draft")), "the edit is still shown");
    assert!(store.load_send_queue_requests(&room_id).await.unwrap().is_empty());
}

/// A file over the server's limit still says it wasn't sent when its room is
/// opened again, and can be removed.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_file_says_so_when_its_room_is_opened_again() {
    let Some(server) = homeserver() else { return };
    let alice = Person::register(&server, "hoarder").await;
    let core = alice.core().await;
    let room_id = alice.create_room("backups").await;
    timeline::open(&alice.host, &core, &room_id, None).await.expect("timeline");
    timeline::send_attachment_data(&core, &room_id, None, "everything.zip", None, vec![0; 51 << 20], None).await.expect("in line");
    alice.wait_for_failure(&room_id, "everything.zip").await;

    timeline::close(&core, &room_id, None).await.unwrap();
    alice.recorder.events.lock().unwrap().clear();
    timeline::open(&alice.host, &core, &room_id, None).await.expect("timeline");
    let (file, retried) = alice.wait_for_failure(&room_id, "everything.zip").await;
    assert!(!retried);
    timeline::remove_unsent(&core, &room_id, &file).await.expect("removed");
    timeline::remove_unsent(&core, &room_id, &file).await.expect_err("nothing is left to remove");
}

/// What was written offline goes out once the network is back, in order and
/// without a restart. What was still unsent on quitting goes out on the next
/// start, before anyone opens the room.
#[tokio::test(flavor = "multi_thread")]
async fn messages_written_offline_go_out_later() {
    let Some(server) = homeserver() else { return };
    let line = Line::to(&server).await;
    let alice = Person::register(&server, "above").await;
    let bob = Person::register(&line.url, "underground").await;
    let room_id = shared_room(&alice, &bob, serde_json::json!({ "name": "commute", "encrypted": true })).await;
    timeline::open(&alice.host, &alice.core().await, &room_id, None).await.expect("alice's timeline");
    timeline::open(&bob.host, &bob.core().await, &room_id, None).await.expect("bob's timeline");

    line.up.send_replace(false);
    bob.send(&room_id, "in a tunnel").await;
    bob.send(&room_id, "still in it").await;
    let (_, retried) = bob.wait_for_failure(&room_id, "in a tunnel").await;
    assert!(retried);
    bob.recorder
        .wait_for("sync to notice", |events| {
            events.iter().any(|e| matches!(e, Event::SyncStatus(s) if s.state == horo_core::dto::SyncState::Offline)).then_some(())
        })
        .await;
    line.up.send_replace(true);
    let first = alice.wait_for_message(&room_id, "in a tunnel").await;
    let second = alice.wait_for_message(&room_id, "still in it").await;
    assert!(first.timestamp <= second.timestamp);

    line.up.send_replace(false);
    bob.send(&room_id, "left behind").await;
    bob.wait_for_failure(&room_id, "left behind").await;
    bob.state.take().await.expect("a live session").shutdown().await;
    line.up.send_replace(true);
    let relaunched = AppState::default();
    auth::restore(bob.host.clone(), &relaunched, bob.dir()).await.expect("restore").expect("a saved session");
    alice.wait_for_message(&room_id, "left behind").await;
}

/// A way to the homeserver that can be cut, as losing the network does.
struct Line {
    url: String,
    up: tokio::sync::watch::Sender<bool>,
}

impl Line {
    async fn to(server: &str) -> Line {
        use tokio::net::{TcpListener, TcpStream};

        let far = server.trim_start_matches("http://").trim_end_matches('/').to_owned();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let line = Line { url: format!("http://{}", listener.local_addr().unwrap()), up: tokio::sync::watch::Sender::new(true) };
        let up = line.up.clone();
        tokio::spawn(async move {
            while let Ok((mut near, _)) = listener.accept().await {
                let (far, mut up) = (far.clone(), up.subscribe());
                tokio::spawn(async move {
                    let mut far = TcpStream::connect(far).await.unwrap();
                    tokio::select! {
                        biased;
                        _ = up.wait_for(|up| !up) => {}
                        _ = tokio::io::copy_bidirectional(&mut near, &mut far) => {}
                    }
                });
            }
        });
        line
    }
}

impl Person {
    /// The same account signed in on another device.
    async fn second_device(&self, server: &str) -> Person {
        let recorder = Arc::new(Recorder::default());
        let host: Host = recorder.clone();
        let state = AppState::default();
        let data_dir = tempfile::tempdir().unwrap();
        let localpart = self.info.user_id.trim_start_matches('@').split(':').next().unwrap().to_owned();
        let info = auth::login_password(host.clone(), &state, data_dir.path(), server, &localpart, PASSWORD)
            .await
            .expect("login");
        Person { state, recorder, host, data_dir, info }
    }

    /// Wait until this device knows of `device_id` on its own account.
    async fn wait_for_device(&self, device_id: &str) {
        let core = self.core().await;
        let deadline = tokio::time::Instant::now() + PATIENCE;
        while !verification::own_devices(&core).await.unwrap().iter().any(|d| d.device_id == device_id) {
            assert!(tokio::time::Instant::now() < deadline, "timed out waiting for device {device_id}");
            tokio::time::sleep(Duration::from_millis(500)).await;
            // Ask, rather than count on a busy server announcing it in time.
            let _ = core.client.encryption().request_user_identity(core.client.user_id().unwrap()).await;
        }
    }

    async fn press_verify(&self) {
        verification::request(&self.host, &self.core().await, None).await.expect("verify");
    }

    async fn wait_for_incoming(&self) -> VerificationRequestDto {
        self.recorder
            .wait_for("an incoming verification", |events| {
                events.iter().find_map(|e| match e {
                    Event::VerificationRequest(r) if !r.we_started => Some(r.clone()),
                    _ => None,
                })
            })
            .await
    }

    /// Wait for an incoming request other than `not` that's still open.
    async fn wait_for_live_incoming(&self, not: &str) -> String {
        self.recorder
            .wait_for("an incoming verification that isn't cancelled", |events| {
                let cancelled = |id: &str| {
                    events.iter().any(|e| {
                        matches!(e, Event::VerificationRequestUpdate(r) if r.flow_id == id && r.state == RequestState::Cancelled)
                    })
                };
                events.iter().find_map(|e| match e {
                    Event::VerificationRequest(r)
                        if !r.we_started && r.flow_id != not && r.state == RequestState::Requested && !cancelled(&r.flow_id) =>
                    {
                        Some(r.flow_id.clone())
                    }
                    _ => None,
                })
            })
            .await
    }

    async fn wait_for_emoji(&self, flow_id: &str) -> Vec<SasEmoji> {
        self.recorder
            .wait_for("the emoji", |events| {
                events.iter().find_map(|e| match e {
                    Event::VerificationRequestUpdate(r) if r.flow_id == flow_id && r.state == RequestState::Cancelled => {
                        panic!("verification cancelled: {:?} by us: {:?}", r.cancel_code, r.cancelled_by_us)
                    }
                    Event::SasUpdate(s) if s.flow_id == flow_id => s.emoji.clone(),
                    _ => None,
                })
            })
            .await
    }

    async fn wait_until_verified(&self, flow_id: &str) {
        self.recorder
            .wait_for("the verification to finish", |events| {
                events
                    .iter()
                    .any(|e| matches!(e, Event::SasUpdate(s) if s.flow_id == flow_id && s.state == SasStage::Done))
                    .then_some(())
            })
            .await;
    }
}

/// An account on two devices that know about each other, and can verify.
async fn two_devices(server: &str) -> (Person, Person) {
    let laptop = Person::register(server, "verify").await;
    let encryption = laptop.core().await.client.encryption();
    encryption.wait_for_e2ee_initialization_tasks().await;
    encryption.bootstrap_cross_signing(None).await.expect("cross-signing keys");
    let phone = laptop.second_device(server).await;
    laptop.wait_for_device(&phone.info.device_id).await;
    phone.wait_for_device(&laptop.info.device_id).await;
    (laptop, phone)
}

/// Compare the emoji on both, say they match, and see both finish.
async fn finish_verifying(laptop: Person, phone: Person, flow_id: &str) {
    let (theirs, ours) = tokio::join!(laptop.wait_for_emoji(flow_id), phone.wait_for_emoji(flow_id));
    let symbols = |list: &[SasEmoji]| list.iter().map(|e| e.symbol.clone()).collect::<Vec<_>>();
    assert_eq!(symbols(&theirs), symbols(&ours));

    let user = &laptop.info.user_id;
    verification::confirm(&*laptop.core().await, user, flow_id).await.expect("confirm on the laptop");
    verification::confirm(&*phone.core().await, user, flow_id).await.expect("confirm on the phone");
    tokio::join!(laptop.wait_until_verified(flow_id), phone.wait_until_verified(flow_id));

    for person in [laptop, phone] {
        if let Some(core) = person.state.take().await {
            core.shutdown().await;
        }
    }
}

/// Pressing "verify" on both devices, one after the other: the second press
/// answers the first. It used to cancel it and start another, so the two
/// devices took turns cancelling each other and never showed any emoji.
#[tokio::test(flavor = "multi_thread")]
async fn pressing_verify_on_both_devices_verifies_them() {
    let Some(server) = homeserver() else { return };
    let (laptop, phone) = two_devices(&server).await;

    laptop.press_verify().await;
    let flow = phone.wait_for_incoming().await;
    phone.press_verify().await;

    finish_verifying(laptop, phone, &flow.flow_id).await;
}

/// The same with another app on the other device, one that answers a request
/// by sending its own. The SDK cancels both, so horo asks once more.
#[tokio::test(flavor = "multi_thread")]
async fn an_app_that_asks_back_can_still_be_verified() {
    let Some(server) = homeserver() else { return };
    let (laptop, phone) = two_devices(&server).await;

    phone.press_verify().await;
    let first = laptop.wait_for_incoming().await;

    // Straight through the SDK, as an app without horo's handling does.
    let core = laptop.core().await;
    let user = core.client.user_id().unwrap().to_owned();
    let device = core.client.encryption().get_device(&user, phone.info.device_id.as_str().into()).await.unwrap().unwrap();
    device.request_verification().await.expect("the other app's own request");

    let again = laptop.wait_for_live_incoming(&first.flow_id).await;
    verification::accept(&core, user.as_str(), &again).await.expect("accept");
    drop(core);
    finish_verifying(laptop, phone, &again).await;
}

/// Both pressed at the same moment, both running horo: exactly one asks again.
#[tokio::test(flavor = "multi_thread")]
async fn pressing_verify_at_the_same_moment_still_verifies() {
    let Some(server) = homeserver() else { return };
    let (laptop, phone) = two_devices(&server).await;

    tokio::join!(laptop.press_verify(), phone.press_verify());

    // Long enough for both to have cancelled and one to have asked again. Only
    // a test could accept inside that moment.
    tokio::time::sleep(Duration::from_secs(8)).await;

    // Whichever is asked in the end accepts, as the person holding it would.
    let (flow_id, asked) = tokio::select! {
        id = laptop.wait_for_live_incoming("") => (id, &laptop),
        id = phone.wait_for_live_incoming("") => (id, &phone),
    };
    verification::accept(&*asked.core().await, &asked.info.user_id, &flow_id).await.expect("accept");
    finish_verifying(laptop, phone, &flow_id).await;
}

impl Person {
    async fn open_thread(&self, room_id: &RoomId, root: &str) {
        let core = self.core().await;
        timeline::open(&self.host, &core, room_id, Some(root.to_owned())).await.expect("the thread");
        timeline::paginate_back(&core, room_id, Some(root)).await.expect("its older replies");
    }

    async fn reply(&self, room_id: &RoomId, root: &str, body: &str) {
        let options: SendOptions = serde_json::from_value(serde_json::json!({ "body": body, "threadRoot": root })).unwrap();
        timeline::send(&*self.core().await, room_id, options).await.expect("reply sent");
    }

    /// Wait for a text message with this body in an open thread.
    async fn wait_in_thread(&self, room_id: &RoomId, root: &str, body: &str) {
        let key = timeline::timeline_key(room_id, Some(root));
        let there = |event: &Event| matches!(event, Event::Timeline(update) if update.room_id == key && update.diffs.iter().flat_map(diff_values).any(|item| text_of(item) == Some(body)));
        self.recorder.wait_for(&format!("{body:?} in the thread"), |events| events.iter().any(there).then_some(())).await;
    }

    /// Wait until the room shows this many replies on a thread's first message.
    async fn wait_for_replies(&self, room_id: &RoomId, root: &str, count: u32) {
        let shown = |item: &TimelineItemDto| item.event.as_ref().is_some_and(|e| e.event_id.as_deref() == Some(root) && e.thread_summary.as_ref().is_some_and(|t| t.num_replies == count));
        let there = |event: &Event| matches!(event, Event::Timeline(update) if update.room_id == room_id.as_str() && update.diffs.iter().flat_map(diff_values).any(shown));
        self.recorder.wait_for(&format!("{count} replies on the message"), |events| events.iter().any(there).then_some(())).await;
    }
}

/// A message both see in a room they both have open, for a thread to start on.
async fn thread_start(host: &Person, guest: &Person) -> (OwnedRoomId, String) {
    let room_id = shared_room(host, guest, serde_json::json!({ "name": "threads" })).await;
    for who in [host, guest] {
        timeline::open(&who.host, &who.core().await, &room_id, None).await.expect("the room's timeline");
    }
    guest.send(&room_id, "root").await;
    let root = host.wait_for_message(&room_id, "root").await.event.unwrap().event_id.unwrap();
    (room_id, root)
}

#[tokio::test(flavor = "multi_thread")]
async fn an_open_thread_gets_new_replies() {
    let Some(server) = homeserver() else { return };
    let alice = Person::register(&server, "reader").await;
    let bob = Person::register(&server, "replier").await;
    let (room_id, root) = thread_start(&alice, &bob).await;
    alice.open_thread(&room_id, &root).await;
    bob.open_thread(&room_id, &root).await;

    for n in 1..=2 {
        let body = format!("reply {n}");
        bob.reply(&room_id, &root, &body).await;
        alice.wait_in_thread(&room_id, &root, &body).await;
        alice.wait_for_replies(&room_id, &root, n).await;
    }
}

/// More replies than a page holds came in before the thread was opened.
#[tokio::test(flavor = "multi_thread")]
async fn a_busy_thread_opened_late_still_has_its_start() {
    let Some(server) = homeserver() else { return };
    let alice = Person::register(&server, "late").await;
    let bob = Person::register(&server, "busy").await;
    let (room_id, root) = thread_start(&alice, &bob).await;
    bob.open_thread(&room_id, &root).await;

    for n in 1..=u32::from(timeline::PAGE_SIZE) + 5 {
        bob.reply(&room_id, &root, &format!("reply {n}")).await;
        // Few enough at a time that sync doesn't skip any.
        if n % 15 == 0 {
            alice.wait_for_replies(&room_id, &root, n).await;
        }
    }
    alice.open_thread(&room_id, &root).await;
    alice.wait_in_thread(&room_id, &root, "root").await;
}

/// A server in front of `server` that says how much is unread, which Synapse
/// always puts at 0 in this sync. It counts as Continuwuity does: every message
/// from someone else, in a thread or not, until a read receipt or a message of
/// your own. Good for one person in one room.
async fn counting_unread(server: &str) -> String {
    use axum::{body, extract::Request, http::header};

    #[derive(Default)]
    struct Unread {
        count: u64,
        seen: HashSet<String>,
        /// The room a receipt was sent in, until the sync has said so.
        read: Option<String>,
    }

    let (client, server, unread) = (reqwest::Client::new(), server.to_owned(), Arc::new(Mutex::new(Unread::default())));
    let app = axum::Router::new().fallback(move |request: Request| {
        let (client, server, unread) = (client.clone(), server.clone(), unread.clone());
        async move {
            let (mut parts, body) = request.into_parts();
            // A compressed answer couldn't be read here.
            parts.headers.remove(header::ACCEPT_ENCODING);
            let path = parts.uri.path().replace("%3A", ":");
            if let Some((room, _)) = path.split_once("/receipt/") {
                let mut unread = unread.lock().unwrap();
                unread.count = 0;
                unread.read = room.rsplit('/').next().map(str::to_owned);
            }
            let body = body::to_bytes(body, usize::MAX).await.unwrap();
            let answer = client.request(parts.method, format!("{server}{}", parts.uri)).headers(parts.headers).body(body).send().await.unwrap();
            let (status, mut body) = (answer.status(), answer.bytes().await.unwrap());
            // The encryption sync has the same address, but no list of rooms.
            if path.ends_with("/sync")
                && let Ok(mut sync) = serde_json::from_slice::<serde_json::Value>(&body)
                && sync["lists"]["all_rooms"].is_object()
                && let Some(rooms) = sync["rooms"].as_object_mut()
            {
                let Unread { count, seen, read } = &mut *unread.lock().unwrap();
                if let Some(room) = read.take() {
                    rooms.entry(room).or_insert_with(|| serde_json::json!({}));
                }
                for room in rooms.values_mut() {
                    for event in room.get("timeline").and_then(|t| t.as_array()).into_iter().flatten() {
                        if event["type"] == "m.room.message" && seen.insert(event["event_id"].to_string()) {
                            *count = if event["unsigned"]["transaction_id"].is_string() { 0 } else { *count + 1 };
                        }
                    }
                    room["notification_count"] = (*count).into();
                }
                body = serde_json::to_vec(&sync).unwrap().into();
            }
            (status, [(header::CONTENT_TYPE, "application/json")], body)
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    url
}

/// The room's timeline leaves replies in threads out, but they count.
#[tokio::test(flavor = "multi_thread")]
async fn a_reply_in_a_thread_doesnt_leave_the_room_unread() {
    let Some(server) = homeserver() else { return };
    let alice = Person::register(&counting_unread(&server).await, "counted").await;
    let bob = Person::register(&server, "replier").await;
    let (room_id, root) = thread_start(&alice, &bob).await;
    let core = alice.core().await;
    alice.open_thread(&room_id, &root).await;
    bob.open_thread(&room_id, &root).await;

    // Reading the room, first a message of its own and then a reply.
    for what in ["the message", "the reply"] {
        alice.wait_for_room(&room_id, &format!("{what} to count"), |r| r.notification_count == 1).await;
        timeline::mark_as_read(&core, &room_id, None).await.expect("marked as read");
        alice.wait_for_room(&room_id, &format!("{what} to be read"), |r| !r.has_unread).await;
        bob.reply(&room_id, &root, what).await;
    }

    // Answering it, when that's sent before the sync brings it back.
    alice.wait_for_room(&room_id, "the last reply to count", |r| r.notification_count == 1).await;
    core.sync_service.stop().await;
    alice.reply(&room_id, &root, "answer").await;
    let sent = |item: &TimelineItemDto| text_of(item) == Some("answer") && item.event.as_ref().is_some_and(|e| e.event_id.is_some());
    let there = |event: &Event| matches!(event, Event::Timeline(update) if update.diffs.iter().flat_map(diff_values).any(sent));
    alice.recorder.wait_for("the answer to be sent", |events| events.iter().any(there).then_some(())).await;
    core.sync_service.start().await;
    alice.wait_for_room(&room_id, "the answer to clear the count", |r| !r.has_unread).await;
}

/// With a thread open the room's own timeline is closed: what's in the thread
/// is being read, what's said beside it isn't.
#[tokio::test(flavor = "multi_thread")]
async fn an_open_thread_is_read_but_not_the_room_behind_it() {
    let Some(server) = homeserver() else { return };
    let alice = Person::register(&counting_unread(&server).await, "inthread").await;
    let bob = Person::register(&server, "replier").await;
    let (room_id, root) = thread_start(&alice, &bob).await;
    let core = alice.core().await;
    bob.open_thread(&room_id, &root).await;
    let counted = async |what: &str, count: u64| {
        alice.wait_for_room(&room_id, &format!("{what} to make it {count} unread"), |r| r.notification_count == count).await;
    };
    counted("the first message", 1).await;
    timeline::mark_as_read(&core, &room_id, None).await.expect("the room marked as read");
    alice.wait_for_room(&room_id, "the first message to be read", |r| !r.has_unread).await;

    // As the app does it: the thread takes the room's place.
    alice.open_thread(&room_id, &root).await;
    timeline::close(&core, &room_id, None).await.unwrap();
    for body in ["one", "two"] {
        bob.reply(&room_id, &root, body).await;
        alice.wait_in_thread(&room_id, &root, body).await;
        counted(body, 1).await;
        timeline::mark_as_read(&core, &room_id, Some(&root)).await.expect("the thread marked as read");
        alice.wait_for_room(&room_id, &format!("{body} to be read"), |r| !r.has_unread).await;
    }

    // Nobody has seen this one, so reading on in the thread leaves it unread.
    bob.send(&room_id, "beside the thread").await;
    counted("the message beside it", 1).await;
    for (body, count) in [("three", 2), ("four", 3)] {
        bob.reply(&room_id, &root, body).await;
        alice.wait_in_thread(&room_id, &root, body).await;
        counted(body, count).await;
        timeline::mark_as_read(&core, &room_id, Some(&root)).await.expect("the thread marked as read");
    }
}
