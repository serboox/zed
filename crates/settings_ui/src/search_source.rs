use std::sync::Arc;

use gpui::{App, Entity, Global, SharedString, Task};
use project::Project;
use search_everywhere::{SearchEntry, SearchSource, register_search_source};
use ui::IconName;
use workspace::MultiWorkspace;

use crate::{DynamicItem, SettingsPage, SettingsPageItem};

/// What the key of a setting begins with that each language can have its own value of. On the
/// pages themselves it is the value for all the languages that have none.
const OF_SOME_LANGUAGE: &str = "languages.$(language).";

pub(crate) fn init(cx: &mut App) {
    register_search_source(Arc::new(SettingsPages), cx);
}

struct SettingsPages;

/// The pages are built from scratch on every call and leak the key of each language, so what was
/// found in them is kept until there is another language.
struct KnownSettings {
    languages: Vec<SharedString>,
    entries: Vec<SearchEntry>,
}

impl Global for KnownSettings {}

impl SearchSource for SettingsPages {
    fn entries(&self, _: &Entity<Project>, cx: &mut App) -> Task<Vec<SearchEntry>> {
        let languages = crate::all_language_names(cx);
        if let Some(known) = cx.try_global::<KnownSettings>()
            && known.languages == languages
        {
            return Task::ready(known.entries.clone());
        }
        let entries = entries_of(&crate::page_data::settings_data(cx));
        cx.set_global(KnownSettings {
            languages,
            entries: entries.clone(),
        });
        Task::ready(entries)
    }
}

fn entries_of(pages: &[SettingsPage]) -> Vec<SearchEntry> {
    let mut entries = Vec::new();
    for page in pages {
        let mut section = "";
        for item in page.items.iter() {
            let (title, key) = match item {
                SettingsPageItem::SectionHeader(header) => {
                    section = *header;
                    continue;
                }
                SettingsPageItem::SettingItem(item)
                | SettingsPageItem::DynamicItem(DynamicItem {
                    discriminant: item, ..
                }) => (SharedString::from(item.title), item.field.json_path()),
                SettingsPageItem::SubPageLink(link) => (link.title.clone(), link.json_path),
                SettingsPageItem::ActionLink(link) => (link.title.clone(), None),
            };
            let from = match section.is_empty() || section == page.title {
                true => page.title.to_string(),
                false => format!("{} › {section}", page.title),
            };
            entries.push(entry_of(title, key, page.title, from));
        }
    }
    entries
}

fn entry_of(
    title: SharedString,
    key: Option<&'static str>,
    page: &'static str,
    from: String,
) -> SearchEntry {
    let path = key.map(|key| key.trim_end_matches('$'));
    let key = path.map(|path| path.strip_prefix(OF_SOME_LANGUAGE).unwrap_or(path));
    let icon = IconName::Settings;
    SearchEntry::new("Setting", title, from, icon, move |_, window, cx| {
        let window = window.window_handle().downcast::<MultiWorkspace>();
        match path {
            // A link to one of these is refused, since it does not say which language is meant.
            Some(path) if path.starts_with(OF_SOME_LANGUAGE) => {
                crate::open_settings_editor_with(window, cx, move |settings, window, cx| {
                    settings.search_bar.update(cx, |search_bar, cx| {
                        search_bar.set_text(format!("#{path}"), window, cx)
                    });
                })
            }
            Some(path) => crate::open_settings_editor(Some(path), None, window, cx),
            None => crate::open_settings_editor_to_page(page, None, window, cx),
        }
    })
    .also_named(key.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};
    use workspace::AppState;

    use crate::SettingsWindow;

    async fn a_window(cx: &mut TestAppContext) -> (Entity<Project>, VisualTestContext) {
        let app_state = cx.update(|cx| {
            crate::test::register_settings(cx);
            release_channel::init("0.0.0".parse().expect("a version"), cx);
            search_everywhere::init(cx);
            crate::init(cx);
            cx.bind_keys([gpui::KeyBinding::new("enter", menu::Confirm, None)]);
            let app_state = AppState::test(cx);
            AppState::set_global(app_state.clone(), cx);
            app_state
        });
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let window = cx.add_window({
            let project = project.clone();
            |window, cx| MultiWorkspace::test_new(project, window, cx)
        });
        let cx = VisualTestContext::from_window(window.into(), cx);
        (project, cx)
    }

    #[gpui::test]
    async fn a_setting_is_found_by_its_title_and_by_its_key_and_opens_at_its_place(
        cx: &mut TestAppContext,
    ) {
        let (_project, mut cx) = a_window(cx).await;
        for (query, title) in [
            ("buffer_font_size", "Font Size"),
            ("file type associations", "File Type Associations"),
            ("tab_size", "Tab Size"),
        ] {
            cx.dispatch_action(search_everywhere::Toggle);
            cx.simulate_input(query);
            cx.run_until_parked();
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
            let settings_window = cx.update(|_, cx| {
                cx.windows()
                    .into_iter()
                    .find_map(|window| window.downcast::<SettingsWindow>())
            });
            let shown = settings_window
                .unwrap_or_else(|| panic!("no settings are open for {query}"))
                .read_with(&cx, |settings_window, _| {
                    let items = settings_window.visible_page_items();
                    items
                        .filter_map(|(_, item)| match item {
                            SettingsPageItem::SettingItem(item) => Some(item.title),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                })
                .expect("the window is open");
            assert_eq!(shown, [title], "for {query}");
        }
    }

    #[gpui::test]
    async fn the_entries_say_where_they_are_and_are_made_once(cx: &mut TestAppContext) {
        let (project, mut cx) = a_window(cx).await;
        let entries = cx.update(|_, cx| SettingsPages.entries(&project, cx)).await;
        let entry = entries
            .iter()
            .find(|entry| entry.other_name.as_deref() == Some("buffer_font_size"))
            .expect("the size of the font of the editor is a setting");
        assert_eq!(entry.kind.as_ref(), "Setting");
        assert_eq!(entry.from.as_ref(), "Appearance › Buffer Font");
        assert!(entries.len() > 300);
        let again = cx.update(|_, cx| SettingsPages.entries(&project, cx)).await;
        assert_eq!(again.len(), entries.len());
        assert!(
            again
                .iter()
                .zip(&entries)
                .all(|(one, other)| Arc::ptr_eq(&one.on_enter.act, &other.on_enter.act))
        );
    }
}
