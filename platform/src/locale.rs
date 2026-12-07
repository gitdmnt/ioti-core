//! The user's language (the `sys-locale` crate) and time zone (the `iana-time-zone` crate).

/// The language the user prefers, as a BCP 47 tag (`ja-JP`, `en-US`).
pub fn language() -> Option<String> {
    sys_locale::get_locale()
}

/// The time zone of this machine, as an IANA name (`Asia/Tokyo`); None when the system does not tell.
pub fn timezone() -> Option<String> {
    iana_time_zone::get_timezone().ok()
}
