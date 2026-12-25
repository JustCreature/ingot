//! The macOS menu bar.

/// Makes Quit in the menu, and so Cmd+Q, close the window the normal way. By default it
/// ends the process at once, so the app never gets to say that photos are still copying.
/// Returns whether there was a Quit item to change.
#[cfg(target_os = "macos")]
pub fn quit_through_the_window() -> bool {
    use objc2::{MainThreadMarker, sel};
    use objc2_app_kit::NSApplication;

    let Some(main_thread) = MainThreadMarker::new() else {
        return false;
    };
    let Some(bar) = NSApplication::sharedApplication(main_thread).mainMenu() else {
        return false;
    };
    let mut found = false;
    for menu in bar.itemArray().iter().filter_map(|item| item.submenu()) {
        for item in menu.itemArray().iter() {
            if item.action() == Some(sel!(terminate:)) {
                // SAFETY: `performClose:` takes the sender, as every menu action does.
                // With no target set, it goes to the window in front.
                unsafe {
                    item.setTarget(None);
                    item.setAction(Some(sel!(performClose:)));
                }
                found = true;
            }
        }
    }
    found
}

#[cfg(not(target_os = "macos"))]
pub fn quit_through_the_window() -> bool {
    true
}
