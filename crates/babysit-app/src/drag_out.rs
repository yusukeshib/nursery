//! Dragging files out of the Mac app (to the Finder, the Desktop, Mail,
//! ...). GPUI drags only inside its windows, so the app starts AppKit's
//! drag itself, from the mouse-dragged event GPUI is handling:
//!
//! - a file this machine has (an image of the transcript, written to a
//!   temporary file first) is dragged as its file URL;
//! - a file on a session's host is dragged as a file promise
//!   (`NSFilePromiseProvider`): the app downloads it where it is dropped,
//!   once it is, on a background queue.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::Result;
use gpui_kit::Window;
use objc2::rc::Retained;
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2::{AllocAnyThread, DefinedClass as _, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSApplication, NSDragOperation, NSDraggingContext, NSDraggingItem, NSDraggingSession,
    NSDraggingSource, NSEventType, NSFilePromiseProvider, NSFilePromiseProviderDelegate, NSImage,
    NSPasteboardWriting, NSView, NSWorkspace,
};
use objc2_foundation::{
    MainThreadMarker, NSArray, NSData, NSError, NSObject, NSOperationQueue, NSPoint, NSRect,
    NSSize, NSString, NSURL,
};
use objc2_uniform_type_identifiers::UTType;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

/// Writes a promised file to the path it is given.
pub type Fetch = Box<dyn FnOnce(&Path) -> Result<()> + Send>;

/// What is dragged.
pub enum DragItem {
    /// A file on this machine; `icon` is image data to show while dragging
    /// (the file's icon when `None` or unreadable).
    File {
        path: PathBuf,
        icon: Option<Vec<u8>>,
    },
    /// A file named `name` that `fetch` writes once it is dropped.
    Promise { name: String, fetch: Fetch },
}

/// Starts dragging `item` out of `window`, from the mouse-dragged event
/// being handled. Returns whether a drag began (not when no such event is
/// current or the window has no AppKit view).
pub fn begin(window: &Window, item: DragItem) -> bool {
    let Some(mtm) = MainThreadMarker::new() else {
        return false;
    };
    let view = match HasWindowHandle::window_handle(window).map(|h| h.as_raw()) {
        Ok(RawWindowHandle::AppKit(h)) => h.ns_view,
        _ => return false,
    };
    // SAFETY: GPUI's window hands out its live NSView.
    let view: &NSView = unsafe { view.cast::<NSView>().as_ref() };
    let Some(event) = NSApplication::sharedApplication(mtm).currentEvent() else {
        return false;
    };
    if event.r#type() != NSEventType::LeftMouseDragged {
        return false;
    }
    let (writer, icon): (Retained<ProtocolObject<dyn NSPasteboardWriting>>, _) = match item {
        DragItem::File { path, icon } => {
            let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
            let image = icon
                .as_deref()
                .and_then(image_from_data)
                .unwrap_or_else(|| {
                    NSWorkspace::sharedWorkspace()
                        .iconForFile(&NSString::from_str(&path.to_string_lossy()))
                });
            (ProtocolObject::from_retained(url), image)
        }
        DragItem::Promise { name, fetch } => {
            let ty = content_type(&name);
            let icon = NSWorkspace::sharedWorkspace().iconForContentType(&ty);
            let delegate = PromiseDelegate::new(name, fetch);
            let provider = NSFilePromiseProvider::initWithFileType_delegate(
                NSFilePromiseProvider::alloc(),
                &ty.identifier(),
                ProtocolObject::from_ref(&*delegate),
            );
            // The provider holds its delegate weakly: kept until it has
            // written the file, or the drag ended without a drop.
            CURRENT_PROMISE.set(Some(Retained::as_ptr(&delegate) as usize));
            PENDING.lock().unwrap().push(delegate);
            (ProtocolObject::from_retained(provider), icon)
        }
    };
    let drag = NSDraggingItem::initWithPasteboardWriter(NSDraggingItem::alloc(), &writer);
    let at = view.convertPoint_fromView(event.locationInWindow(), None);
    let size = thumbnail_size(icon.size());
    icon.setSize(size);
    let frame = NSRect::new(
        NSPoint::new(at.x - size.width / 2., at.y - size.height / 2.),
        size,
    );
    // SAFETY: an NSImage is valid dragging contents.
    unsafe { drag.setDraggingFrame_contents(frame, Some(&icon)) };
    let source = DragSource::shared(mtm);
    view.beginDraggingSessionWithItems_event_source(
        &NSArray::from_retained_slice(&[drag]),
        &event,
        ProtocolObject::from_ref(&*source),
    );
    true
}

/// At most 128 points each way, the aspect kept (an icon's 32 points at
/// least).
fn thumbnail_size(s: NSSize) -> NSSize {
    if s.width <= 0. || s.height <= 0. {
        return NSSize::new(64., 64.);
    }
    let scale = (128. / s.width.max(s.height))
        .min(1.)
        .max(32. / s.width.max(s.height));
    NSSize::new(s.width * scale, s.height * scale)
}

fn image_from_data(bytes: &[u8]) -> Option<Retained<NSImage>> {
    NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(bytes))
}

/// The type of a file named `name`, from its extension (data when unknown).
fn content_type(name: &str) -> Retained<UTType> {
    name.rsplit_once('.')
        .and_then(|(_, ext)| UTType::typeWithFilenameExtension(&NSString::from_str(ext)))
        .unwrap_or_else(|| {
            UTType::typeWithIdentifier(&NSString::from_str("public.data"))
                .expect("public.data is a system type")
        })
}

/// Promises whose file is not written yet.
static PENDING: Mutex<Vec<Retained<PromiseDelegate>>> = Mutex::new(Vec::new());

thread_local! {
    /// The promise of the drag in progress (its address in [`PENDING`]).
    static CURRENT_PROMISE: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

struct PromiseIvars {
    name: String,
    fetch: Mutex<Option<Fetch>>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; the class adds no
    // Drop, and its ivars are Send and Sync.
    #[unsafe(super(NSObject))]
    #[thread_kind = AllocAnyThread]
    #[name = "BabysitAppFilePromise"]
    #[ivars = PromiseIvars]
    struct PromiseDelegate;

    unsafe impl NSObjectProtocol for PromiseDelegate {}

    unsafe impl NSFilePromiseProviderDelegate for PromiseDelegate {
        #[unsafe(method_id(filePromiseProvider:fileNameForType:))]
        fn file_name(
            &self,
            _provider: &NSFilePromiseProvider,
            _file_type: &NSString,
        ) -> Retained<NSString> {
            NSString::from_str(&self.ivars().name)
        }

        #[unsafe(method(filePromiseProvider:writePromiseToURL:completionHandler:))]
        fn write(
            &self,
            _provider: &NSFilePromiseProvider,
            url: &NSURL,
            completion: &block2::DynBlock<dyn Fn(*mut NSError)>,
        ) {
            let fetch = self.ivars().fetch.lock().unwrap().take();
            let result = match (fetch, url.path()) {
                (Some(fetch), Some(path)) => fetch(Path::new(&path.to_string())),
                (None, _) => Err(anyhow::anyhow!("the file was already written")),
                (_, None) => Err(anyhow::anyhow!("the drop target is not a file")),
            };
            match result {
                Ok(()) => completion.call((std::ptr::null_mut(),)),
                Err(e) => {
                    eprintln!("babysit-app: {}: {e:#}", self.ivars().name);
                    let error = ns_error(&format!("{e:#}"));
                    completion.call((Retained::as_ptr(&error) as *mut NSError,));
                }
            }
            let me: *const Self = self;
            PENDING
                .lock()
                .unwrap()
                .retain(|d| !std::ptr::eq(Retained::as_ptr(d), me));
        }

        /// Not the main queue (the default): a download takes a while.
        #[unsafe(method_id(operationQueueForFilePromiseProvider:))]
        fn queue(&self, _provider: &NSFilePromiseProvider) -> Retained<NSOperationQueue> {
            NSOperationQueue::new()
        }
    }
);

// SAFETY: the ivars are Send and Sync, and NSObject's are thread-safe.
unsafe impl Send for PromiseDelegate {}
unsafe impl Sync for PromiseDelegate {}

impl PromiseDelegate {
    fn new(name: String, fetch: Fetch) -> Retained<Self> {
        let this = Self::alloc().set_ivars(PromiseIvars {
            name,
            fetch: Mutex::new(Some(fetch)),
        });
        // SAFETY: NSObject's designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}

/// An NSError whose description is `message`, for the Finder to show.
fn ns_error(message: &str) -> Retained<NSError> {
    use objc2::runtime::AnyObject;
    use objc2_foundation::{NSDictionary, NSErrorUserInfoKey, NSLocalizedDescriptionKey};
    // SAFETY: a static NSString key.
    let key = unsafe { NSLocalizedDescriptionKey };
    let text: Retained<AnyObject> = NSString::from_str(message).into();
    let info =
        NSDictionary::<NSErrorUserInfoKey, AnyObject>::from_retained_objects(&[key], &[text]);
    // SAFETY: a valid domain, code and user info (string values).
    unsafe {
        NSError::errorWithDomain_code_userInfo(&NSString::from_str("babysit-app"), 1, Some(&info))
    }
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; no ivars, no Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "BabysitAppDragSource"]
    struct DragSource;

    unsafe impl NSObjectProtocol for DragSource {}

    unsafe impl NSDraggingSource for DragSource {
        #[unsafe(method(draggingSession:sourceOperationMaskForDraggingContext:))]
        fn operations(
            &self,
            _session: &NSDraggingSession,
            context: NSDraggingContext,
        ) -> NSDragOperation {
            if context == NSDraggingContext::OutsideApplication {
                NSDragOperation::Copy
            } else {
                NSDragOperation::None
            }
        }

        #[unsafe(method(draggingSession:endedAtPoint:operation:))]
        fn ended(&self, _session: &NSDraggingSession, _at: NSPoint, operation: NSDragOperation) {
            // No drop: this drag's promise will not be asked for.
            let promise = CURRENT_PROMISE.take();
            if let Some(p) = promise.filter(|_| operation == NSDragOperation::None) {
                PENDING
                    .lock()
                    .unwrap()
                    .retain(|d| Retained::as_ptr(d) as usize != p);
            }
        }
    }
);

impl DragSource {
    fn shared(mtm: MainThreadMarker) -> Retained<Self> {
        thread_local! {
            static SOURCE: std::cell::OnceCell<Retained<DragSource>> =
                const { std::cell::OnceCell::new() };
        }
        SOURCE.with(|s| {
            s.get_or_init(|| {
                let this = Self::alloc(mtm).set_ivars(());
                // SAFETY: NSObject's designated initializer.
                unsafe { msg_send![super(this), init] }
            })
            .clone()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::thumbnail_size;
    use objc2_foundation::NSSize;

    #[test]
    fn thumbnails_fit_128_points_and_keep_their_aspect() {
        let s = thumbnail_size(NSSize::new(1024., 512.));
        assert_eq!((s.width, s.height), (128., 64.));
        let s = thumbnail_size(NSSize::new(64., 32.));
        assert_eq!((s.width, s.height), (64., 32.));
        let s = thumbnail_size(NSSize::new(16., 16.));
        assert_eq!((s.width, s.height), (32., 32.));
        let s = thumbnail_size(NSSize::new(0., 10.));
        assert_eq!((s.width, s.height), (64., 64.));
    }
}
