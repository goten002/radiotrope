//! A Slint platform with no screen: windows draw into memory and time moves
//! only when told to. The snapshot tool renders with it, and the tests open
//! the real `App` with it.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, PlatformError, WindowAdapter};

#[derive(Default)]
pub struct HeadlessPlatform {
    /// The window Slint made last, taken by whoever shows it
    pub window: Rc<Cell<Option<Rc<MinimalSoftwareWindow>>>>,
    /// The clock Slint's timers and animations run on
    pub time: Rc<Cell<Duration>>,
    /// Draw only what changed since the last frame, into the same buffer,
    /// as a screen's renderer does; otherwise every frame is drawn whole
    pub keep_buffer: bool,
    /// What was last copied, for the tests to read
    pub clipboard: Rc<RefCell<Option<String>>>,
}

impl Platform for HeadlessPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        let window = MinimalSoftwareWindow::new(if self.keep_buffer {
            RepaintBufferType::ReusedBuffer
        } else {
            RepaintBufferType::NewBuffer
        });
        self.window.set(Some(window.clone()));
        Ok(window)
    }

    fn duration_since_start(&self) -> Duration {
        self.time.get()
    }

    fn set_clipboard_text(&self, text: &str, clipboard: slint::platform::Clipboard) {
        if clipboard == slint::platform::Clipboard::DefaultClipboard {
            *self.clipboard.borrow_mut() = Some(text.to_string());
        }
    }

    fn clipboard_text(&self, clipboard: slint::platform::Clipboard) -> Option<String> {
        (clipboard == slint::platform::Clipboard::DefaultClipboard)
            .then(|| self.clipboard.borrow().clone())
            .flatten()
    }
}
