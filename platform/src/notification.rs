//! What a notification needs that each system names its own way.

/// The name that makes a notification play the system's usual sound: each system's notification service takes
/// names of its own, and one it does not know plays nothing (a Windows toast then is silent).
/// `NSUserNotificationDefaultSoundName` on macOS, `Default` on Windows (the toast's `Notification.Default`), and
/// elsewhere `message-new-instant` of the freedesktop sound naming specification.
pub fn default_sound() -> &'static str {
    if cfg!(target_os = "macos") {
        "NSUserNotificationDefaultSoundName"
    } else if cfg!(windows) {
        "Default"
    } else {
        "message-new-instant"
    }
}
