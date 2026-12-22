//! iOS's sheet for signing in on a web page. It stays over horo, where a
//! browser would put horo in the background: iOS then stops it listening for
//! the page to come back.

use std::{cell::RefCell, sync::Mutex};

use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::{
    DefinedClass, MainThreadMarker, MainThreadOnly, class, define_class, msg_send,
    rc::{Allocated, Retained},
    runtime::{AnyObject, NSObject, NSObjectProtocol},
};
use objc2_foundation::{NSError, NSString, NSURL};
use tokio::sync::oneshot;

#[link(name = "AuthenticationServices", kind = "framework")]
unsafe extern "C" {}

/// ASWebAuthenticationSessionErrorCodeCanceledLogin: the sheet was closed, or
/// iOS's question before it was answered with no.
const CANCELLED: isize = 1;

type Answer = Result<String, String>;

thread_local! {
    /// The sheet on screen: it goes away when nothing holds on to it, and it
    /// doesn't hold on to its anchor.
    static OPEN: RefCell<Option<(Retained<AnyObject>, Retained<Anchor>)>> = const { RefCell::new(None) };
}

define_class!(
    // SAFETY: NSObject asks nothing of its subclasses.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "HoroSignInAnchor"]
    #[ivars = Retained<AnyObject>]
    struct Anchor;

    unsafe impl NSObjectProtocol for Anchor {}

    // ASWebAuthenticationPresentationContextProviding
    impl Anchor {
        #[unsafe(method_id(presentationAnchorForWebAuthenticationSession:))]
        fn window(&self, _session: &AnyObject) -> Retained<AnyObject> {
            self.ivars().clone()
        }
    }
);

impl Anchor {
    fn new(window: Retained<AnyObject>, main_thread: MainThreadMarker) -> Retained<Anchor> {
        let this = Anchor::alloc(main_thread).set_ivars(window);
        // SAFETY: NSObject's own init.
        unsafe { msg_send![super(this), init] }
    }
}

/// Show `page` in the sheet until it goes to an address of `scheme`'s: that
/// address. From any thread.
pub fn sign_in_at(page: &str, scheme: &str) -> oneshot::Receiver<Answer> {
    let (answer, answered) = oneshot::channel();
    let (page, scheme) = (page.to_owned(), scheme.to_owned());
    DispatchQueue::main().exec_async(move || show(&page, &scheme, answer));
    answered
}

/// `answer` is dropped when the sheet can't be shown.
fn show(page: &str, scheme: &str, answer: oneshot::Sender<Answer>) {
    let Some(main_thread) = MainThreadMarker::new() else { return };
    let Some(page) = NSURL::URLWithString(&NSString::from_str(page)) else { return };
    // SAFETY: UIKit's own accessors, on the main thread.
    let window: Option<Retained<AnyObject>> = unsafe {
        let app: Option<Retained<AnyObject>> = msg_send![class!(UIApplication), sharedApplication];
        app.and_then(|app| msg_send![&*app, keyWindow])
    };
    let Some(window) = window else { return };
    let answer = Mutex::new(Some(answer));
    let done = RcBlock::new(move |back: *mut NSURL, error: *mut NSError| {
        // SAFETY: each is valid for the call, or nil.
        let (back, error) = unsafe { (back.as_ref(), error.as_ref()) };
        let outcome = match (back.and_then(|url| url.absoluteString()), error) {
            (Some(url), _) => Ok(url.to_string()),
            (None, Some(error)) if error.code() != CANCELLED => Err(error.localizedDescription().to_string()),
            (None, _) => Err("it was closed before you were signed in".to_owned()),
        };
        if let Some(answer) = answer.lock().ok().and_then(|mut answer| answer.take()) {
            let _ = answer.send(outcome);
        }
        // Not from under the sheet: this is it calling.
        DispatchQueue::main().exec_async(|| drop(OPEN.take()));
    });
    let anchor = Anchor::new(window, main_thread);
    // SAFETY: the session's own methods with arguments of the types they
    // take, on the main thread.
    let (session, started) = unsafe {
        let session: Allocated<AnyObject> = msg_send![class!(ASWebAuthenticationSession), alloc];
        let session: Retained<AnyObject> =
            msg_send![session, initWithURL: &*page, callbackURLScheme: &*NSString::from_str(scheme), completionHandler: &*done];
        let _: () = msg_send![&*session, setPresentationContextProvider: &*anchor];
        let started: bool = msg_send![&*session, start];
        (session, started)
    };
    if started {
        OPEN.set(Some((session, anchor)));
    }
}
