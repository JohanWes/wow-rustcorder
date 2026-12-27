// SPDX-License-Identifier: GPL-3.0-or-later

//! The library view: one virtualized `GtkColumnView` with the category column
//! set, suggestion-chip + paired-date filtering, native multiselect, and the
//! local protect/tag/reveal/delete actions.
//!
//! Model pipeline (GTK-native, no bespoke collection):
//!
//! `gio::ListStore` (one boxed row per correlated activity of the selected
//! category, newest first) → `FilterListModel` (chips + date) → `SortListModel`
//! (the column-view sorter) → `MultiSelection` → `ColumnView`.
//!
//! Row data is immutable `Rc<RowModel>` wrapped in `glib::BoxedAnyObject`; the
//! coordinator snapshot is authoritative, so a changed snapshot rebuilds the
//! store rather than mutating widgets in place. The GTK thread does no file or
//! parsing work here.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use gtk4::glib::BoxedAnyObject;
use gtk4::prelude::*;
use gtk4::{gio, glib};
use libadwaita as adw;
use libadwaita::prelude::*;

use warcraft_rustcorder::coordinator::{AppSnapshot, Command};
use warcraft_rustcorder::domain::{
    ActivityDetails, Category, LibraryEntry, LibraryGame, Outcome, RecordingId, StorageLimit,
};

use super::filters::{self, Chip};
use super::library_view::LibraryView;
use super::{ActionSink, LayoutStore, ShellAction};

const MAX_VISIBLE_SUGGESTIONS: usize = 100;

/// Names the right-click gesture on GTK's row widgets, to find it again.
const ROW_MENU_GESTURE: &str = "wr-row-menu";

/// What the player area needs when a single row is chosen.
#[derive(Clone, Debug)]
pub struct Selection {
    pub id: RecordingId,
    /// Correlated local POV ids (primary first) for the viewpoint selector.
    pub viewpoints: Vec<RecordingId>,
}

/// Column families: the selected category maps to one family, which decides
/// the column set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Family {
    Raid,
    /// One Classic-family dungeon boss pull (Dungeons).
    DungeonBoss,
    Dungeon,
    Pvp,
    Clip,
    Manual,
}

fn family_of(category: &Category) -> Family {
    match category {
        Category::Raids => Family::Raid,
        Category::Dungeons => Family::DungeonBoss,
        Category::MythicPlus => Family::Dungeon,
        Category::TwoVTwo
        | Category::ThreeVThree
        | Category::FiveVFive
        | Category::Skirmish
        | Category::SoloShuffle
        | Category::Battlegrounds => Family::Pvp,
        Category::Clip => Family::Clip,
        Category::Manual => Family::Manual,
    }
}

/// Everything one table row displays, precomputed off the GTK thread's hot
/// path so factory bind callbacks are pure field reads.
#[derive(PartialEq)]
struct RowModel {
    id: RecordingId,
    media_path: PathBuf,
    /// Primary + correlated POV ids, the target of protect/delete.
    correlated_ids: Vec<RecordingId>,
    protected: bool,
    all_protected: bool,
    tag: Option<String>,
    details: String,
    result: String,
    date_ms: i64,
    duration_ms: u64,
    // Family-specific display fields; only the family's columns read them.
    encounter: String,
    place: String,
    pull: String,
    difficulty: String,
    difficulty_order: u8,
    level: i64,
    affixes: String,
    kind: String,
    source: String,
    outcome_order: u8,
    /// The Result cell's color class.
    result_css: Option<&'static str>,
    /// The recording player's class CSS class (from spec id), for the
    /// class-colored Details name.
    class_css: Option<&'static str>,
    /// Union of suggestion chips across primary + POVs, for AND filtering.
    combined: BTreeSet<Chip>,
}

impl RowModel {
    /// What a search looks through: the suggestions plus the row's own cells.
    fn texts(&self) -> impl Iterator<Item = &str> + Clone {
        let cells = [
            &self.details,
            &self.encounter,
            &self.place,
            &self.kind,
            &self.source,
        ];
        self.combined
            .iter()
            .map(|chip| chip.label.as_str())
            .chain(cells.into_iter().map(String::as_str))
            .chain(self.tag.as_deref())
    }

    /// The recording in a sentence, such as "Raszageth from 2026-10-26 21:33".
    fn name(&self) -> String {
        let what = [&self.encounter, &self.place, &self.source, &self.details]
            .into_iter()
            .find(|text| !text.is_empty())
            .map_or("the recording", String::as_str);
        format!("{what} from {}", format_date(self.date_ms))
    }
}

fn row_of(item: &glib::Object) -> Rc<RowModel> {
    item.downcast_ref::<BoxedAnyObject>()
        .expect("library rows are BoxedAnyObject")
        .borrow::<Rc<RowModel>>()
        .clone()
}

fn outcome_rank(outcome: Outcome) -> u8 {
    match outcome {
        Outcome::Win | Outcome::Complete => 0,
        Outcome::Loss | Outcome::Abandoned => 1,
        Outcome::Unknown => 2,
    }
}

fn difficulty_rank(id: Option<u32>) -> u8 {
    match id {
        Some(17) => 0, // LFR
        Some(14) => 1, // Normal
        Some(15) => 2, // Heroic
        Some(16) => 3, // Mythic
        _ => 4,
    }
}

fn raid_difficulty_label(id: Option<u32>, stored: Option<&str>) -> String {
    if let Some(stored) = stored.filter(|value| !value.is_empty()) {
        return stored.to_owned();
    }
    match id {
        Some(17) => "LFR",
        Some(14) => "Normal",
        Some(15) => "Heroic",
        Some(16) => "Mythic",
        _ => "",
    }
    .to_owned()
}

fn format_date(unix_ms: i64) -> String {
    glib::DateTime::from_unix_local(unix_ms / 1000)
        .and_then(|dt| dt.format("%Y-%m-%d %H:%M"))
        .map(|s| s.to_string())
        .unwrap_or_default()
}

fn details_line(entry: &LibraryEntry) -> String {
    match &entry.player {
        Some(player) if !player.name.is_empty() => player.name.clone(),
        _ => entry.title.clone(),
    }
}

fn result_label(entry: &LibraryEntry, family: Family) -> String {
    match (&entry.details, family) {
        (ActivityDetails::Raid { .. }, _) => match entry.outcome {
            Outcome::Win => "Kill",
            _ => "Wipe",
        }
        .to_owned(),
        (ActivityDetails::Dungeon { upgrade_level, .. }, _) => {
            if entry.outcome != Outcome::Complete {
                "Abandoned".to_owned()
            } else if upgrade_level.is_some_and(|level| level > 0) {
                format!("Timed +{}", upgrade_level.unwrap_or(0))
            } else {
                "Depleted".to_owned()
            }
        }
        (
            ActivityDetails::SoloRounds {
                rounds_won,
                rounds_played,
                ..
            },
            _,
        ) => match (rounds_won, rounds_played) {
            (Some(won), Some(played)) => format!("{won}/{played}"),
            _ => win_loss(entry.outcome),
        },
        _ => win_loss(entry.outcome),
    }
}

/// Mythic+ keys get their own colors: abandoned red, depleted orange.
fn result_css(entry: &LibraryEntry) -> Option<&'static str> {
    match (&entry.details, entry.outcome) {
        (ActivityDetails::Dungeon { upgrade_level, .. }, Outcome::Complete) => {
            if upgrade_level.is_some_and(|level| level > 0) {
                Some("wr-result-win")
            } else {
                Some("wr-result-depleted")
            }
        }
        (ActivityDetails::Dungeon { .. }, _) => Some("wr-result-abandoned"),
        (_, Outcome::Win | Outcome::Complete) => Some("wr-result-win"),
        (_, Outcome::Loss | Outcome::Abandoned) => Some("wr-result-loss"),
        (_, Outcome::Unknown) => None,
    }
}

fn win_loss(outcome: Outcome) -> String {
    match outcome {
        Outcome::Win => "Win",
        Outcome::Loss => "Loss",
        _ => "",
    }
    .to_owned()
}

fn affixes_label(affixes: &[u32]) -> String {
    affixes
        .iter()
        .map(|id| filters::affix_name(*id).unwrap_or_else(|| id.to_string()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Build one row per correlated activity of `category`, newest first.
fn build_rows(snapshot: &AppSnapshot, view: &LibraryView) -> Vec<Rc<RowModel>> {
    let category = &view.category;
    let by_id: HashMap<&RecordingId, &LibraryEntry> = snapshot
        .entries
        .iter()
        .map(|entry| (&entry.id, entry))
        .collect();
    let family = family_of(category);

    let mut rows: Vec<Rc<RowModel>> = snapshot
        .correlations
        .iter()
        .filter(|correlation| {
            by_id
                .get(&correlation.primary_id)
                .is_some_and(|entry| &entry.category == category && view.shows(entry))
        })
        .map(|correlation| {
            let primary = by_id
                .get(&correlation.primary_id)
                .copied()
                .expect("correlation primary is in the snapshot");
            let povs: Vec<&LibraryEntry> = correlation
                .local_pov_ids
                .iter()
                .filter_map(|id| by_id.get(id).copied())
                .collect();

            let mut correlated_ids = vec![primary.id.clone()];
            correlated_ids.extend(correlation.local_pov_ids.iter().cloned());

            let all_protected = primary.protected && povs.iter().all(|entry| entry.protected);
            let combined =
                filters::combined_suggestions(std::iter::once(primary).chain(povs.iter().copied()));

            let (
                encounter,
                place,
                pull,
                difficulty,
                difficulty_order,
                level,
                affixes,
                kind,
                source,
            ) = category_fields(primary, family);

            Rc::new(RowModel {
                id: primary.id.clone(),
                media_path: primary.media_path.clone(),
                correlated_ids,
                protected: primary.protected,
                all_protected,
                tag: primary.tag.clone(),
                details: details_line(primary),
                result: result_label(primary, family),
                date_ms: primary.start_unix_ms,
                duration_ms: primary.duration_ms,
                encounter,
                place,
                pull,
                difficulty,
                difficulty_order,
                level,
                affixes,
                kind,
                source,
                outcome_order: outcome_rank(primary.outcome),
                result_css: result_css(primary),
                class_css: primary
                    .player
                    .as_ref()
                    .and_then(|player| player.spec_id)
                    .and_then(filters::class_css_class),
                combined,
            })
        })
        .collect();

    // Default order: newest first. An active column sort overrides this.
    rows.sort_by_key(|row| std::cmp::Reverse(row.date_ms));
    rows
}

type CategoryFields = (
    String,
    String,
    String,
    String,
    u8,
    i64,
    String,
    String,
    String,
);

fn category_fields(entry: &LibraryEntry, family: Family) -> CategoryFields {
    let mut encounter = String::new();
    let mut place = String::new();
    let mut pull = String::new();
    let mut difficulty = String::new();
    let mut difficulty_order = 4;
    let mut level = 0;
    let mut affixes = String::new();
    let mut kind = String::new();
    let mut source = String::new();

    match (&entry.details, family) {
        (
            ActivityDetails::Raid {
                zone_name,
                encounter_name,
                difficulty_id,
                difficulty: stored,
                pull: pull_number,
                ..
            },
            Family::Raid | Family::DungeonBoss,
        ) => {
            encounter = encounter_name.clone().unwrap_or_default();
            place = zone_name.clone().unwrap_or_default();
            pull = pull_number
                .map(|value| value.to_string())
                .unwrap_or_default();
            difficulty = raid_difficulty_label(*difficulty_id, stored.as_deref());
            difficulty_order = difficulty_rank(*difficulty_id);
        }
        (
            ActivityDetails::Dungeon {
                dungeon_name,
                keystone_level,
                affixes: affix_ids,
                ..
            },
            Family::Dungeon,
        ) => {
            place = dungeon_name.clone().unwrap_or_default();
            level = keystone_level.map(i64::from).unwrap_or(0);
            affixes = affixes_label(affix_ids);
        }
        (ActivityDetails::ArenaOrBattleground { map_name, .. }, Family::Pvp) => {
            place = map_name.clone().unwrap_or_default();
        }
        (ActivityDetails::SoloRounds { map_name, .. }, Family::Pvp) => {
            place = map_name.clone().unwrap_or_default();
        }
        (
            ActivityDetails::Clip {
                source_category,
                source_title,
                ..
            },
            Family::Clip,
        ) => {
            kind = super::category_label(source_category).to_owned();
            source = source_title.clone().unwrap_or_default();
        }
        (_, Family::Manual) => {
            kind = "Manual".to_owned();
        }
        _ => {}
    }

    (
        encounter,
        place,
        pull,
        difficulty,
        difficulty_order,
        level,
        affixes,
        kind,
        source,
    )
}

/// Shared mutable view state referenced by every widget callback.
struct State {
    selected_chips: RefCell<Vec<Chip>>,
    date_range: Cell<Option<(i64, i64)>>,
    /// The typed search text, trimmed and in lowercase.
    query: RefCell<String>,
    available: RefCell<Vec<Chip>>,
    suggestions_dirty: Cell<bool>,
    suggestions_active: Cell<bool>,
    rebuilding_store: Cell<bool>,
    category: RefCell<Option<Category>>,
    game: Cell<Option<LibraryGame>>,
    /// A protect/tag/delete is in flight; the footer's buttons stay disabled
    /// until the authoritative snapshot arrives.
    mutation_pending: Cell<bool>,
    /// The library's size against its limit, as the footer words it.
    storage: RefCell<String>,
    /// The row the context menu was opened on, resolved again when an action
    /// runs so it acts on the current snapshot's row.
    menu_target: RefCell<Option<RecordingId>>,
    /// Primary ids of a delete in flight, to report how many went.
    deleting: RefCell<Vec<RecordingId>>,
    /// The authoritative index objects used to build the current rows.  Status
    /// and progress snapshots reuse these Arcs, so retaining them lets the GTK
    /// thread avoid rebuilding row metadata for unrelated updates.
    entries: RefCell<Option<Arc<Vec<LibraryEntry>>>>,
    correlations: RefCell<Option<Arc<Vec<warcraft_rustcorder::domain::CorrelatedActivity>>>>,
}

pub struct Library {
    pub widget: gtk4::Box,
    inner: Rc<Inner>,
}

struct Inner {
    sink: ActionSink,
    layout: Rc<LayoutStore>,
    on_select: Rc<dyn Fn(Option<Selection>)>,
    store: gio::ListStore,
    filter: gtk4::CustomFilter,
    filter_model: gtk4::FilterListModel,
    selection: gtk4::MultiSelection,
    column_view: gtk4::ColumnView,
    stack: gtk4::Stack,
    chips_box: gtk4::Box,
    chips_row: gtk4::Box,
    search: gtk4::SearchEntry,
    suggestion_popover: gtk4::Popover,
    suggestion_model: gio::ListStore,
    suggestion_list: gtk4::ListView,
    date_label: gtk4::Label,
    from_calendar: gtk4::Calendar,
    to_calendar: gtk4::Calendar,
    footer_label: gtk4::Label,
    protect_button: gtk4::Button,
    delete_button: gtk4::Button,
    row_menu: gtk4::PopoverMenu,
    state: State,
}

impl Library {
    pub fn new(
        sink: ActionSink,
        layout: Rc<LayoutStore>,
        on_select: Rc<dyn Fn(Option<Selection>)>,
    ) -> Self {
        let store = gio::ListStore::new::<BoxedAnyObject>();
        let filter = gtk4::CustomFilter::new(|_| true);
        let filter_model = gtk4::FilterListModel::new(Some(store.clone()), Some(filter.clone()));
        let sort_model = gtk4::SortListModel::new(Some(filter_model.clone()), None::<gtk4::Sorter>);
        let selection = gtk4::MultiSelection::new(Some(sort_model.clone()));
        let column_view = gtk4::ColumnView::new(Some(selection.clone()));
        column_view.set_hexpand(true);
        column_view.set_vexpand(true);
        column_view.add_css_class("data-table");
        sort_model.set_sorter(column_view.sorter().as_ref());

        let scroll = gtk4::ScrolledWindow::new();
        scroll.set_child(Some(&column_view));
        scroll.set_vexpand(true);
        // Keep the compact overlay scrollbar used elsewhere in the shell.
        scroll.set_overlay_scrolling(true);

        let empty = adw::StatusPage::new();
        empty.set_title("No recordings in this category");
        empty.set_description(Some("Recordings in the selected category appear here."));
        empty.set_vexpand(true);
        let filtered_empty = adw::StatusPage::new();
        filtered_empty.set_title("No matches");
        filtered_empty.set_description(Some(
            "No recording in this category fits the search and filters.",
        ));
        filtered_empty.set_vexpand(true);

        // Shown until the first snapshot, which carries the startup scan.
        let spinner = adw::Spinner::new();
        spinner.set_size_request(32, 32);
        let loading_label = gtk4::Label::new(Some("Loading recordings…"));
        loading_label.add_css_class("dim-label");
        let loading = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
        loading.set_valign(gtk4::Align::Center);
        loading.set_vexpand(true);
        loading.append(&spinner);
        loading.append(&loading_label);

        let stack = gtk4::Stack::new();
        stack.add_named(&loading, Some("loading"));
        stack.add_named(&scroll, Some("table"));
        stack.add_named(&empty, Some("empty"));
        stack.add_named(&filtered_empty, Some("filtered-empty"));
        stack.set_visible_child_name("loading");
        stack.set_transition_type(gtk4::StackTransitionType::Crossfade);
        stack.set_transition_duration(180);

        // Toolbar: search entry, date-range popover, clear.
        let search = gtk4::SearchEntry::new();
        search.set_placeholder_text(Some("Search recordings"));
        search.set_hexpand(true);
        let suggestion_model = gio::ListStore::new::<BoxedAnyObject>();
        let suggestion_selection = gtk4::NoSelection::new(Some(suggestion_model.clone()));
        let suggestion_list =
            gtk4::ListView::new(Some(suggestion_selection), Some(suggestion_factory()));
        suggestion_list.set_single_click_activate(true);
        // Search owns keyboard focus (Tab/Enter acceptance); pointer activation
        // must not steal it and collapse the popover before the click arrives.
        suggestion_list.set_focusable(false);
        suggestion_list.add_css_class("boxed-list");
        let suggestion_scroll = gtk4::ScrolledWindow::new();
        suggestion_scroll.set_policy(gtk4::PolicyType::Never, gtk4::PolicyType::Automatic);
        suggestion_scroll.set_max_content_height(280);
        suggestion_scroll.set_propagate_natural_height(true);
        suggestion_scroll.set_child(Some(&suggestion_list));
        let suggestion_popover = gtk4::Popover::new();
        suggestion_popover.set_parent(&search);
        suggestion_popover.set_autohide(false);
        // A click on a row would otherwise move focus into the popover and
        // strand it there once the chip is added, so typing stops reaching the
        // search entry.
        suggestion_popover.set_can_focus(false);
        suggestion_popover.set_has_arrow(false);
        suggestion_popover.set_position(gtk4::PositionType::Bottom);
        suggestion_popover.set_halign(gtk4::Align::Start);
        suggestion_popover.set_child(Some(&suggestion_scroll));

        let date = build_date_control();
        let date_label = date.label.clone();
        let from_calendar = date.from_calendar.clone();
        let to_calendar = date.to_calendar.clone();

        let toolbar = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        toolbar.set_margin_top(6);
        toolbar.set_margin_bottom(6);
        toolbar.set_margin_start(12);
        toolbar.set_margin_end(12);
        toolbar.append(&search);
        toolbar.append(&date.button);

        // Active chips row (hidden until a chip or date range exists).
        let chips_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        chips_box.set_hexpand(true);
        let clear_button = gtk4::Button::with_label("Clear");
        clear_button.add_css_class("flat");
        let chips_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        chips_row.set_margin_start(12);
        chips_row.set_margin_end(12);
        chips_row.set_margin_bottom(6);
        chips_row.append(&chips_box);
        chips_row.append(&clear_button);
        chips_row.set_visible(false);

        // Footer: what the table and the library hold, or the selection and
        // its actions. Always there, so the table never moves under a click.
        let footer_label = gtk4::Label::new(None);
        footer_label.set_hexpand(true);
        footer_label.set_xalign(0.0);
        footer_label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        let protect_button = gtk4::Button::with_label("Protect");
        protect_button.set_sensitive(false);
        let delete_button = gtk4::Button::with_label("Delete");
        delete_button.set_sensitive(false);
        let footer = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        footer.set_margin_top(6);
        footer.set_margin_bottom(6);
        footer.set_margin_start(12);
        footer.set_margin_end(12);
        footer.append(&footer_label);
        footer.append(&protect_button);
        footer.append(&delete_button);

        let widget = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        widget.append(&toolbar);
        widget.append(&chips_row);
        widget.append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));
        widget.append(&stack);
        widget.append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));
        widget.append(&footer);

        // One context menu for every row; its `row.*` actions live on `widget`.
        let row_menu = gtk4::PopoverMenu::from_model(None::<&gio::MenuModel>);
        row_menu.set_has_arrow(false);
        row_menu.set_halign(gtk4::Align::Start);
        row_menu.set_parent(&widget);

        let inner = Rc::new(Inner {
            sink,
            layout,
            on_select,
            store,
            filter,
            filter_model,
            selection,
            column_view,
            stack,
            chips_box,
            chips_row,
            search,
            suggestion_popover,
            suggestion_model,
            suggestion_list,
            date_label,
            from_calendar,
            to_calendar,
            footer_label,
            protect_button,
            delete_button,
            row_menu,
            state: State {
                selected_chips: RefCell::new(Vec::new()),
                date_range: Cell::new(None),
                query: RefCell::new(String::new()),
                available: RefCell::new(Vec::new()),
                suggestions_dirty: Cell::new(true),
                suggestions_active: Cell::new(false),
                rebuilding_store: Cell::new(false),
                category: RefCell::new(None),
                game: Cell::new(None),
                mutation_pending: Cell::new(false),
                storage: RefCell::new(String::new()),
                menu_target: RefCell::new(None),
                deleting: RefCell::new(Vec::new()),
                entries: RefCell::new(None),
                correlations: RefCell::new(None),
            },
        });

        inner.install_filter();
        inner.connect_search();
        inner.connect_selection();
        inner.connect_bulk_actions(&clear_button);
        inner.connect_date_apply(&date);
        inner.install_row_actions(&widget);

        Self { widget, inner }
    }

    /// Select the row that holds this recording, if the table shows it.
    pub fn select(&self, id: &RecordingId) {
        let selection = &self.inner.selection;
        let row = (0..selection.n_items()).find(|index| {
            selection.item(*index).is_some_and(|item| {
                let row = row_of(&item);
                &row.id == id || row.correlated_ids.contains(id)
            })
        });
        if let Some(row) = row {
            self.inner
                .column_view
                .scroll_to(row, None, gtk4::ListScrollFlags::SELECT, None);
        }
    }

    /// Rebuild from the authoritative snapshot. Cheap when nothing relevant
    /// changed: unchanged rows keep their objects, and an unchanged table
    /// skips the store update.
    pub fn apply(&self, snapshot: &AppSnapshot, view: &LibraryView) {
        self.inner.apply(snapshot, view);
    }
}

impl Inner {
    fn install_filter(self: &Rc<Self>) {
        let this = Rc::clone(self);
        self.filter.set_filter_func(move |item| {
            let row = row_of(item);
            let chips = this.state.selected_chips.borrow();
            filters::row_matches(
                &row.combined,
                row.date_ms,
                &chips,
                this.state.date_range.get(),
            ) && filters::text_matches(row.texts(), &this.state.query.borrow())
        });
        // React to filter results: empty state, suggestions, and the footer.
        let this = Rc::clone(self);
        self.filter_model.connect_items_changed(move |_, _, _, _| {
            if !this.state.rebuilding_store.get() {
                this.after_filter_change();
                this.update_footer(&this.selected_rows());
            }
        });
    }

    fn connect_search(self: &Rc<Self>) {
        // Keyboard focus lives on the entry's inner text widget, never on the
        // SearchEntry itself, so its `has-focus` stays false; a focus
        // controller tracks focus anywhere inside the entry instead.
        let focus = gtk4::EventControllerFocus::new();
        // `changed` rather than the debounced `search-changed`, so a pending
        // emission cannot reopen suggestions just dismissed with Escape.
        // Typing brings dismissed suggestions back.
        let this = Rc::clone(self);
        let tracker = focus.clone();
        self.search.connect_changed(move |search| {
            this.state.suggestions_active.set(tracker.contains_focus());
            let query = search.text().trim().to_lowercase();
            if *this.state.query.borrow() != query {
                this.state.query.replace(query);
                this.filter.changed(gtk4::FilterChange::Different);
            }
            this.refresh_suggestion_popover();
        });
        let this = Rc::clone(self);
        focus.connect_enter(move |_| {
            this.state.suggestions_active.set(true);
            this.refresh_suggestion_popover();
        });
        let this = Rc::clone(self);
        focus.connect_leave(move |_| {
            this.state.suggestions_active.set(false);
            this.refresh_suggestion_popover();
        });
        self.search.add_controller(focus);
        // Escape dismisses the suggestions.
        let this = Rc::clone(self);
        self.search.connect_stop_search(move |_| {
            this.state.suggestions_active.set(false);
            this.refresh_suggestion_popover();
        });
        // Enter accepts the top narrowed suggestion.
        let this = Rc::clone(self);
        self.search.connect_activate(move |_| {
            this.accept_first_suggestion();
        });
        // A plain Tab also accepts the top shown suggestion for typed text;
        // with nothing typed, nothing matching, the suggestions dismissed, or
        // a modifier held, it moves focus as usual.
        let key = gtk4::EventControllerKey::new();
        let this = Rc::clone(self);
        key.connect_key_pressed(move |_, keyval, _, modifiers| {
            if keyval != gtk4::gdk::Key::Tab
                || modifiers.intersects(gtk4::accelerator_get_default_mod_mask())
                || !this.state.suggestions_active.get()
                || this.search.text().trim().is_empty()
            {
                return glib::Propagation::Proceed;
            }
            match this.narrowed_suggestions().into_iter().next() {
                Some(chip) => {
                    this.add_chip(chip);
                    glib::Propagation::Stop
                }
                None => glib::Propagation::Proceed,
            }
        });
        self.search.add_controller(key);

        let this = Rc::clone(self);
        self.suggestion_list.connect_activate(move |_, position| {
            if let Some(item) = this.suggestion_model.item(position) {
                this.add_chip(chip_of(&item));
            }
        });
    }

    fn connect_selection(self: &Rc<Self>) {
        let this = Rc::clone(self);
        self.selection.connect_selection_changed(move |_, _, _| {
            this.after_selection_change();
        });
    }

    fn connect_bulk_actions(self: &Rc<Self>, clear_button: &gtk4::Button) {
        let this = Rc::clone(self);
        self.protect_button.connect_clicked(move |_| {
            this.bulk_set_protected();
        });
        let this = Rc::clone(self);
        self.delete_button.connect_clicked(move |_| {
            this.confirm_delete(this.selected_rows());
        });
        let this = Rc::clone(self);
        clear_button.connect_clicked(move |_| {
            this.clear_filters();
        });
    }

    fn connect_date_apply(self: &Rc<Self>, date: &DateControl) {
        let popover = date.button.popover().expect("date control has a popover");
        let this = Rc::clone(self);
        let pop = popover.clone();
        date.apply.connect_clicked(move |_| {
            this.apply_date_range();
            pop.popdown();
        });
        let this = Rc::clone(self);
        date.clear.connect_clicked(move |_| {
            this.clear_date_range();
            popover.popdown();
        });
    }

    // --- filtering feedback -------------------------------------------------

    fn after_filter_change(self: &Rc<Self>) {
        self.state.suggestions_dirty.set(true);
        if self.state.suggestions_active.get() {
            self.refresh_available_suggestions();
        }
        self.update_stack();
        self.refresh_suggestion_popover();
    }

    fn update_stack(&self) {
        // Stay on "loading" until a snapshot has built the store.
        if self.state.category.borrow().is_none() {
            return;
        }
        let name = if self.store.n_items() == 0 {
            "empty"
        } else if self.filter_model.n_items() == 0 {
            "filtered-empty"
        } else {
            "table"
        };
        self.stack.set_visible_child_name(name);
    }

    /// Suggestions come from the currently *filtered* rows, deduped by label
    /// and minus the already-selected chips.
    fn refresh_available_suggestions(&self) {
        let mut seen: HashSet<String> = HashSet::new();
        let mut chips = Vec::new();
        for index in 0..self.filter_model.n_items() {
            if let Some(item) = self.filter_model.item(index) {
                let row = row_of(&item);
                for chip in &row.combined {
                    if !seen.contains(&chip.label) {
                        seen.insert(chip.label.clone());
                        chips.push(chip.clone());
                    }
                }
            }
        }
        chips.sort_unstable();
        *self.state.available.borrow_mut() = chips;
        self.state.suggestions_dirty.set(false);
    }

    fn refresh_suggestion_popover(self: &Rc<Self>) {
        if !self.state.suggestions_active.get() {
            self.suggestion_popover.popdown();
            return;
        }
        if self.state.suggestions_dirty.get() {
            self.refresh_available_suggestions();
        }
        self.rebuild_suggestion_model(&self.search.text());
        if self.suggestion_model.n_items() > 0 {
            self.suggestion_popover.popup();
        } else {
            self.suggestion_popover.popdown();
        }
    }

    fn rebuild_suggestion_model(&self, query: &str) {
        let suggestions: Vec<BoxedAnyObject> = self
            .state
            .available_narrowed_with(query)
            .into_iter()
            .map(BoxedAnyObject::new)
            .collect();
        self.suggestion_model
            .splice(0, self.suggestion_model.n_items(), &suggestions);
    }

    /// The suggestions matching the typed text, rebuilt first if the rows
    /// changed since, so keyboard acceptance never sees a stale list.
    fn narrowed_suggestions(&self) -> Vec<Chip> {
        if self.state.suggestions_dirty.get() {
            self.refresh_available_suggestions();
        }
        self.state.available_narrowed_with(&self.search.text())
    }

    fn accept_first_suggestion(self: &Rc<Self>) {
        if let Some(chip) = self.narrowed_suggestions().into_iter().next() {
            self.add_chip(chip);
        }
    }

    // --- chips and dates ----------------------------------------------------

    fn add_chip(self: &Rc<Self>, chip: Chip) {
        {
            let mut selected = self.state.selected_chips.borrow_mut();
            if selected.iter().any(|existing| existing.label == chip.label) {
                return;
            }
            selected.push(chip);
        }
        self.search.set_text("");
        self.refilter();
    }

    fn remove_chip(self: &Rc<Self>, label: &str) {
        self.state
            .selected_chips
            .borrow_mut()
            .retain(|chip| chip.label != label);
        self.refilter();
    }

    fn clear_filters(self: &Rc<Self>) {
        self.state.selected_chips.borrow_mut().clear();
        self.state.date_range.set(None);
        self.search.set_text("");
        self.from_calendar
            .select_day(&glib::DateTime::now_local().unwrap());
        self.to_calendar
            .select_day(&glib::DateTime::now_local().unwrap());
        self.date_label.set_text("Date range");
        self.refilter();
    }

    fn clear_date_range(self: &Rc<Self>) {
        self.state.date_range.set(None);
        self.date_label.set_text("Date range");
        self.refilter();
    }

    fn apply_date_range(self: &Rc<Self>) {
        let mut from = self.from_calendar.date();
        let mut to = self.to_calendar.date();
        // A backwards range means the user picked the ends the other way round.
        if day_start_ms(&from) > day_start_ms(&to) {
            std::mem::swap(&mut from, &mut to);
            self.from_calendar.select_day(&from);
            self.to_calendar.select_day(&to);
        }
        // Inclusive local-day boundaries: 00:00:00.000 to 23:59:59.999. The end
        // is the start of the following local day minus a millisecond, so DST
        // days (23 or 25 hours) stay exactly one calendar day wide.
        let start = day_start_ms(&from);
        let end = to
            .add_days(1)
            .map(|next| day_start_ms(&next) - 1)
            .unwrap_or_else(|_| day_start_ms(&to) + 86_400_000 - 1);
        self.state.date_range.set(Some((start, end)));
        self.date_label.set_text(&format!(
            "{} – {}",
            from.format("%Y-%m-%d").unwrap_or_default(),
            to.format("%Y-%m-%d").unwrap_or_default()
        ));
        self.refilter();
    }

    fn refilter(self: &Rc<Self>) {
        self.filter.changed(gtk4::FilterChange::Different);
        self.rebuild_chip_row();
        self.after_filter_change();
    }

    fn rebuild_chip_row(self: &Rc<Self>) {
        super::clear_box(&self.chips_box);
        let chips = self.state.selected_chips.borrow().clone();
        for chip in &chips {
            let button = chip_pill(chip);
            let this = Rc::clone(self);
            let label = chip.label.clone();
            button.connect_clicked(move |_| this.remove_chip(&label));
            self.chips_box.append(&button);
        }
        let has_filter = !chips.is_empty() || self.state.date_range.get().is_some();
        self.chips_row.set_visible(has_filter);
    }

    // --- selection and player load -----------------------------------------

    fn after_selection_change(self: &Rc<Self>) {
        let selected = self.selected_rows();
        let count = selected.len();
        // Load the sole selection into the player; multiselect does not load.
        if count == 1 {
            let row = &selected[0];
            (self.on_select)(Some(Selection {
                id: row.id.clone(),
                viewpoints: row.correlated_ids.clone(),
            }));
        } else if count == 0 && !self.state.rebuilding_store.get() {
            // Deselecting the last row unloads it, like deleting it does.
            (self.on_select)(None);
        }
        self.update_footer(&selected);
    }

    fn selected_rows(&self) -> Vec<Rc<RowModel>> {
        let bitset = self.selection.selection();
        let mut rows = Vec::new();
        for index in 0..self.selection.n_items() {
            if bitset.contains(index)
                && let Some(item) = self.selection.item(index)
            {
                rows.push(row_of(&item));
            }
        }
        rows
    }

    fn update_footer(&self, selected: &[Rc<RowModel>]) {
        let rows = selected.len();
        let text = if rows > 0 {
            format!("{rows} recording{} selected", plural(rows))
        } else if self.state.category.borrow().is_none() {
            // Nothing is known before the first snapshot.
            String::new()
        } else {
            let shown = self.filter_model.n_items() as usize;
            let storage = self.state.storage.borrow();
            format!("{shown} recording{} · {storage}", plural(shown))
        };
        self.footer_label.set_text(&text);
        // Unless every selected viewpoint is protected the action is Protect;
        // only an all-protected selection unprotects.
        let all_protected = rows > 0 && selected.iter().all(|row| row.all_protected);
        self.protect_button.set_label(protect_label(all_protected));
        let usable = rows > 0 && !self.state.mutation_pending.get();
        self.protect_button.set_sensitive(usable);
        self.delete_button.set_sensitive(usable);
        // Red only while there is something to delete.
        if rows > 0 {
            self.footer_label.remove_css_class("dim-label");
            self.delete_button.add_css_class("destructive-action");
        } else {
            self.footer_label.add_css_class("dim-label");
            self.delete_button.remove_css_class("destructive-action");
        }
    }

    fn bulk_set_protected(self: &Rc<Self>) {
        let selected = self.selected_rows();
        if selected.is_empty() {
            return;
        }
        let value = !selected.iter().all(|row| row.all_protected);
        let ids = viewpoint_ids(&selected);
        self.send_mutation(Command::SetProtected { ids, value });
    }

    fn confirm_delete(self: &Rc<Self>, selected: Vec<Rc<RowModel>>) {
        if selected.is_empty() {
            return;
        }
        let ids = viewpoint_ids(&selected);
        let primaries: Vec<RecordingId> = selected.iter().map(|row| row.id.clone()).collect();
        let rows = selected.len();
        // Viewpoints only get a mention when the selection has extra ones.
        let viewpoints = if ids.len() > rows {
            format!(" and all {} viewpoint files", ids.len())
        } else {
            String::new()
        };
        let what = match selected.as_slice() {
            [row] => row.name(),
            _ => format!("{rows} recordings"),
        };
        let body = format!(
            "Delete {what}{viewpoints}? This permanently removes the media files and \
             their metadata sidecars.",
        );
        let heading = format!("Delete recording{}", plural(rows));
        let dialog = adw::AlertDialog::new(Some(&heading), Some(&body));
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("delete", "Delete");
        dialog.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        let this = Rc::clone(self);
        dialog.connect_response(None, move |_, response| {
            if response != "delete" {
                return;
            }
            // The player lets go of the file first: Windows cannot delete
            // one that is open.
            (this.on_select)(None);
            if this.send_mutation(Command::Delete { ids: ids.clone() }) {
                *this.state.deleting.borrow_mut() = primaries.clone();
            }
        });
        dialog.present(Some(&self.widget_root()));
    }

    fn send_mutation(self: &Rc<Self>, command: Command) -> bool {
        let sent = (self.sink)(ShellAction::Command(command));
        if sent {
            self.state.mutation_pending.set(true);
            self.protect_button.set_sensitive(false);
            self.delete_button.set_sensitive(false);
        }
        sent
    }

    // --- per-row actions ----------------------------------------------------

    fn toggle_protect(self: &Rc<Self>, row: &RowModel) -> bool {
        // A single-row star applies to that activity's viewpoints, using the
        // same all-protected toggle rule as the bulk bar.
        self.send_mutation(Command::SetProtected {
            ids: row.correlated_ids.clone(),
            value: !row.all_protected,
        })
    }

    fn edit_tag(self: &Rc<Self>, row: &RowModel) {
        let entry = gtk4::Entry::new();
        entry.set_max_length(1024);
        entry.set_activates_default(true);
        if let Some(tag) = &row.tag {
            entry.set_text(tag);
        }
        let dialog = adw::AlertDialog::new(Some("Edit tag"), None);
        dialog.set_extra_child(Some(&entry));
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("save", "Save");
        dialog.set_response_appearance("save", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("save"));
        dialog.set_close_response("cancel");
        let this = Rc::clone(self);
        let id = row.id.clone();
        dialog.connect_response(None, move |_, response| {
            if response == "save" {
                // The entry caps input at 1024 characters; trim and let storage
                // clear the tag when it is empty.
                this.send_mutation(Command::SetTag {
                    id: id.clone(),
                    tag: entry.text().trim().to_owned(),
                });
            }
        });
        dialog.present(Some(&self.widget_root()));
    }

    fn reveal(&self, row: &RowModel) {
        let launcher = gtk4::FileLauncher::new(Some(&gio::File::for_path(&row.media_path)));
        let parent = self.widget_root().root().and_downcast::<gtk4::Window>();
        launcher.open_containing_folder(parent.as_ref(), None::<&gio::Cancellable>, |result| {
            if let Err(error) = result {
                tracing::warn!(%error, "could not reveal the recording");
            }
        });
    }

    fn widget_root(&self) -> gtk4::Widget {
        self.stack.clone().upcast()
    }

    // --- snapshot application ----------------------------------------------

    fn apply(self: &Rc<Self>, snapshot: &AppSnapshot, view: &LibraryView) {
        self.state.mutation_pending.set(false);
        *self.state.storage.borrow_mut() = storage_text(snapshot);
        let category = view.category.clone();
        let previous = self.state.category.replace(Some(category.clone()));
        let game_changed = self.state.game.replace(view.game) != view.game;
        let category_changed = previous.as_ref() != Some(&category) || game_changed;
        if category_changed {
            // Categories in one family share their column set, so 2v2 to 3v3
            // keeps its columns, and the widths the user dragged them to.
            let family_changed = previous
                .as_ref()
                .is_none_or(|previous| family_of(previous) != family_of(&category));
            self.reset_for_category(&category, family_changed);
        }

        let index_changed = self
            .state
            .entries
            .borrow()
            .as_ref()
            .is_none_or(|entries| !Arc::ptr_eq(entries, &snapshot.entries))
            || self
                .state
                .correlations
                .borrow()
                .as_ref()
                .is_none_or(|correlations| !Arc::ptr_eq(correlations, &snapshot.correlations));
        if !category_changed && !index_changed {
            // Progress, recorder-state, and active-timeline snapshots do not
            // change the library.  In particular, do not rebuild suggestion
            // sets or touch the virtualized store while FFmpeg reports work.
            self.update_footer(&self.selected_rows());
            return;
        }
        *self.state.entries.borrow_mut() = Some(Arc::clone(&snapshot.entries));
        *self.state.correlations.borrow_mut() = Some(Arc::clone(&snapshot.correlations));
        if index_changed {
            self.report_deleted(snapshot);
        }

        // Unchanged rows keep their row object, so GTK sees them as the same
        // items: their widgets, focus, scroll anchor, and selection survive.
        let previous: HashMap<RecordingId, BoxedAnyObject> = self
            .store
            .iter::<BoxedAnyObject>()
            .filter_map(Result::ok)
            .map(|object| (row_of(object.upcast_ref()).id.clone(), object))
            .collect();
        let rows: Vec<BoxedAnyObject> = build_rows(snapshot, view)
            .into_iter()
            .map(|row| match previous.get(&row.id) {
                Some(object) if *object.borrow::<Rc<RowModel>>() == row => object.clone(),
                _ => BoxedAnyObject::new(row),
            })
            .collect();
        let unchanged = rows.len() == previous.len()
            && rows
                .iter()
                .zip(self.store.iter::<BoxedAnyObject>())
                .all(|(row, current)| current.is_ok_and(|current| &current == row));
        if !category_changed && unchanged {
            // Nothing the table shows changed; refresh the footer only.
            self.update_footer(&self.selected_rows());
            return;
        }

        // Remember the selection so a snapshot-driven rebuild (tag/protect/new
        // finalize) does not silently jump the player to a different recording.
        let previously: HashSet<RecordingId> = self
            .selected_rows()
            .iter()
            .map(|row| row.id.clone())
            .collect();

        // New recordings land at the top. GTK keeps the selected row in place,
        // which would push them out of view, so a list at the top stays there.
        let at_top = self
            .column_view
            .vadjustment()
            .is_none_or(|adj| adj.value() < 1.0);

        self.state.rebuilding_store.set(true);
        self.store.splice(0, self.store.n_items(), &rows);
        self.state.rebuilding_store.set(false);
        self.after_filter_change();

        // Re-select the surviving rows in one change; rows that kept their
        // object are still selected, so an unchanged selection emits nothing.
        // If none survive (a fresh category, or the selection was deleted or
        // filtered out) nothing is selected: a recording only loads, with its
        // decoder and video memory, once the user picks one.
        let visible = self.selection.n_items();
        let wanted = gtk4::Bitset::new_empty();
        for index in 0..visible {
            if let Some(item) = self.selection.item(index)
                && previously.contains(&row_of(&item).id)
            {
                wanted.add(index);
            }
        }
        if wanted.is_empty() {
            // Removing rows does not emit `selection-changed`, so unload a
            // recording that just left the table.
            (self.on_select)(None);
        } else {
            self.selection
                .set_selection(&wanted, &gtk4::Bitset::new_range(0, visible));
        }
        if at_top && visible > 0 {
            self.column_view
                .scroll_to(0, None, gtk4::ListScrollFlags::NONE, None);
        }
        self.update_footer(&self.selected_rows());
    }

    /// The first index change after a delete carries its result; failures
    /// arrive as problems, so only the rows actually gone are reported.
    fn report_deleted(&self, snapshot: &AppSnapshot) {
        let deleting = self.state.deleting.take();
        if deleting.is_empty() {
            return;
        }
        let present: HashSet<&RecordingId> =
            snapshot.entries.iter().map(|entry| &entry.id).collect();
        let gone = deleting.iter().filter(|id| !present.contains(id)).count();
        if gone > 0 {
            self.toast(&format!("Deleted {gone} recording{}", plural(gone)));
        }
    }

    /// Toasts go to the shell's overlay, found up the widget tree.
    fn toast(&self, title: &str) {
        if let Some(overlay) = self
            .stack
            .ancestor(adw::ToastOverlay::static_type())
            .and_downcast::<adw::ToastOverlay>()
        {
            overlay.add_toast(adw::Toast::new(title));
        }
    }

    fn reset_for_category(self: &Rc<Self>, category: &Category, family_changed: bool) {
        // Category change clears chips, dates, selection, and any active sort,
        // and swaps in the family's columns.
        self.state.selected_chips.borrow_mut().clear();
        self.state.date_range.set(None);
        self.search.set_text("");
        self.date_label.set_text("Date range");
        self.rebuild_chip_row();
        self.selection.unselect_all();
        if family_changed {
            // The snapshot replaces every row right after this. Removing and
            // adding columns with the old rows still in place would have GTK
            // rebuild cells in each of them first.
            self.state.rebuilding_store.set(true);
            self.store.remove_all();
            self.state.rebuilding_store.set(false);
        }
        self.column_view
            .sort_by_column(None::<&gtk4::ColumnViewColumn>, gtk4::SortType::Ascending);
        if family_changed {
            self.rebuild_columns(family_of(category));
        }
        (self.on_select)(None);
    }

    fn rebuild_columns(self: &Rc<Self>, family: Family) {
        while let Some(column) = self.column_view.columns().item(0) {
            let column = column
                .downcast::<gtk4::ColumnViewColumn>()
                .expect("column view holds columns");
            self.column_view.remove_column(&column);
        }
        for column in self.columns_for(family) {
            self.bind_column_width(&column);
            self.column_view.append_column(&column);
        }
    }

    /// Restore and keep recording the width the user dragged. `fixed-width` is
    /// only ever written by the column view's own resize gesture, so the
    /// notification is a clean user-intent signal.
    fn bind_column_width(self: &Rc<Self>, column: &gtk4::ColumnViewColumn) {
        if !column.is_resizable() {
            return;
        }
        let Some(title) = column.title().map(|title| title.to_string()) else {
            return;
        };
        if let Some(width) = self.layout.column_width(&title) {
            column.set_fixed_width(width);
        }
        let layout = Rc::clone(&self.layout);
        column.connect_fixed_width_notify(move |column| {
            layout.set_column_width(&title, column.fixed_width());
        });
    }

    fn columns_for(self: &Rc<Self>, family: Family) -> Vec<gtk4::ColumnViewColumn> {
        let mut columns = vec![self.star_column(), Self::details_column()];
        match family {
            Family::Raid => {
                columns.push(text_column(
                    "Encounter",
                    true,
                    |r| r.encounter.clone(),
                    sort_by(|r| r.encounter.clone()),
                ));
                columns.push(result_column());
                columns.push(text_column(
                    "Pull",
                    false,
                    |r| r.pull.clone(),
                    sort_by(|r| r.pull.parse::<i64>().unwrap_or(0)),
                ));
                columns.push(text_column(
                    "Difficulty",
                    false,
                    |r| r.difficulty.clone(),
                    sort_by(|r| r.difficulty_order),
                ));
                columns.push(self.duration_column());
                columns.push(self.date_column());
            }
            Family::DungeonBoss => {
                columns.push(text_column(
                    "Dungeon",
                    true,
                    |r| r.place.clone(),
                    sort_by(|r| r.place.clone()),
                ));
                columns.push(text_column(
                    "Encounter",
                    true,
                    |r| r.encounter.clone(),
                    sort_by(|r| r.encounter.clone()),
                ));
                columns.push(result_column());
                columns.push(self.duration_column());
                columns.push(self.date_column());
            }
            Family::Dungeon => {
                columns.push(text_column(
                    "Dungeon",
                    true,
                    |r| r.place.clone(),
                    sort_by(|r| r.place.clone()),
                ));
                columns.push(result_column());
                columns.push(text_column(
                    "Level",
                    false,
                    level_label,
                    sort_by(|r| r.level),
                ));
                columns.push(text_column(
                    "Affixes",
                    false,
                    |r| r.affixes.clone(),
                    sort_by(|r| r.affixes.clone()),
                ));
                columns.push(self.duration_column());
                columns.push(self.date_column());
            }
            Family::Pvp => {
                columns.push(text_column(
                    "Map",
                    true,
                    |r| r.place.clone(),
                    sort_by(|r| r.place.clone()),
                ));
                columns.push(result_column());
                columns.push(self.duration_column());
                columns.push(self.date_column());
            }
            Family::Clip => {
                columns.push(text_column(
                    "Type",
                    false,
                    |r| r.kind.clone(),
                    sort_by(|r| r.kind.clone()),
                ));
                columns.push(text_column(
                    "Source activity",
                    true,
                    |r| r.source.clone(),
                    sort_by(|r| r.source.clone()),
                ));
                columns.push(self.duration_column());
                columns.push(self.date_column());
            }
            Family::Manual => {
                columns.push(text_column(
                    "Type",
                    true,
                    |r| r.kind.clone(),
                    sort_by(|r| r.kind.clone()),
                ));
                columns.push(self.duration_column());
                columns.push(self.date_column());
            }
        }
        columns
    }

    fn duration_column(&self) -> gtk4::ColumnViewColumn {
        text_column(
            "Duration",
            false,
            |r| super::format_clock(r.duration_ms),
            sort_by(|r| r.duration_ms),
        )
    }

    fn date_column(&self) -> gtk4::ColumnViewColumn {
        let column = label_column("Date", |label, row| {
            // Keep the final text column clear of the vertical scrollbar.
            label.set_margin_end(6);
            label.set_text(&format_date(row.date_ms));
        });
        column.set_sorter(Some(&sort_by(|r| r.date_ms)));
        column
    }

    fn star_column(self: &Rc<Self>) -> gtk4::ColumnViewColumn {
        let factory = gtk4::SignalListItemFactory::new();
        let this = Rc::clone(self);
        factory.connect_setup(move |_, item| {
            let item = item.downcast_ref::<gtk4::ListItem>().unwrap();
            let button = gtk4::Button::new();
            button.add_css_class("flat");
            button.set_valign(gtk4::Align::Center);
            // Right-click anywhere on the row opens its menu (protect, tag,
            // reveal, delete), for whichever row the recycled cells show when
            // pressed. The row widget is GTK's own and only reachable from a
            // cell inside it, so this cell, the first in every table, hangs
            // the gesture on it when it first appears.
            let gesture = gtk4::GestureClick::new();
            gesture.set_name(Some(ROW_MENU_GESTURE));
            gesture.set_button(gtk4::gdk::BUTTON_SECONDARY);
            let menu = Rc::clone(&this);
            let weak_item = item.downgrade();
            gesture.connect_pressed(move |gesture, _, x, y| {
                if let (Some(row), Some(widget)) = (bound_row(&weak_item), gesture.widget()) {
                    gesture.set_state(gtk4::EventSequenceState::Claimed);
                    menu.show_row_menu(&row, &widget, x, y);
                }
            });
            button.connect_map(move |button| {
                if gesture.widget().is_none()
                    && let Some(row) = row_widget(button)
                {
                    // Rebuilt columns leave the previous cell's gesture behind.
                    let stale: Vec<gtk4::EventController> = row
                        .observe_controllers()
                        .iter::<glib::Object>()
                        .flatten()
                        .filter_map(|object| object.downcast().ok())
                        .filter(|controller: &gtk4::EventController| {
                            controller.name().as_deref() == Some(ROW_MENU_GESTURE)
                        })
                        .collect();
                    for controller in &stale {
                        row.remove_controller(controller);
                    }
                    row.add_controller(gesture.clone());
                }
            });
            // Connected once per cell; the bound row is read at click time, so
            // recycled cells always act on the row they currently show.
            let this = Rc::clone(&this);
            let weak_item = item.downgrade();
            button.connect_clicked(move |button| {
                // Flip at once; the snapshot's rebind confirms it.
                if let Some(row) = bound_row(&weak_item)
                    && this.toggle_protect(&row)
                {
                    show_star(button, !row.all_protected);
                }
            });
            item.set_child(Some(&button));
        });
        factory.connect_bind(|_, item| {
            let item = item.downcast_ref::<gtk4::ListItem>().unwrap();
            let button = item.child().and_downcast::<gtk4::Button>().unwrap();
            show_star(&button, row_of(&item.item().unwrap()).all_protected);
        });
        let column = gtk4::ColumnViewColumn::new(Some("★"), Some(factory));
        column.set_fixed_width(40);
        column
    }

    fn details_column() -> gtk4::ColumnViewColumn {
        let factory = gtk4::SignalListItemFactory::new();
        factory.connect_setup(|_, item| {
            let item = item.downcast_ref::<gtk4::ListItem>().unwrap();
            let title = gtk4::Label::new(None);
            title.set_xalign(0.0);
            title.set_ellipsize(gtk4::pango::EllipsizeMode::End);
            let tag = gtk4::Label::new(None);
            tag.set_xalign(0.0);
            tag.add_css_class("dim-label");
            tag.add_css_class("caption");
            tag.set_ellipsize(gtk4::pango::EllipsizeMode::End);
            let text = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
            text.set_hexpand(true);
            text.set_valign(gtk4::Align::Center);
            text.append(&title);
            text.append(&tag);
            item.set_child(Some(&text));
        });
        factory.connect_bind(|_, item| {
            let item = item.downcast_ref::<gtk4::ListItem>().unwrap();
            let text = item.child().and_downcast::<gtk4::Box>().unwrap();
            let title = text.first_child().and_downcast::<gtk4::Label>().unwrap();
            let tag = title.next_sibling().and_downcast::<gtk4::Label>().unwrap();
            let row = row_of(&item.item().unwrap());
            title.set_text(&row.details);
            // The title carries no other classes, so this swaps the class color.
            title.set_css_classes(row.class_css.as_slice());
            match &row.tag {
                Some(value) => {
                    tag.set_text(value);
                    tag.set_visible(true);
                }
                None => tag.set_visible(false),
            }
        });
        let column = gtk4::ColumnViewColumn::new(Some("Details"), Some(factory));
        column.set_expand(true);
        column.set_resizable(true);
        column.set_sorter(Some(&sort_by(|r| r.details.clone())));
        column
    }

    fn install_row_actions(self: &Rc<Self>, widget: &gtk4::Box) {
        let group = gio::SimpleActionGroup::new();
        let add = |name: &str, run: fn(&Rc<Self>, Rc<RowModel>)| {
            let action = gio::SimpleAction::new(name, None);
            let weak = Rc::downgrade(self);
            action.connect_activate(move |_, _| {
                if let Some(this) = weak.upgrade()
                    && let Some(row) = this.menu_row()
                {
                    run(&this, row);
                }
            });
            group.add_action(&action);
        };
        add("protect", |this, row| {
            this.toggle_protect(&row);
        });
        add("tag", |this, row| this.edit_tag(&row));
        add("reveal", |this, row| this.reveal(&row));
        add("delete", |this, row| this.confirm_delete(vec![row]));
        widget.insert_action_group("row", Some(&group));
    }

    fn show_row_menu(&self, row: &RowModel, from: &gtk4::Widget, x: f64, y: f64) {
        let Some(point) = self.row_menu.parent().and_then(|parent| {
            from.compute_point(&parent, &gtk4::graphene::Point::new(x as f32, y as f32))
        }) else {
            return;
        };
        *self.state.menu_target.borrow_mut() = Some(row.id.clone());
        let actions = gio::Menu::new();
        actions.append(Some(protect_label(row.all_protected)), Some("row.protect"));
        actions.append(Some("Edit tag"), Some("row.tag"));
        actions.append(Some("Reveal in folder"), Some("row.reveal"));
        let destructive = gio::Menu::new();
        destructive.append(Some("Delete"), Some("row.delete"));
        let menu = gio::Menu::new();
        menu.append_section(None, &actions);
        menu.append_section(None, &destructive);
        self.row_menu.set_menu_model(Some(&menu));
        self.row_menu
            .set_pointing_to(Some(&gtk4::gdk::Rectangle::new(
                point.x() as i32,
                point.y() as i32,
                1,
                1,
            )));
        self.row_menu.popup();
    }

    /// The current row the context menu targets, if it still exists.
    fn menu_row(&self) -> Option<Rc<RowModel>> {
        let id = self.state.menu_target.borrow().clone()?;
        self.store
            .iter::<BoxedAnyObject>()
            .filter_map(Result::ok)
            .map(|item| row_of(item.upcast_ref()))
            .find(|row| row.id == id)
    }
}

impl State {
    fn available_narrowed_with(&self, query: &str) -> Vec<Chip> {
        filters::narrow(
            &self.available.borrow(),
            query,
            &self.selected_chips.borrow(),
            MAX_VISIBLE_SUGGESTIONS,
        )
    }
}

// --- free helpers -----------------------------------------------------------

/// Correlation puts every entry in exactly one row, so the ids are disjoint.
fn viewpoint_ids(rows: &[Rc<RowModel>]) -> Vec<RecordingId> {
    rows.iter()
        .flat_map(|row| &row.correlated_ids)
        .cloned()
        .collect()
}

/// GTK's widget for the table row a cell sits in.
fn row_widget(cell: &impl IsA<gtk4::Widget>) -> Option<gtk4::Widget> {
    std::iter::successors(cell.parent(), |widget| widget.parent())
        .find(|widget| widget.css_name() == "row")
}

/// The library's size against its limit, for the footer.
fn storage_text(snapshot: &AppSnapshot) -> String {
    let used = super::settings::gib(snapshot.storage_used_bytes);
    match snapshot.config.storage.limit {
        StorageLimit::Unlimited => format!("Library {used} GiB"),
        StorageLimit::Gib(limit) if snapshot.protected_over_limit => {
            format!("Library {used} of {limit} GiB, protected recordings exceed the limit")
        }
        StorageLimit::Gib(limit) => format!("Library {used} of {limit} GiB"),
    }
}

/// The row a factory cell is bound to right now, if any.
fn bound_row(item: &glib::WeakRef<gtk4::ListItem>) -> Option<Rc<RowModel>> {
    item.upgrade()
        .and_then(|item| item.item())
        .map(|item| row_of(&item))
}

/// A filled star means every correlated viewpoint is protected, matching
/// `toggle_protect`'s value; the tooltip names the action a click takes.
fn show_star(button: &gtk4::Button, all_protected: bool) {
    button.set_icon_name(if all_protected {
        "starred-symbolic"
    } else {
        "non-starred-symbolic"
    });
    let label = protect_label(all_protected);
    button.set_tooltip_text(Some(label));
    button.update_property(&[gtk4::accessible::Property::Label(label)]);
}

fn protect_label(all_protected: bool) -> &'static str {
    if all_protected {
        "Unprotect"
    } else {
        "Protect"
    }
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

fn level_label(row: &RowModel) -> String {
    if row.level > 0 {
        format!("+{}", row.level)
    } else {
        String::new()
    }
}

fn day_start_ms(date: &glib::DateTime) -> i64 {
    glib::DateTime::new(
        &glib::TimeZone::local(),
        date.year(),
        date.month(),
        date.day_of_month(),
        0,
        0,
        0.0,
    )
    .map(|start| start.to_unix() * 1000)
    .unwrap_or(0)
}

fn sort_by<K: Ord + 'static>(key: impl Fn(&RowModel) -> K + 'static) -> gtk4::CustomSorter {
    gtk4::CustomSorter::new(move |a, b| {
        let a = row_of(a);
        let b = row_of(b);
        gtk4::Ordering::from(key(&a).cmp(&key(&b)))
    })
}

/// A resizable column of start-aligned, ellipsized label cells; `bind` fills
/// a cell from the row it currently shows.
fn label_column(
    title: &str,
    bind: impl Fn(&gtk4::Label, &RowModel) + 'static,
) -> gtk4::ColumnViewColumn {
    let factory = gtk4::SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
        let label = gtk4::Label::new(None);
        label.set_xalign(0.0);
        label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        item.downcast_ref::<gtk4::ListItem>()
            .unwrap()
            .set_child(Some(&label));
    });
    factory.connect_bind(move |_, item| {
        let item = item.downcast_ref::<gtk4::ListItem>().unwrap();
        let label = item.child().and_downcast::<gtk4::Label>().unwrap();
        bind(&label, &row_of(&item.item().unwrap()));
    });
    let column = gtk4::ColumnViewColumn::new(Some(title), Some(factory));
    column.set_resizable(true);
    column
}

fn text_column(
    title: &str,
    expand: bool,
    getter: impl Fn(&RowModel) -> String + 'static,
    sorter: gtk4::CustomSorter,
) -> gtk4::ColumnViewColumn {
    let column = label_column(title, move |label, row| label.set_text(&getter(row)));
    column.set_expand(expand);
    column.set_sorter(Some(&sorter));
    column
}

const RESULT_CLASSES: [&str; 4] = [
    "wr-result-win",
    "wr-result-loss",
    "wr-result-abandoned",
    "wr-result-depleted",
];

/// The Result column: a text cell plus a win/loss outcome color (the label
/// conveys the meaning; color is reinforcement only).
fn result_column() -> gtk4::ColumnViewColumn {
    let column = label_column("Result", |label, row| {
        label.set_text(&row.result);
        for class in RESULT_CLASSES {
            label.remove_css_class(class);
        }
        if let Some(class) = row.result_css {
            label.add_css_class(class);
        }
    });
    column.set_sorter(Some(&sort_by(|r| r.outcome_order)));
    column
}

fn chip_of(item: &glib::Object) -> Chip {
    item.downcast_ref::<BoxedAnyObject>()
        .expect("suggestions are BoxedAnyObject")
        .borrow::<Chip>()
        .clone()
}

fn suggestion_factory() -> gtk4::SignalListItemFactory {
    let factory = gtk4::SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
        let icon = gtk4::Image::new();
        let label = gtk4::Label::new(None);
        label.set_xalign(0.0);
        label.set_hexpand(true);
        let content = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        content.set_margin_top(4);
        content.set_margin_bottom(4);
        content.set_margin_start(8);
        content.set_margin_end(8);
        content.append(&icon);
        content.append(&label);
        item.downcast_ref::<gtk4::ListItem>()
            .expect("factory item")
            .set_child(Some(&content));
    });
    factory.connect_bind(|_, item| {
        let item = item.downcast_ref::<gtk4::ListItem>().expect("factory item");
        let content = item.child().and_downcast::<gtk4::Box>().unwrap();
        let icon = content.first_child().and_downcast::<gtk4::Image>().unwrap();
        let label = icon.next_sibling().and_downcast::<gtk4::Label>().unwrap();
        let chip = chip_of(&item.item().unwrap());
        icon.set_icon_name(Some(chip.icon_name()));
        label.set_text(&chip.label);
    });
    factory
}

fn chip_pill(chip: &Chip) -> gtk4::Button {
    let icon = gtk4::Image::from_icon_name(chip.icon_name());
    let label = gtk4::Label::new(Some(&chip.label));
    let close = gtk4::Image::from_icon_name("window-close-symbolic");
    let content = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
    content.append(&icon);
    content.append(&label);
    content.append(&close);
    let button = gtk4::Button::new();
    button.set_child(Some(&content));
    button.add_css_class("wr-chip");
    button.add_css_class(chip.css_class());
    button.set_tooltip_text(Some(&format!("Remove {}", chip.label)));
    button
}

struct DateControl {
    button: gtk4::MenuButton,
    label: gtk4::Label,
    from_calendar: gtk4::Calendar,
    to_calendar: gtk4::Calendar,
    apply: gtk4::Button,
    clear: gtk4::Button,
}

fn build_date_control() -> DateControl {
    let from_calendar = gtk4::Calendar::new();
    let to_calendar = gtk4::Calendar::new();
    let from_box = labelled_calendar("From", &from_calendar);
    let to_box = labelled_calendar("To", &to_calendar);
    let calendars = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
    calendars.append(&from_box);
    calendars.append(&to_box);

    // The range is opt-in: a calendar always has a selected day, so the filter
    // only applies when the user commits both endpoints with Apply. Clear
    // removes the range without touching the chip selection.
    let apply = gtk4::Button::with_label("Apply");
    apply.add_css_class("suggested-action");
    let clear = gtk4::Button::with_label("Clear");
    clear.add_css_class("flat");
    let actions = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    actions.set_halign(gtk4::Align::End);
    actions.append(&clear);
    actions.append(&apply);

    let content = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
    content.append(&calendars);
    content.append(&actions);
    let popover = gtk4::Popover::new();
    popover.set_child(Some(&content));

    let label = gtk4::Label::new(Some("Date range"));
    let icon = gtk4::Image::from_icon_name("x-office-calendar-symbolic");
    let button_content = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    button_content.append(&icon);
    button_content.append(&label);
    let button = gtk4::MenuButton::new();
    button.set_child(Some(&button_content));
    button.set_popover(Some(&popover));
    button.set_tooltip_text(Some("Filter by date range"));

    DateControl {
        button,
        label,
        from_calendar,
        to_calendar,
        apply,
        clear,
    }
}

fn labelled_calendar(title: &str, calendar: &gtk4::Calendar) -> gtk4::Box {
    let heading = gtk4::Label::new(Some(title));
    heading.add_css_class("heading");
    heading.set_xalign(0.0);
    let container = gtk4::Box::new(gtk4::Orientation::Vertical, 4);
    container.append(&heading);
    container.append(calendar);
    container
}
