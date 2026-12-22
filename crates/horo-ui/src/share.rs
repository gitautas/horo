//! iOS's share sheet: where an iPhone saves a picture to Photos and anything
//! to Files, or hands it to another app.

use std::{cell::Cell, path::Path};

use block2::RcBlock;
use objc2::{
    MainThreadMarker, class, msg_send,
    rc::{Allocated, Retained},
    runtime::{AnyObject, Bool},
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{NSArray, NSError, NSString, NSURL};
use tokio::sync::oneshot;

type Saved = Result<bool, String>;

/// Offer `file` in the share sheet, by its own name, over whatever is on
/// screen. Once the sheet is gone: whether the file was saved. Not when the
/// sheet was only closed, nor when another app got it, which says so itself.
///
/// On the main thread, and not while gpui is busy with an event: the sheet
/// puts the keyboard away, which the window hears about at once.
pub async fn save_file(file: &Path) -> Saved {
    let (answer, answered) = oneshot::channel();
    show(file, answer)?;
    // The sheet owns `answer`: gone without a word, it was closed.
    answered.await.unwrap_or(Ok(false))
}

fn show(file: &Path, answer: oneshot::Sender<Saved>) -> Result<(), String> {
    MainThreadMarker::new().ok_or("the share sheet didn't open")?;
    let url = NSURL::from_file_path(file).ok_or("the share sheet didn't open")?;
    let presenter = on_top().ok_or("the share sheet didn't open")?;
    let answer = Cell::new(Some(answer));
    let done = RcBlock::new(move |activity: *mut NSString, completed: Bool, _: *mut NSArray, error: *mut NSError| {
        // SAFETY: UIKit passes each of these valid for the call, or nil.
        let (activity, error) = unsafe { (activity.as_ref(), error.as_ref()) };
        let saved = match (error, activity) {
            (Some(error), _) => Err(error.localizedDescription().to_string()),
            (None, Some(activity)) if completed.as_bool() => Ok(saves(&activity.to_string())),
            // Backed out of one of its choices: the sheet may still be open.
            (None, Some(_)) => return,
            (None, None) => Ok(false),
        };
        if let Some(answer) = answer.take() {
            let _ = answer.send(saved);
        }
    });
    // SAFETY: UIKit's own methods with arguments of the types they take, on
    // the main thread.
    unsafe {
        let items = NSArray::from_retained_slice(&[url]);
        let sheet: Allocated<AnyObject> = msg_send![class!(UIActivityViewController), alloc];
        let sheet: Retained<AnyObject> = msg_send![sheet, initWithActivityItems: &*items, applicationActivities: None::<&AnyObject>];
        let _: () = msg_send![&*sheet, setCompletionWithItemsHandler: &*done];
        // An iPad shows it as a popover, and throws unless it's anchored to
        // something: the middle of the screen, without an arrow.
        let popover: Option<Retained<AnyObject>> = msg_send![&*sheet, popoverPresentationController];
        if let Some(popover) = popover {
            let view: Retained<AnyObject> = msg_send![&*presenter, view];
            let bounds: CGRect = msg_send![&*view, bounds];
            let middle = CGPoint { x: bounds.origin.x + bounds.size.width / 2., y: bounds.origin.y + bounds.size.height / 2. };
            let _: () = msg_send![&*popover, setSourceView: &*view];
            let _: () = msg_send![&*popover, setSourceRect: CGRect { origin: middle, size: CGSize { width: 0., height: 0. } }];
            let _: () = msg_send![&*popover, setPermittedArrowDirections: 0usize];
        }
        let _: () = msg_send![&*presenter, presentViewController: &*sheet, animated: true, completion: None::<&block2::Block<dyn Fn()>>];
    }
    Ok(())
}

/// Whether a choice in the sheet keeps the file on the phone, by the name
/// UIKit has for it.
fn saves(activity: &str) -> bool {
    activity.ends_with(".SaveToCameraRoll") || activity.ends_with(".SaveToFiles")
}

/// The view controller nothing covers.
fn on_top() -> Option<Retained<AnyObject>> {
    // SAFETY: UIKit's own accessors, on the main thread (see `show`).
    unsafe {
        let app: Option<Retained<AnyObject>> = msg_send![class!(UIApplication), sharedApplication];
        let window: Option<Retained<AnyObject>> = msg_send![&*app?, keyWindow];
        let mut top: Retained<AnyObject> = {
            let root: Option<Retained<AnyObject>> = msg_send![&*window?, rootViewController];
            root?
        };
        while let Some(over) = {
            let over: Option<Retained<AnyObject>> = msg_send![&*top, presentedViewController];
            over
        } {
            top = over;
        }
        Some(top)
    }
}
