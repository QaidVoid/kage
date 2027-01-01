//! The provider directory picker: reads models.dev, or another directory
//! in its `api.json` shape, through the engine, lets the user pick a
//! provider and its models, and opens the provider form on an entry that
//! holds them, prices and limits included.

use std::collections::BTreeSet;

use smudge::core::semantics::Role;
use smudge::core::style::Edges;
use smudge::core::theme::ColorValue;
use smudge::core::window::Cursor;
use smudge::prelude::*;

use super::super::kage_palette::{
    KAGE_ACCENT, KAGE_ACCENT_SOFT, KAGE_DANGER, KAGE_FAINT, KAGE_FILL, KAGE_FILL_HOVER, KAGE_INK,
    KAGE_INK_STRONG, KAGE_LINE, KAGE_MUTED, KAGE_SUBTLE,
};
use super::super::theme::FOCUS_INSIDE;
use super::{Press, ProviderPanel, form_button, note, settings_box, settings_row};
use crate::ui::controls::framed;

/// The picker's state, shared by its closures.
#[derive(Clone)]
pub(super) struct Picker {
    /// Whether the picker is open, and on a directory the user names
    /// when `true` rather than models.dev.
    pub(super) open: RwSignal<Option<bool>>,
    /// The named directory's URL.
    url: RwSignal<String>,
    /// The named directory's key.
    key: RwSignal<String>,
    /// The search narrowing both lists.
    search: RwSignal<String>,
    /// The directory read whose answer the picker shows.
    reading: RwSignal<Option<u64>>,
    /// Why the picker cannot read, before it asks.
    error: RwSignal<Option<String>>,
    /// The provider being picked from, by id.
    chosen: RwSignal<Option<String>>,
    /// The models picked, by id.
    picked: RwSignal<BTreeSet<String>>,
}

/// One provider row of the list: its id, name and endpoint line.
#[derive(Clone)]
struct Listed {
    id: String,
    name: String,
    detail: String,
}

/// One model pill: its id and label.
#[derive(Clone)]
struct Pill {
    id: String,
    text: String,
}

impl Picker {
    /// A closed picker.
    pub(super) fn new() -> Self {
        Self {
            open: RwSignal::new(None),
            url: RwSignal::new(String::new()),
            key: RwSignal::new(String::new()),
            search: RwSignal::new(String::new()),
            reading: RwSignal::new(None),
            error: RwSignal::new(None),
            chosen: RwSignal::new(None),
            picked: RwSignal::new(BTreeSet::new()),
        }
    }
}

impl ProviderPanel {
    /// Opens the picker on models.dev, read at once, or on a directory
    /// the user names when `named`.
    pub(super) fn open_directory(&self, named: bool) {
        let picker = &self.directory;
        picker.url.set(String::new());
        picker.key.set(String::new());
        picker.search.set(String::new());
        picker.reading.set(None);
        picker.error.set(None);
        picker.chosen.set(None);
        picker.picked.set(BTreeSet::new());
        picker.open.set(Some(named));
        if !named {
            self.read_directory();
        }
    }

    /// Asks the engine to read the directory.
    fn read_directory(&self) {
        let picker = &self.directory;
        let named = picker.open.get() == Some(true);
        let url = picker.url.get().trim().to_owned();
        let key = picker.key.get().trim().to_owned();
        if named && url.is_empty() {
            picker
                .error
                .set(Some("Name the directory's URL.".to_owned()));
            return;
        }
        let request = self.store.borrow_mut().ask_directory(
            named.then_some(url.as_str()),
            (!key.is_empty()).then_some(key.as_str()),
        );
        picker.error.set(None);
        picker.chosen.set(None);
        picker.picked.set(BTreeSet::new());
        picker.reading.set(Some(request));
    }

    /// What the picker says above its lists: why it cannot read, that it
    /// is reading, or why the read failed. Empty once the list is in.
    fn directory_status(&self) -> String {
        self.providers.with(|_| ());
        let picker = &self.directory;
        if let Some(why) = picker.error.get() {
            return why;
        }
        let Some(request) = picker.reading.get() else {
            return String::new();
        };
        match self.store.borrow().directory(request) {
            None => "Reading the directory\u{2026}".to_owned(),
            Some(Err(why)) => why.clone(),
            Some(Ok(_)) => String::new(),
        }
    }

    /// Whether the directory read is still in flight.
    fn directory_reading(&self) -> bool {
        self.providers.with(|_| ());
        self.directory.error.get().is_none()
            && self
                .directory
                .reading
                .get()
                .is_some_and(|request| self.store.borrow().directory(request).is_none())
    }

    /// Whether the directory's providers are in.
    fn directory_loaded(&self) -> bool {
        self.providers.with(|_| ());
        self.directory
            .reading
            .get()
            .is_some_and(|request| matches!(self.store.borrow().directory(request), Some(Ok(_))))
    }

    /// Runs `read` over the directory's providers, once they are in.
    fn with_directory<R>(
        &self,
        read: impl FnOnce(&[kage_client::wire::DirectoryProvider]) -> R,
    ) -> Option<R> {
        self.providers.with(|_| ());
        let request = self.directory.reading.get()?;
        match self.store.borrow().directory(request) {
            Some(Ok(providers)) => Some(read(providers)),
            _ => None,
        }
    }

    /// The providers the search leaves, the first of each id only, as a
    /// directory written by hand may list one twice.
    fn listed(&self) -> Vec<Listed> {
        let query = self.directory.search.get().trim().to_lowercase();
        let mut seen = BTreeSet::new();
        self.with_directory(|providers| {
            providers
                .iter()
                .filter(|provider| seen.insert(provider.id.clone()))
                .filter(|provider| {
                    query.is_empty()
                        || provider.name.to_lowercase().contains(&query)
                        || provider.id.to_lowercase().contains(&query)
                        || provider
                            .models
                            .iter()
                            .any(|model| model.id.to_lowercase().contains(&query))
                })
                .map(|provider| Listed {
                    id: provider.id.clone(),
                    name: provider.name.clone(),
                    detail: format!(
                        "{} \u{b7} {}{}",
                        provider.api.as_deref().unwrap_or("no endpoint listed"),
                        match provider.models.len() {
                            1 => "1 model".to_owned(),
                            n => format!("{n} models"),
                        },
                        if provider.kind.is_none() {
                            " \u{b7} protocol unknown, assumed OpenAI"
                        } else {
                            ""
                        },
                    ),
                })
                .collect()
        })
        .unwrap_or_default()
    }

    /// The chosen provider's models the search leaves, the first of each
    /// id only.
    fn pills(&self) -> Vec<Pill> {
        let query = self.directory.search.get().trim().to_lowercase();
        let mut seen = BTreeSet::new();
        let Some(chosen) = self.directory.chosen.get() else {
            return Vec::new();
        };
        self.with_directory(|providers| {
            providers
                .iter()
                .find(|provider| provider.id == chosen)
                .map(|provider| {
                    provider
                        .models
                        .iter()
                        .filter(|model| seen.insert(model.id.clone()))
                        .filter(|model| {
                            query.is_empty()
                                || model.id.to_lowercase().contains(&query)
                                || model.name.to_lowercase().contains(&query)
                        })
                        .map(|model| Pill {
                            id: model.id.clone(),
                            text: match model.context {
                                Some(context) => {
                                    format!("{} \u{b7} {}k", model.name, context / 1000)
                                }
                                None => model.name.clone(),
                            },
                        })
                        .collect()
                })
                .unwrap_or_default()
        })
        .unwrap_or_default()
    }

    /// Picks provider `id`, starting with every model of it picked.
    fn choose(&self, id: Option<String>) {
        let every = id
            .as_ref()
            .and_then(|id| {
                self.with_directory(|providers| {
                    providers
                        .iter()
                        .find(|provider| &provider.id == id)
                        .map(|provider| provider.models.iter().map(|m| m.id.clone()).collect())
                })
                .flatten()
            })
            .unwrap_or_default();
        self.directory.picked.set(every);
        self.directory.search.set(String::new());
        self.directory.chosen.set(id);
    }

    /// Opens the provider form on the chosen provider and its picked
    /// models, and closes the picker.
    fn import_picked(&self) {
        let picker = &self.directory;
        let picked = picker.picked.get();
        if picked.is_empty() {
            return;
        }
        let Some(chosen) = picker.chosen.get() else {
            return;
        };
        let entry = self
            .with_directory(|providers| {
                providers
                    .iter()
                    .find(|provider| provider.id == chosen)
                    .map(|provider| super::super::settings_data::directory_entry(provider, &picked))
            })
            .flatten();
        if let Some((id, entry)) = entry {
            picker.open.set(None);
            self.open_new(&id, entry);
        }
    }

    /// The picker page.
    pub(super) fn picker(&self) -> AnyElement {
        let this = self.clone();
        let picker = self.directory.clone();
        let named = picker.open.get() == Some(true);
        let title = if named {
            "Import from api.json"
        } else {
            "Import from models.dev"
        };
        let back = {
            let this = this.clone();
            move || {
                this.directory.open.set(None);
                this.choosing.set(true);
            }
        };
        column()
            .width(pct(100.0))
            .gap(Size {
                width: 0.0,
                height: 10.0,
            })
            .child(
                row()
                    .width(pct(100.0))
                    .align_items(Align::Center)
                    .child(
                        label(title)
                            .font_size(13.0)
                            .font_weight(600)
                            .text_color(KAGE_INK_STRONG),
                    )
                    .child(spacer().grow(1.0))
                    .child(form_button("Back", Press::Plain, back)),
            )
            .child(show(move || named, {
                let this = this.clone();
                move || this.named_fields()
            }))
            .child(show(
                {
                    let this = this.clone();
                    move || !this.directory_status().is_empty()
                },
                {
                    let this = this.clone();
                    move || {
                        let this = this.clone();
                        let tone = this.clone();
                        label(move || this.directory_status())
                            .width(pct(100.0))
                            .font_size(12.0)
                            .text_color(move || {
                                ColorValue::from(if tone.directory_reading() {
                                    KAGE_MUTED
                                } else {
                                    KAGE_DANGER
                                })
                            })
                    }
                },
            ))
            .child(show(
                {
                    let this = this.clone();
                    move || this.directory_loaded()
                },
                {
                    let this = this.clone();
                    move || this.directory_body()
                },
            ))
            .into_any()
    }

    /// The URL and key a named directory reads from, and its Load button.
    fn named_fields(&self) -> AnyElement {
        let this = self.clone();
        column()
            .width(pct(100.0))
            .gap(Size {
                width: 0.0,
                height: 8.0,
            })
            .child(
                settings_box()
                    .child(settings_row(
                        "Registry URL",
                        "A directory in the models.dev api.json shape.",
                        framed(
                            text_input(self.directory.url.clone())
                                .placeholder("https://example.com/api.json"),
                        ),
                    ))
                    .child(settings_row(
                        "API key",
                        "Sent with the read, when the directory asks for one.",
                        framed(
                            text_input(self.directory.key.clone())
                                .password(true)
                                .placeholder("optional"),
                        ),
                    )),
            )
            .child(row().child(form_button("Load", Press::Primary, move || {
                this.read_directory();
            })))
            .into_any()
    }

    /// The search over the providers, or over the chosen one's models.
    fn directory_body(&self) -> AnyElement {
        let this = self.clone();
        let chosen = self.directory.chosen.clone();
        let listing = chosen.clone();
        column()
            .width(pct(100.0))
            .gap(Size {
                width: 0.0,
                height: 10.0,
            })
            .child(framed(
                text_input(self.directory.search.clone())
                    .placeholder("Search providers and models"),
            ))
            .child(show(move || listing.get().is_none(), {
                let this = this.clone();
                move || this.provider_list()
            }))
            .child(show(move || chosen.get().is_some(), {
                let this = this.clone();
                move || this.model_pills()
            }))
            .into_any()
    }

    /// The directory's providers, each row opening its models.
    fn provider_list(&self) -> AnyElement {
        let this = self.clone();
        let empty = self.clone();
        column()
            .width(pct(100.0))
            .child(show(
                move || empty.listed().is_empty(),
                || note("No provider matches."),
            ))
            .child(
                settings_box().child(
                    for_each(
                        {
                            let this = this.clone();
                            move || this.listed()
                        },
                        |listed| listed.id.clone(),
                        move |listed| {
                            let this = this.clone();
                            let id = listed.id.clone();
                            column()
                                .width(pct(100.0))
                                .padding_xy(Size {
                                    width: 16.0,
                                    height: 9.0,
                                })
                                .gap(Size {
                                    width: 0.0,
                                    height: 2.0,
                                })
                                .border_edges(Edges {
                                    top: 1.0,
                                    right: 0.0,
                                    bottom: 0.0,
                                    left: 0.0,
                                })
                                .border_color(KAGE_SUBTLE)
                                .hover(|patch| patch.background(KAGE_FILL_HOVER))
                                .role(Role::Button)
                                .accessible_label(listed.name.clone())
                                .focusable()
                                .class(FOCUS_INSIDE)
                                .activate_on_keys()
                                .cursor(Cursor::Pointer)
                                .on_press(move || this.choose(Some(id.clone())))
                                .child(
                                    label(listed.name)
                                        .font_size(13.0)
                                        .max_lines(Some(1))
                                        .text_color(KAGE_INK),
                                )
                                .child(
                                    label(listed.detail)
                                        .font_size(11.5)
                                        .max_lines(Some(1))
                                        .text_color(KAGE_FAINT),
                                )
                        },
                    )
                    .column(),
                ),
            )
            .into_any()
    }

    /// The chosen provider's models as pills to pick, and the import.
    fn model_pills(&self) -> AnyElement {
        let this = self.clone();
        let picked = self.directory.picked.clone();
        let count = picked.clone();
        let every = self.clone();
        let none = picked.clone();
        let import = self.clone();
        let all = self.clone();
        column()
            .width(pct(100.0))
            .gap(Size {
                width: 0.0,
                height: 10.0,
            })
            .child(
                row()
                    .width(pct(100.0))
                    .align_items(Align::Center)
                    .gap(Size {
                        width: 8.0,
                        height: 0.0,
                    })
                    .child(form_button("All providers", Press::Plain, move || {
                        all.choose(None);
                    }))
                    .child(form_button("Select all", Press::Plain, move || {
                        let ids = every.pills().into_iter().map(|pill| pill.id);
                        every.directory.picked.update(|picked| picked.extend(ids));
                    }))
                    .child(form_button("Select none", Press::Plain, move || {
                        none.set(BTreeSet::new());
                    }))
                    .child(spacer().grow(1.0))
                    .child(
                        label(move || match count.with(BTreeSet::len) {
                            1 => "1 model picked".to_owned(),
                            n => format!("{n} models picked"),
                        })
                        .font_size(12.0)
                        .text_color(KAGE_MUTED),
                    )
                    .child(form_button("Import", Press::Primary, move || {
                        import.import_picked();
                    })),
            )
            .child(
                for_each(
                    move || this.pills(),
                    |pill| pill.id.clone(),
                    move |pill| model_pill(pill, picked.clone()),
                )
                .row()
                .wrap(true)
                .gap(Size {
                    width: 6.0,
                    height: 6.0,
                }),
            )
            .into_any()
    }
}

/// One model as a pill that flips its place in `picked`.
fn model_pill(pill: Pill, picked: RwSignal<BTreeSet<String>>) -> Element<Panel> {
    let on = {
        let picked = picked.clone();
        let id = pill.id.clone();
        move || picked.with(|picked| picked.contains(&id))
    };
    let fill = on.clone();
    let line = on.clone();
    let ink = on.clone();
    let id = pill.id.clone();
    panel()
        .shrink(0.0)
        .height(px(26.0))
        .padding_xy(Size {
            width: 10.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .corner_radius(13.0)
        .border(1.0)
        .border_color(move || ColorValue::from(if line() { KAGE_ACCENT } else { KAGE_LINE }))
        .background(move || ColorValue::from(if fill() { KAGE_ACCENT_SOFT } else { KAGE_FILL }))
        .role(Role::CheckBox)
        .accessible_label(pill.text.clone())
        .accessible_selected(on)
        .focusable()
        .activate_on_keys()
        .cursor(Cursor::Pointer)
        .on_press(move || {
            picked.update(|picked| {
                if !picked.remove(&id) {
                    picked.insert(id.clone());
                }
            });
        })
        .child(
            label(pill.text).font_size(12.0).text_color(move || {
                ColorValue::from(if ink() { KAGE_INK_STRONG } else { KAGE_MUTED })
            }),
        )
}
