// SPDX-License-Identifier: GPL-3.0-or-later

//! What the library shows for one snapshot: the game switcher, the active
//! game, the category rows with their counts, and the category on screen.
//! Pure, so the sidebar, the content title and the library agree.

use warcraft_rustcorder::coordinator::AppSnapshot;
use warcraft_rustcorder::domain::{Category, LibraryEntry, LibraryGame};

use super::CATEGORIES;

/// One category row as the rail renders it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowView {
    pub category: Category,
    pub count: usize,
    pub visible: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LibraryView {
    /// Switcher buttons; empty while the switcher is hidden.
    pub games: Vec<LibraryGame>,
    /// The game whose recordings show; `None` shows every game's.
    pub game: Option<LibraryGame>,
    pub rows: Vec<RowView>,
    /// The saved category, or the first visible row when the saved one is
    /// hidden in this view (Mythic+ saved, Forever selected).
    pub category: Category,
}

impl LibraryView {
    /// The switcher shows once two games have a Logs folder set. Its buttons
    /// also offer any other game that has recordings, so none become
    /// unreachable. With the switcher hidden nothing is filtered, as before.
    pub fn of(snapshot: &AppSnapshot) -> Self {
        let config = &snapshot.config;
        let configured = config.flavors.configured_games();
        let games: Vec<LibraryGame> = if configured.len() >= 2 {
            LibraryGame::ALL
                .into_iter()
                .filter(|game| {
                    configured.contains(game)
                        || snapshot
                            .entries
                            .iter()
                            .any(|entry| entry.game() == Some(*game))
                })
                .collect()
        } else {
            Vec::new()
        };
        let game = (!games.is_empty()).then(|| {
            let saved = config.interface.selected_game;
            if games.contains(&saved) {
                saved
            } else {
                games[0]
            }
        });
        // Categories the view's game(s) can record: the active game, or with
        // the switcher hidden every configured game (Retail on a fresh setup).
        let applicable_games = match game {
            Some(game) => vec![game],
            None if configured.is_empty() => vec![LibraryGame::Retail],
            None => configured,
        };

        let mut counts = vec![0_usize; CATEGORIES.len()];
        for entry in snapshot.entries.iter() {
            if shows(game, entry)
                && let Some(index) = CATEGORIES
                    .iter()
                    .position(|(category, _, _)| *category == entry.category)
            {
                counts[index] += 1;
            }
        }
        // `hide_empty_categories` hides zero-entry categories only once this
        // view holds any video, so switching to an empty game shows its rail.
        let shown_when_empty =
            !config.interface.hide_empty_categories || counts.iter().sum::<usize>() == 0;
        let rows: Vec<RowView> = CATEGORIES
            .iter()
            .zip(counts)
            .map(|((category, _, _), count)| {
                let applies = applicable_games.iter().any(|game| records(*game, category));
                // Manual stays while manual recording is on.
                let force_show = *category == Category::Manual && config.manual.enabled;
                RowView {
                    category: category.clone(),
                    count,
                    visible: count > 0 || force_show || (applies && shown_when_empty),
                }
            })
            .collect();

        let saved = &config.interface.selected_category;
        let category = if rows.iter().any(|row| row.visible && row.category == *saved) {
            saved.clone()
        } else {
            rows.iter()
                .find(|row| row.visible)
                .map_or_else(|| saved.clone(), |row| row.category.clone())
        };
        Self {
            games,
            game,
            rows,
            category,
        }
    }

    /// Whether `entry` belongs in this view's game.
    pub fn shows(&self, entry: &LibraryEntry) -> bool {
        shows(self.game, entry)
    }
}

/// Manual recordings and their clips show in every game.
fn shows(game: Option<LibraryGame>, entry: &LibraryEntry) -> bool {
    match (game, entry.game()) {
        (Some(game), Some(entry_game)) => game == entry_game,
        _ => true,
    }
}

/// Categories `game` can record. Classic arenas never log skirmishes or solo
/// shuffles; Forever is level 60 with no arenas or keystones; Dungeons is
/// the Classic family's per-boss dungeon category.
fn records(game: LibraryGame, category: &Category) -> bool {
    match game {
        LibraryGame::Retail => *category != Category::Dungeons,
        LibraryGame::Classic => !matches!(category, Category::Skirmish | Category::SoloShuffle),
        LibraryGame::Forever => matches!(
            category,
            Category::Dungeons
                | Category::Raids
                | Category::Battlegrounds
                | Category::Manual
                | Category::Clip
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use warcraft_rustcorder::config::Config;
    use warcraft_rustcorder::domain::{ActivityDetails, GameFlavor, RecorderStatus};

    fn entry(category: Category, flavor: GameFlavor) -> LibraryEntry {
        let mut entry = crate::ui::window::tests::entry(category, "Test", 0);
        entry.flavor = flavor;
        entry
    }

    fn snapshot(entries: Vec<LibraryEntry>, hide_empty: bool) -> AppSnapshot {
        let mut config = Config::default();
        config.interface.hide_empty_categories = hide_empty;
        crate::ui::window::tests::snapshot_with(RecorderStatus::Ready, config, entries)
    }

    fn set_logs(snapshot: &mut AppSnapshot, games: &[LibraryGame]) {
        let flavors = &mut snapshot.config.flavors;
        for game in games {
            let flavor = match game {
                LibraryGame::Retail => &mut flavors.retail,
                LibraryGame::Classic => &mut flavors.era,
                LibraryGame::Forever => &mut flavors.forever,
            };
            flavor.enabled = true;
            flavor.log_dir.path = "/wow/Logs".into();
        }
    }

    fn visible(view: &LibraryView, category: Category) -> bool {
        view.rows
            .iter()
            .find(|row| row.category == category)
            .expect("row exists")
            .visible
    }

    fn count(view: &LibraryView, category: Category) -> usize {
        view.rows
            .iter()
            .find(|row| row.category == category)
            .expect("row exists")
            .count
    }

    #[test]
    fn hide_empty_hides_only_zero_categories_once_videos_exist() {
        // An empty library hides nothing but Dungeons, which waits for a
        // Classic-family Logs folder.
        let mut empty = snapshot(Vec::new(), true);
        let view = LibraryView::of(&empty);
        assert!(view.games.is_empty());
        assert!(
            view.rows
                .iter()
                .all(|row| row.visible != (row.category == Category::Dungeons))
        );
        set_logs(&mut empty, &[LibraryGame::Forever]);
        let view = LibraryView::of(&empty);
        assert!(visible(&view, Category::Dungeons));
        // A Forever-only setup drops arena rows and moves off the default 3v3.
        assert!(!visible(&view, Category::ThreeVThree));
        assert_eq!(view.category, Category::Dungeons);

        let mut filled = snapshot(vec![entry(Category::Raids, GameFlavor::Retail)], true);
        let view = LibraryView::of(&filled);
        assert!(visible(&view, Category::Raids));
        assert!(!visible(&view, Category::TwoVTwo));
        assert!(!visible(&view, Category::Manual));
        set_logs(&mut filled, &[LibraryGame::Classic]);
        assert!(!visible(&LibraryView::of(&filled), Category::Dungeons));

        // Manual stays while manual recording is enabled.
        filled.config.manual.enabled = true;
        assert!(visible(&LibraryView::of(&filled), Category::Manual));
    }

    #[test]
    fn switcher_filters_by_game_and_keeps_shared_and_orphaned_recordings() {
        let manual_clip = {
            let mut clip = entry(Category::Clip, GameFlavor::Retail);
            clip.details = ActivityDetails::Clip {
                source_recording: clip.id.clone(),
                source_category: Category::Manual,
                source_title: None,
            };
            clip
        };
        let mut snapshot = snapshot(
            vec![
                entry(Category::Raids, GameFlavor::Retail),
                entry(Category::Raids, GameFlavor::Forever),
                entry(Category::Raids, GameFlavor::Forever),
                entry(Category::Dungeons, GameFlavor::Era),
                entry(Category::Manual, GameFlavor::Retail),
                manual_clip,
            ],
            false,
        );
        // One game: no switcher, nothing filtered.
        set_logs(&mut snapshot, &[LibraryGame::Retail]);
        let view = LibraryView::of(&snapshot);
        assert_eq!(view.game, None);
        assert_eq!(count(&view, Category::Raids), 3);
        // Dungeons has recordings, so it stays reachable.
        assert!(visible(&view, Category::Dungeons));

        // Two games: the switcher also offers Classic, which has recordings.
        set_logs(&mut snapshot, &[LibraryGame::Forever]);
        snapshot.config.interface.selected_game = LibraryGame::Forever;
        snapshot.config.interface.selected_category = Category::MythicPlus;
        let view = LibraryView::of(&snapshot);
        assert_eq!(view.games, LibraryGame::ALL.to_vec());
        assert_eq!(view.game, Some(LibraryGame::Forever));
        assert_eq!(count(&view, Category::Raids), 2);
        assert_eq!(count(&view, Category::Manual), 1);
        assert_eq!(count(&view, Category::Clip), 1);
        assert!(!visible(&view, Category::MythicPlus));
        assert_eq!(view.category, Category::Dungeons);

        snapshot.config.interface.selected_game = LibraryGame::Retail;
        let view = LibraryView::of(&snapshot);
        assert_eq!(count(&view, Category::Raids), 1);
        assert!(!visible(&view, Category::Dungeons));
        assert_eq!(view.category, Category::MythicPlus);

        // A disabled flavour no longer counts as configured.
        snapshot.config.flavors.forever.enabled = false;
        assert_eq!(LibraryView::of(&snapshot).game, None);
    }

    #[test]
    fn switching_to_an_empty_game_with_hide_empty_still_shows_its_rail() {
        let mut snapshot = snapshot(vec![entry(Category::Raids, GameFlavor::Retail)], true);
        set_logs(&mut snapshot, &[LibraryGame::Retail, LibraryGame::Forever]);
        snapshot.config.interface.selected_game = LibraryGame::Forever;
        let view = LibraryView::of(&snapshot);
        assert_eq!(view.games, vec![LibraryGame::Retail, LibraryGame::Forever]);
        assert!(visible(&view, Category::Raids));
        assert!(visible(&view, Category::Dungeons));
        assert!(!visible(&view, Category::TwoVTwo));
    }
}
