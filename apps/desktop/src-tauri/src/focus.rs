//! Giving focus back to the app you were in once Byte goes away (macOS).
//!
//! Byte pops up over whatever you're doing. Taking the keyboard to ask (or you clicking it)
//! makes Hindsight the active app, and hiding Byte doesn't undo that: you'd be left with no
//! focused window, or with the dashboard brought to the front. So Byte remembers which app was
//! in front when it showed and hands focus back to it when it hides. Elsewhere these do nothing.

#[cfg(target_os = "macos")]
mod imp {
    use std::sync::{Mutex, MutexGuard, PoisonError};

    use objc2::rc::Retained;
    use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication, NSWorkspace};

    /// The app that was in front when Byte showed, unless that was Hindsight itself.
    static PREVIOUS: Mutex<Option<Retained<NSRunningApplication>>> = Mutex::new(None);

    fn previous() -> MutexGuard<'static, Option<Retained<NSRunningApplication>>> {
        PREVIOUS.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Call as Byte shows.
    pub fn remember() {
        let Some(front) = NSWorkspace::sharedWorkspace().frontmostApplication() else {
            return;
        };
        // Hindsight in front: you were in the dashboard, or Byte is showing again over itself
        // (an error after an answer). Either way there's no other app to remember now.
        if front == NSRunningApplication::currentApplication() {
            return;
        }
        *previous() = Some(front);
    }

    /// Call as Byte hides.
    pub fn give_back() {
        let Some(app) = previous().take() else {
            return;
        };
        // Only if Hindsight has focus: Byte took it, or you clicked Byte. If neither (a
        // confirmation that timed out) or you've moved on to another app, focus is already
        // where you want it.
        if NSRunningApplication::currentApplication().isActive() {
            let _ = app.activateWithOptions(NSApplicationActivationOptions::empty());
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    pub fn remember() {}
    pub fn give_back() {}
}

pub use imp::{give_back, remember};
