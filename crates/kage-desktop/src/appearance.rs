//! The desktop's light or dark preference on Linux, read from the XDG
//! settings portal, since the windowing layer reports no system theme there.
//!
//! Like the reference, only an explicit dark preference is dark, and a
//! desktop with no portal reads as light. The first answer settles the
//! color the window opens with; later changes reach the theme binding on
//! a UI channel that wakes the window.

#[cfg(target_os = "linux")]
use std::time::Duration;

#[cfg(target_os = "linux")]
use smudge::core::channel::{UiSender, channel};
#[cfg(target_os = "linux")]
use smudge::prelude::{RwSignal, Set};

#[cfg(target_os = "linux")]
const NAMESPACE: &str = "org.freedesktop.appearance";
#[cfg(target_os = "linux")]
const KEY: &str = "color-scheme";
/// How long the first read waits before it settles on light.
#[cfg(target_os = "linux")]
const FIRST_WAIT: Duration = Duration::from_millis(250);

/// Reads the desktop's dark preference once, for the window's first frame.
///
/// Runs before any reactive runtime, on the main thread, so it waits on a
/// worker's answer with a short timeout rather than the signal `follow`
/// installs afterwards.
#[must_use]
pub fn system_dark_now() -> bool {
    #[cfg(target_os = "linux")]
    {
        let (tx, rx) = std::sync::mpsc::channel();
        let _ = std::thread::Builder::new()
            .name("kage-appearance-first".to_owned())
            .spawn(move || {
                let _ = tx.send(read_portal().unwrap_or(false));
            });
        rx.recv_timeout(FIRST_WAIT).unwrap_or(false)
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Wakes the window and updates `dark` when the portal changes appearance.
#[cfg(target_os = "linux")]
pub fn follow(dark: RwSignal<bool>) {
    let sender = channel(move |value| dark.set(value));
    let _ = std::thread::Builder::new()
        .name("kage-appearance".to_owned())
        .spawn(move || watch_portal(sender));
}

/// Reads the color scheme once from the settings portal.
#[cfg(target_os = "linux")]
fn read_portal() -> Option<bool> {
    let connection = zbus::blocking::Connection::session().ok()?;
    let proxy = zbus::blocking::Proxy::new(
        &connection,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Settings",
    )
    .ok()?;
    let value = proxy
        .call::<_, _, zbus::zvariant::OwnedValue>("ReadOne", &(NAMESPACE, KEY))
        .or_else(|_| proxy.call::<_, _, zbus::zvariant::OwnedValue>("Read", &(NAMESPACE, KEY)))
        .ok()?;
    Some(theme_of(&value))
}

/// Follows the portal's `SettingChanged` signal forever, sending each
/// color scheme to the UI thread.
#[cfg(target_os = "linux")]
fn watch_portal(sender: UiSender<bool>) {
    use zbus::zvariant::OwnedValue;

    let Ok(connection) = zbus::blocking::Connection::session() else {
        return;
    };
    let Ok(proxy) = zbus::blocking::Proxy::new(
        &connection,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Settings",
    ) else {
        return;
    };
    let Ok(changes) = proxy.receive_signal("SettingChanged") else {
        return;
    };
    for message in changes {
        let Ok((namespace, key, value)) =
            message.body().deserialize::<(String, String, OwnedValue)>()
        else {
            continue;
        };
        if namespace == NAMESPACE && key == KEY && sender.send(theme_of(&value)).is_err() {
            return;
        }
    }
}

/// Whether a portal color-scheme value means dark. `1` is dark and `2` is
/// light; anything else, `0` included, leaves the choice to the user.
#[cfg(target_os = "linux")]
fn theme_of(value: &zbus::zvariant::OwnedValue) -> bool {
    u32::try_from(value.clone()).is_ok_and(|scheme| scheme == 1)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_portal_value_is_dark_only_for_one() {
        #[cfg(target_os = "linux")]
        {
            use zbus::zvariant::OwnedValue;
            let of = |scheme: u32| {
                let value = zbus::zvariant::Value::from(scheme);
                let owned: OwnedValue = value.try_into().expect("a u32 owns itself");
                super::theme_of(&owned)
            };
            assert!(of(1), "1 is dark");
            assert!(!of(2), "2 is light");
            assert!(!of(0), "no preference reads as light");
        }
    }
}
