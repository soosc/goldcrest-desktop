//! Settings an organization sets for its Macs with a configuration profile from its device management (MDM) tool,
//! for the `org.goldcrest.app` preference domain. macOS layers them into the app's user defaults, so
//! `defaults write org.goldcrest.app ServerURL https://notes.example.com` sets the same key by hand for testing.
//!
//! - `ServerURL` (string): the Goldcrest server this Mac uses. A profile forces it, so the app won't let the person
//!   change it; one set with `defaults write` only fills in the address.

use objc2_foundation::{NSString, NSUserDefaults};

const SERVER_URL: &str = "ServerURL";

/// The server address the organization chose, if any.
pub struct ManagedServer {
    pub url: String,
    /// Set by a configuration profile, so the person can't change it.
    pub locked: bool,
}

pub fn server() -> Option<ManagedServer> {
    let defaults = NSUserDefaults::standardUserDefaults();
    let key = NSString::from_str(SERVER_URL);
    let url = defaults.stringForKey(&key)?.to_string();
    let url = url.trim().trim_end_matches('/');
    if url.is_empty() {
        return None;
    }
    Some(ManagedServer {
        url: url.to_owned(),
        locked: defaults.objectIsForcedForKey(&key),
    })
}
