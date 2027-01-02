//! The system's dialogs that pick a folder or a file.
//!
//! On Linux the desktop portal shows them, asked over the session bus, so
//! a static build needs no library for it. Elsewhere `rfd` shows them.

use std::path::PathBuf;

/// A dialog to show.
pub(crate) enum Dialog {
    /// Picks a folder to work in.
    Folder,
    /// Picks the `kage` program.
    Program,
    /// Picks where to save a conversation, offering this file name.
    Save(String),
}

/// What the user picked, `None` when they thought better of it, or why no
/// dialog could be shown.
pub(crate) type Picked = Result<Option<PathBuf>, String>;

impl Dialog {
    fn title(&self) -> &'static str {
        match self {
            Self::Folder => "Open Folder",
            Self::Program => "Choose kage",
            Self::Save(_) => "Save the Conversation",
        }
    }
}

/// Shows `dialog` over the window and passes what the user picked to
/// `done`. The app keeps running meanwhile, and `done` runs even when the
/// view that asked is gone by then.
#[cfg(target_os = "linux")]
pub(crate) fn show(dialog: Dialog, done: impl FnOnce(Picked) + 'static) {
    use smudge::core::channel::channel;
    use smudge::core::reactive::Owner;

    let Some(app) = Owner::app_root() else {
        return;
    };
    let mut done = Some(done);
    let answer = app.with(|| {
        channel(move |picked| {
            if let Some(done) = done.take() {
                done(picked);
            }
        })
    });
    let parent = smudge::window::handle::portal_parent().unwrap_or_default();
    std::thread::Builder::new()
        .name("kage-file-dialog".to_owned())
        .spawn(move || {
            let picked = portal::ask(&dialog, &parent)
                .map_err(|error| format!("the desktop portal shows no file dialog: {error}"));
            let _ = answer.send(picked);
        })
        .expect("the file dialog thread starts");
}

/// Shows `dialog` over the window, waits for the user and passes what they
/// picked to `done`.
#[cfg(not(target_os = "linux"))]
pub(crate) fn show(dialog: Dialog, done: impl FnOnce(Picked) + 'static) {
    let picked = smudge::window::handle::with_window_handles(|window| {
        let shown = rfd::FileDialog::new()
            .set_title(dialog.title())
            .set_parent(window);
        match dialog {
            Dialog::Folder => shown.pick_folder(),
            Dialog::Program => shown.add_filter("Program", &["exe", ""]).pick_file(),
            Dialog::Save(name) => shown.set_file_name(name).save_file(),
        }
    });
    done(picked.map_err(|error| format!("the file dialog has no window to open over: {error}")));
}

#[cfg(target_os = "linux")]
mod portal {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use zbus::MatchRule;
    use zbus::blocking::fdo::DBusProxy;
    use zbus::blocking::{Connection, MessageIterator, Proxy};
    use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

    use super::Dialog;

    const PORTAL: &str = "org.freedesktop.portal.Desktop";
    /// Matches the answers to requests.
    const ANSWERED: &str = "type='signal',sender='org.freedesktop.portal.Desktop',\
         interface='org.freedesktop.portal.Request',member='Response'";
    /// Matches the portal starting and stopping.
    const LEFT: &str = "type='signal',sender='org.freedesktop.DBus',\
         member='NameOwnerChanged',arg0='org.freedesktop.portal.Desktop'";
    /// How soon a failure means that no dialog was shown. The portal answers
    /// the same when the user closes a dialog of GTK without a button, which
    /// takes a person longer than this. One with no dialog to show was
    /// measured to answer within a millisecond.
    const NEVER_SHOWN: Duration = Duration::from_millis(300);

    /// Has the portal show `dialog` over the window it knows as `parent`,
    /// and waits for the user.
    pub(super) fn ask(dialog: &Dialog, parent: &str) -> zbus::Result<Option<PathBuf>> {
        let connection = Connection::session()?;
        let bus = DBusProxy::new(&connection)?;
        for rule in [ANSWERED, LEFT] {
            bus.add_match_rule(MatchRule::try_from(rule)?)?;
        }
        let messages = MessageIterator::from(&connection);

        let chooser = Proxy::new(
            &connection,
            PORTAL,
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.FileChooser",
        )?;
        let mut options: HashMap<&str, Value<'_>> = HashMap::new();
        let method = match dialog {
            Dialog::Folder => {
                options.insert("directory", true.into());
                "OpenFile"
            }
            Dialog::Program => "OpenFile",
            Dialog::Save(name) => {
                options.insert("current_name", name.as_str().into());
                "SaveFile"
            }
        };
        let taken = chooser.call_method(method, &(parent, dialog.title(), options))?;
        let request: OwnedObjectPath = taken.body().deserialize()?;
        let accepted = Instant::now();
        for message in messages {
            let message = message?;
            let header = message.header();
            match header.member().map(|member| member.as_str()) {
                Some("Response")
                    if header.path() == Some(&*request)
                        && header.sender() == taken.header().sender() =>
                {
                    let (code, results) = message.body().deserialize()?;
                    return picked(code, &results, accepted.elapsed());
                }
                Some("NameOwnerChanged") => {
                    let (name, old, _): (String, String, String) = message.body().deserialize()?;
                    if name == PORTAL && !old.is_empty() {
                        break;
                    }
                }
                _ => {}
            }
        }
        Err(failed("it went away"))
    }

    /// Reads the answer the portal gave `waited` after it took the request: 0 is a choice, 1 is
    /// a cancel and anything else is a failure, see [`NEVER_SHOWN`].
    fn picked(
        code: u32,
        results: &HashMap<String, OwnedValue>,
        waited: Duration,
    ) -> zbus::Result<Option<PathBuf>> {
        match code {
            0 => {}
            1 => return Ok(None),
            _ if waited > NEVER_SHOWN => return Ok(None),
            _ => return Err(failed("it gave up at once")),
        }
        let uris = results
            .get("uris")
            .ok_or_else(|| failed("it named no file"))?;
        let uris = Vec::<String>::try_from(uris.try_clone()?)?;
        uris.first()
            .and_then(|uri| url::Url::parse(uri).ok()?.to_file_path().ok())
            .map(Some)
            .ok_or_else(|| failed("it named no local file"))
    }

    fn failed(why: &str) -> zbus::Error {
        zbus::Error::Failure(why.to_owned())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const A_WHILE: Duration = Duration::from_secs(2);

        #[test]
        fn a_choice_is_read_as_a_path() {
            let chose = |uri: &str| {
                let uris = Value::from(vec![uri]).try_into().unwrap();
                picked(0, &HashMap::from([("uris".to_owned(), uris)]), A_WHILE)
            };
            assert_eq!(
                chose("file:///home/me/my%20caf%C3%A9").unwrap(),
                Some(PathBuf::from("/home/me/my caf\u{e9}"))
            );
            assert!(chose("https://example.com/a").is_err());
        }

        #[test]
        fn a_dialog_the_user_closed_is_no_failure_to_show_one() {
            let none = HashMap::new();
            assert_eq!(picked(1, &none, A_WHILE).unwrap(), None);
            assert_eq!(picked(2, &none, A_WHILE).unwrap(), None);
            assert!(picked(2, &none, Duration::from_millis(1)).is_err());
        }
    }
}
