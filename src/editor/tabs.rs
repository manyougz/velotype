//! Editor tabs: several documents sharing one window.
//!
//! The [`Editor`] always holds the live state of the active tab. Inactive tabs
//! are kept as [`Tab`] snapshots and loaded back into the editor when selected.
//! When a [`SessionStore`] is installed, every tab is also persisted so that
//! unsaved documents survive closing the application.

use std::path::{Path, PathBuf};
use std::time::Duration;

use gpui::*;
use uuid::Uuid;

use super::{Editor, HistoryEntry, UndoSelectionSnapshot, ViewMode};
use crate::components::BlockRecord;
use crate::i18n::{I18nManager, I18nStrings};
use crate::session::{SessionStore, TabSession, WindowSession};
use crate::theme::Theme;

/// Height of the tab bar, in pixels.
pub(super) const TAB_BAR_HEIGHT: f32 = 34.0;
/// Upper width bound for one tab, in pixels.
const TAB_MAX_WIDTH: f32 = 220.0;
/// Delay that groups consecutive edits into one session write.
const SESSION_SAVE_DELAY: Duration = Duration::from_millis(400);

/// State of one document while it is not loaded into the editor.
#[derive(Clone, Default)]
pub(super) struct Tab {
    /// Identity that stays stable while tabs are added and removed.
    pub(super) id: u64,
    pub(super) file_path: Option<PathBuf>,
    pub(super) markdown: String,
    pub(super) dirty: bool,
    source_mode: bool,
    image_assets_dir: Option<PathBuf>,
    undo_history: Vec<HistoryEntry>,
    redo_history: Vec<HistoryEntry>,
    selection: Option<UndoSelectionSnapshot>,
    scroll_offset: Point<Pixels>,
}

impl Tab {
    /// Whether this is an empty untitled document that can be reused.
    fn is_blank(&self) -> bool {
        self.file_path.is_none() && !self.dirty && self.markdown.is_empty()
    }
}

/// What the unsaved-changes dialog closes once it is resolved.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum CloseTarget {
    #[default]
    Window,
    Tab,
}

/// Tabs owned by one editor window.
pub(super) struct TabStrip {
    /// Identifies this window inside the session file.
    pub(super) window_key: Uuid,
    /// Tabs in display order. The active slot only provides a stable `id`;
    /// its document state lives in the editor.
    pub(super) tabs: Vec<Tab>,
    pub(super) active: usize,
    next_id: u64,
    scroll_handle: ScrollHandle,
    /// Pending delayed session write.
    session_save_task: Option<Task<()>>,
}

impl Default for TabStrip {
    fn default() -> Self {
        Self {
            window_key: Uuid::new_v4(),
            tabs: vec![Tab::default()],
            active: 0,
            next_id: 1,
            scroll_handle: ScrollHandle::new(),
            session_save_task: None,
        }
    }
}

impl TabStrip {
    fn allocate_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }
}

impl Editor {
    pub(super) fn active_tab_id(&self) -> u64 {
        self.tab_strip.tabs[self.tab_strip.active].id
    }

    /// Captures the live document as a tab snapshot.
    fn snapshot_active_tab(&mut self, cx: &mut Context<Self>) -> Tab {
        Tab {
            id: self.active_tab_id(),
            file_path: self.file_path.clone(),
            markdown: self.serialized_document_text(cx),
            dirty: self.document_dirty,
            source_mode: self.view_mode == ViewMode::Source,
            image_assets_dir: self.unsaved_image_assets_dir.clone(),
            undo_history: self.undo_history.clone(),
            redo_history: self.redo_history.clone(),
            selection: Some(self.capture_source_selection_snapshot(cx)),
            scroll_offset: self.scroll_handle.offset(),
        }
    }

    /// Stores the live document in its slot before switching away from it.
    fn stash_active_tab(&mut self, cx: &mut Context<Self>) {
        self.end_block_pointer_selection_sessions(cx);
        let snapshot = self.snapshot_active_tab(cx);
        let active = self.tab_strip.active;
        self.tab_strip.tabs[active] = snapshot;
    }

    /// Replaces the editor contents with the snapshot in the active slot.
    fn load_active_tab(&mut self, cx: &mut Context<Self>) {
        let tab = self.tab_strip.tabs[self.tab_strip.active].clone();
        self.replace_document_from_markdown(tab.markdown.clone(), tab.file_path, cx);

        if tab.source_mode {
            // Built directly from the stored text so literal source is preserved.
            let block = Self::new_block(cx, BlockRecord::paragraph(tab.markdown));
            block.update(cx, |block, _cx| block.set_source_document_mode());
            self.document.replace_roots(vec![block], cx);
            self.view_mode = ViewMode::Source;
            self.table_cells.clear();
            self.pending_focus = self.first_focusable_entity_id(cx);
            self.active_entity_id = self.pending_focus;
        }

        self.document_dirty = tab.dirty;
        self.unsaved_image_assets_dir = tab.image_assets_dir;
        self.undo_history = tab.undo_history;
        self.redo_history = tab.redo_history;
        if let Some(selection) = tab.selection {
            self.apply_selection_snapshot_in_current_mode(&selection, cx);
        }
        self.scroll_handle.set_offset(tab.scroll_offset);
        self.refresh_stable_document_snapshot(cx);
        self.tab_strip
            .scroll_handle
            .scroll_to_item(self.tab_strip.active);
        self.schedule_session_save(cx);
        cx.notify();
    }

    /// Switching is deferred while a dialog or an image upload still refers to
    /// the current document.
    fn can_leave_active_tab(&self) -> bool {
        !self.show_unsaved_changes_dialog && self.pending_picgo_uploads.is_empty()
    }

    pub(super) fn activate_tab(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if index >= self.tab_strip.tabs.len()
            || index == self.tab_strip.active
            || !self.can_leave_active_tab()
        {
            return;
        }
        self.stash_active_tab(cx);
        self.tab_strip.active = index;
        self.load_active_tab(cx);
        window.set_window_edited(self.document_dirty);
    }

    /// Selects the tab `step` positions away, wrapping at both ends.
    fn cycle_tab(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.tab_strip.tabs.len() as isize;
        let index = (self.tab_strip.active as isize + step).rem_euclid(count) as usize;
        self.activate_tab(index, window, cx);
    }

    /// Appends a tab holding the given document and selects it.
    fn push_tab(
        &mut self,
        markdown: String,
        file_path: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.stash_active_tab(cx);
        let id = self.tab_strip.allocate_id();
        self.tab_strip.tabs.push(Tab {
            id,
            file_path,
            markdown,
            ..Tab::default()
        });
        self.tab_strip.active = self.tab_strip.tabs.len() - 1;
        self.load_active_tab(cx);
        window.set_window_edited(false);
    }

    pub(crate) fn open_new_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.can_leave_active_tab() {
            self.close_menu_bar(cx);
            self.push_tab(String::new(), None, window, cx);
        }
    }

    /// Index of the tab already showing `path`.
    fn tab_index_for_path(&self, path: &Path) -> Option<usize> {
        (0..self.tab_strip.tabs.len()).find(|&index| {
            let tab_path = if index == self.tab_strip.active {
                self.file_path.as_deref()
            } else {
                self.tab_strip.tabs[index].file_path.as_deref()
            };
            tab_path == Some(path)
        })
    }

    /// Reads a file into a tab and records it as recent.
    pub(crate) fn open_path_in_tab(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let markdown = if self.tab_index_for_path(&path).is_some() {
            String::new()
        } else {
            match std::fs::read_to_string(&path) {
                Ok(markdown) => markdown,
                Err(err) => {
                    let detail = format!("failed to read '{}': {err}", path.display());
                    self.show_drop_open_failed_prompt(detail, window, cx);
                    return;
                }
            }
        };
        self.open_markdown_in_tab(markdown, path.clone(), window, cx);
        crate::app_menu::record_recent_file_from_editor(&path, cx);
    }

    /// Selects the tab already showing `path`, or loads `markdown` into the
    /// active tab when it is blank and into a new one otherwise.
    ///
    /// Returns `false` when the active tab cannot be left right now.
    pub(crate) fn open_markdown_in_tab(
        &mut self,
        markdown: String,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.close_menu_bar(cx);
        self.hide_info_dialog(cx);
        self.dismiss_contextual_overlays(cx);
        if !self.can_leave_active_tab() {
            return false;
        }

        if let Some(index) = self.tab_index_for_path(&path) {
            self.activate_tab(index, window, cx);
        } else if self.snapshot_active_tab(cx).is_blank() {
            self.replace_document_from_markdown(markdown, Some(path), cx);
            window.set_window_edited(false);
            self.schedule_session_save(cx);
        } else {
            self.push_tab(markdown, Some(path), window, cx);
        }
        true
    }

    /// Closes a tab, asking first when it holds unsaved changes.
    pub(super) fn request_close_tab(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.activate_tab(index, window, cx);
        if index != self.tab_strip.active || !self.can_leave_active_tab() {
            return;
        }
        self.close_menu_bar(cx);
        self.hide_info_dialog(cx);
        if self.document_dirty {
            self.show_unsaved_changes_for(CloseTarget::Tab, window, cx);
        } else {
            self.remove_active_tab(window, cx);
        }
    }

    /// Discards the active tab. The last tab is replaced by a blank one.
    pub(super) fn remove_active_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.tab_strip.tabs.remove(self.tab_strip.active);
        if self.tab_strip.tabs.is_empty() {
            let id = self.tab_strip.allocate_id();
            self.tab_strip.tabs.push(Tab {
                id,
                ..Tab::default()
            });
        }
        self.tab_strip.active = self.tab_strip.active.min(self.tab_strip.tabs.len() - 1);
        self.load_active_tab(cx);
        window.set_window_edited(self.document_dirty);
    }

    /// Selects an inactive tab with unsaved changes, if there is one.
    pub(super) fn activate_inactive_dirty_tab(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(index) = (0..self.tab_strip.tabs.len())
            .find(|&index| index != self.tab_strip.active && self.tab_strip.tabs[index].dirty)
        else {
            return false;
        };
        self.stash_active_tab(cx);
        self.tab_strip.active = index;
        self.load_active_tab(cx);
        window.set_window_edited(true);
        true
    }

    pub(super) fn has_inactive_dirty_tab(&self) -> bool {
        self.tab_strip
            .tabs
            .iter()
            .enumerate()
            .any(|(index, tab)| index != self.tab_strip.active && tab.dirty)
    }

    pub(super) fn has_unsaved_tabs(&self) -> bool {
        self.document_dirty || self.has_inactive_dirty_tab()
    }

    /// Records a save that finished after the user may have switched tabs.
    pub(super) fn apply_successful_save_to_tab(
        &mut self,
        tab_id: u64,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) {
        if tab_id == self.active_tab_id() {
            self.apply_successful_save(path, cx);
        } else if let Some(tab) = self.tab_strip.tabs.iter_mut().find(|tab| tab.id == tab_id) {
            tab.file_path = Some(path);
            tab.dirty = false;
            self.schedule_session_save(cx);
            cx.notify();
        }
    }

    /// Builds the persisted form of this window's tabs.
    fn window_session(&mut self, cx: &mut Context<Self>) -> WindowSession {
        let active = self.snapshot_active_tab(cx);
        let tabs = self
            .tab_strip
            .tabs
            .iter()
            .enumerate()
            .map(|(index, tab)| {
                let tab = if index == self.tab_strip.active {
                    &active
                } else {
                    tab
                };
                TabSession {
                    path: tab.file_path.clone(),
                    content: (tab.dirty || tab.file_path.is_none()).then(|| tab.markdown.clone()),
                    dirty: tab.dirty,
                    source_mode: tab.source_mode,
                    image_assets_dir: tab.image_assets_dir.clone(),
                }
            })
            .collect();
        WindowSession {
            tabs,
            active: self.tab_strip.active,
        }
    }

    /// Restores the tabs of a previous launch into a freshly created editor.
    ///
    /// Clean files are re-read from disk and skipped if they no longer exist.
    pub(crate) fn restore_window_session(
        &mut self,
        window_key: Uuid,
        session: WindowSession,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut tabs = Vec::new();
        let mut active = 0;
        for (index, saved) in session.tabs.into_iter().enumerate() {
            let markdown = match (saved.content, saved.path.as_deref()) {
                (Some(content), _) => content,
                (None, Some(path)) => match std::fs::read_to_string(path) {
                    Ok(markdown) => markdown.replace("\r\n", "\n").replace('\r', "\n"),
                    Err(err) => {
                        eprintln!("failed to restore '{}': {err}", path.display());
                        continue;
                    }
                },
                (None, None) => String::new(),
            };
            if index <= session.active {
                active = tabs.len();
            }
            tabs.push(Tab {
                id: self.tab_strip.allocate_id(),
                file_path: saved.path,
                markdown,
                dirty: saved.dirty,
                source_mode: saved.source_mode,
                image_assets_dir: saved.image_assets_dir,
                ..Tab::default()
            });
        }

        self.tab_strip.window_key = window_key;
        if !tabs.is_empty() {
            self.tab_strip.tabs = tabs;
            self.tab_strip.active = active;
            self.load_active_tab(cx);
            window.set_window_edited(self.document_dirty);
        }
    }

    /// Queues a session write after the current burst of edits.
    pub(crate) fn schedule_session_save(&mut self, cx: &mut Context<Self>) {
        if !cx.has_global::<SessionStore>() || self.tab_strip.session_save_task.is_some() {
            return;
        }
        self.tab_strip.session_save_task =
            Some(cx.spawn(async move |this: WeakEntity<Self>, cx| {
                cx.background_executor().timer(SESSION_SAVE_DELAY).await;
                let _ = this.update(cx, |editor, cx| {
                    editor.tab_strip.session_save_task = None;
                    editor.flush_session(cx);
                });
            }));
    }

    /// Writes this window's tabs now.
    ///
    /// Returns `false` when there is no session or writing failed, in which case
    /// unsaved documents are not safe to discard.
    pub(crate) fn flush_session(&mut self, cx: &mut Context<Self>) -> bool {
        if !cx.has_global::<SessionStore>() {
            return false;
        }
        let key = self.tab_strip.window_key;
        let session = self.window_session(cx);
        match cx.global_mut::<SessionStore>().update_window(key, session) {
            Ok(()) => true,
            Err(err) => {
                eprintln!("failed to save the session: {err}");
                false
            }
        }
    }

    /// Forgets a window the user closed while others remain open.
    ///
    /// The last window, and windows with unsaved tabs, are kept so that they are
    /// restored on the next launch.
    pub(super) fn close_window_session(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !cx.has_global::<SessionStore>() || self.has_unsaved_tabs() {
            return;
        }
        let current = window.window_handle().window_id();
        let has_other_editor = cx
            .windows()
            .into_iter()
            .any(|other| other.window_id() != current && other.downcast::<Editor>().is_some());
        if has_other_editor {
            self.tab_strip.session_save_task = None;
            let key = self.tab_strip.window_key;
            if let Err(err) = cx.global_mut::<SessionStore>().remove_window(key) {
                eprintln!("failed to save the session: {err}");
            }
        }
    }

    pub(crate) fn on_new_tab(
        &mut self,
        _: &crate::components::NewTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_new_tab(window, cx);
    }

    pub(crate) fn on_close_tab(
        &mut self,
        _: &crate::components::CloseTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.request_close_tab(self.tab_strip.active, window, cx);
    }

    pub(crate) fn on_next_tab(
        &mut self,
        _: &crate::components::NextTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cycle_tab(1, window, cx);
    }

    pub(crate) fn on_previous_tab(
        &mut self,
        _: &crate::components::PreviousTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cycle_tab(-1, window, cx);
    }

    /// File name shown on a tab.
    fn tab_label(path: Option<&Path>, strings: &I18nStrings) -> String {
        path.and_then(Path::file_name)
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| strings.tab_untitled.clone())
    }

    /// Renders the row of tabs followed by the new-tab button.
    pub(super) fn render_tab_bar(&self, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let strings = cx.global::<I18nManager>().strings_arc();
        let c = &theme.colors;
        let d = &theme.dimensions;
        let t = &theme.typography;

        let button = |id: ElementId, label: &'static str| {
            div()
                .id(id)
                .size(px(20.0))
                .flex()
                .flex_shrink_0()
                .items_center()
                .justify_center()
                .rounded(px(4.0))
                .cursor_pointer()
                .text_color(c.dialog_muted)
                .hover(|this| this.bg(c.dialog_secondary_button_hover))
                .child(label)
        };

        let mut tabs = Vec::with_capacity(self.tab_strip.tabs.len());
        for (index, tab) in self.tab_strip.tabs.iter().enumerate() {
            let is_active = index == self.tab_strip.active;
            let (path, dirty) = if is_active {
                (self.file_path.as_deref(), self.document_dirty)
            } else {
                (tab.file_path.as_deref(), tab.dirty)
            };
            let id = tab.id as usize;

            tabs.push(
                div()
                    .id(("editor-tab", id))
                    .h_full()
                    .max_w(px(TAB_MAX_WIDTH))
                    .pl(px(12.0))
                    .pr(px(6.0))
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(6.0))
                    .border_r(px(d.dialog_border_width))
                    .border_color(c.dialog_border)
                    .cursor_pointer()
                    .text_size(px(d.menu_text_size))
                    .text_color(if is_active {
                        c.text_default
                    } else {
                        c.dialog_muted
                    })
                    .bg(if is_active {
                        c.editor_background
                    } else {
                        c.dialog_surface
                    })
                    .font_weight(if is_active {
                        t.dialog_button_weight.to_font_weight()
                    } else {
                        t.dialog_body_weight.to_font_weight()
                    })
                    .on_click(cx.listener(move |editor, _: &ClickEvent, window, cx| {
                        editor.activate_tab(index, window, cx);
                    }))
                    .on_mouse_up(
                        MouseButton::Middle,
                        cx.listener(move |editor, _: &MouseUpEvent, window, cx| {
                            editor.request_close_tab(index, window, cx);
                        }),
                    )
                    .children(dirty.then(|| div().flex_shrink_0().child("\u{25cf}")))
                    .child(
                        div()
                            .min_w(px(0.0))
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(Self::tab_label(path, &strings)),
                    )
                    .child(
                        button(("editor-tab-close", id).into(), "\u{00d7}").on_click(cx.listener(
                            move |editor, _: &ClickEvent, window, cx| {
                                cx.stop_propagation();
                                editor.request_close_tab(index, window, cx);
                            },
                        )),
                    ),
            );
        }

        div()
            .id("editor-tab-bar")
            .w_full()
            .h(px(TAB_BAR_HEIGHT))
            .flex()
            .flex_shrink_0()
            .items_center()
            .bg(c.dialog_surface)
            .border_b(px(d.dialog_border_width))
            .border_color(c.dialog_border)
            .children((!cfg!(target_os = "macos")).then(|| {
                button("editor-toggle-menu-bar".into(), "\u{2630}")
                    .mx(px(6.0))
                    .on_click(cx.listener(|editor, _: &ClickEvent, _window, cx| {
                        editor.toggle_menu_bar(cx);
                    }))
            }))
            .child(
                div()
                    .id("editor-tab-list")
                    .h_full()
                    .min_w(px(0.0))
                    .flex()
                    .overflow_x_scroll()
                    .track_scroll(&self.tab_strip.scroll_handle)
                    .children(tabs),
            )
            .child(
                button("editor-new-tab".into(), "+")
                    .mx(px(6.0))
                    .on_click(cx.listener(|editor, _: &ClickEvent, window, cx| {
                        editor.open_new_tab(window, cx);
                    })),
            )
    }
}
