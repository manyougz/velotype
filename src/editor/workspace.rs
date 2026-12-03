//! Lightweight workspace panel state, file-tree scanning, and outline parsing.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use futures::{StreamExt, channel::mpsc};
use gpui::*;
use notify::{RecursiveMode, Watcher as _};

use super::{BlockKind, Editor};
use crate::i18n::I18nStrings;
use crate::theme::Theme;

/// Asset path for directory nodes.
const FOLDER_ICON: &str = "icon/workspace/folder.svg";
/// Asset path for Markdown file nodes.
const MARKDOWN_ICON: &str = "icon/workspace/markdown.svg";
/// Fraction of viewport width requested by the workspace panel.
const WORKSPACE_PANEL_TARGET_RATIO: f32 = 0.15;
/// Lower width bound for the workspace panel, in pixels.
const WORKSPACE_PANEL_MIN_WIDTH: f32 = 240.0;
/// Upper width bound for the workspace panel, in pixels.
const WORKSPACE_PANEL_MAX_WIDTH: f32 = 360.0;
/// Height of each visible tree row, in pixels.
const WORKSPACE_NODE_HEIGHT: f32 = 28.0;
/// Additional left inset per tree depth, in pixels.
const WORKSPACE_NODE_INDENT: f32 = 18.0;
/// Non-hidden directory names never descended into.
const IGNORED_DIRECTORY_NAMES: [&str; 1] = ["node_modules"];
/// Maximum entries listed per directory before truncation.
const MAX_DIRECTORY_ENTRIES: usize = 2000;
/// Language-neutral label for truncated directory listings.
const TRUNCATED_PLACEHOLDER_LABEL: &str = "…";

/// The active workspace panel view.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum WorkspaceTab {
    /// Directory and Markdown file tree.
    #[default]
    Files,
    /// Headings parsed from the current document.
    Outline,
}

/// Navigation target represented by a workspace tree node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum WorkspaceTreeKind {
    /// A directory that may contain further visible nodes.
    Directory(PathBuf),
    /// An openable Markdown file.
    MarkdownFile(PathBuf),
    /// A heading at a zero-based source line and ATX level.
    Heading { line: usize, level: u8 },
}

/// A file-tree or outline entry with stable identity and nested children.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct WorkspaceTreeNode {
    /// Stable path- or source-line-based node identifier.
    id: String,
    /// Text shown for the node.
    label: String,
    /// Navigation action and underlying target.
    kind: WorkspaceTreeKind,
    /// Descendants displayed when the node is expanded.
    children: Vec<WorkspaceTreeNode>,
    /// Whether this directory's children still need a background scan.
    unscanned: bool,
    /// Directory listing failure shown beneath the node.
    scan_error: Option<String>,
}

/// Selected file path or outline node identifier.
#[derive(Clone, Debug, PartialEq, Eq)]
enum WorkspaceSelection {
    /// Selected file in the Files tab.
    File(PathBuf),
    /// Selected node ID in the Outline tab.
    Outline(String),
}

/// Cached workspace trees and interaction state for one editor window.
#[derive(Default)]
pub(super) struct WorkspaceState {
    /// Whether the drawer is visible.
    pub(super) is_open: bool,
    /// Currently displayed workspace tab.
    active_tab: WorkspaceTab,
    /// Parent directory of the current document, when it has a path.
    root: Option<PathBuf>,
    /// Last scanned file tree.
    file_tree: Option<WorkspaceTreeNode>,
    /// File scan failure shown in the panel.
    file_error: Option<String>,
    /// Headings parsed from the current source.
    outline_tree: Vec<WorkspaceTreeNode>,
    /// Source text corresponding to `outline_tree`.
    outline_source: Option<String>,
    /// IDs of expanded directory and heading nodes.
    expanded: HashSet<String>,
    /// Current file or heading selection.
    selected: Option<WorkspaceSelection>,
    /// Latest pending scan request ID per directory.
    pending_scans: HashMap<PathBuf, u64>,
    /// Active filesystem watcher for the workspace root.
    watcher: Option<notify::RecommendedWatcher>,
}

impl Editor {
    /// Toggles the workspace drawer and refreshes its models when opening.
    pub(crate) fn toggle_workspace_drawer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.workspace.is_open {
            self.workspace.is_open = false;
        } else {
            self.close_menu_bar(cx);
            self.dismiss_contextual_overlays(cx);
            self.workspace.is_open = true;
            self.sync_workspace_models(cx);
            window.activate_window();
        }
        cx.notify();
    }

    /// Handles the workspace toggle application action.
    pub(crate) fn on_toggle_workspace_action(
        &mut self,
        _: &crate::components::ToggleWorkspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_workspace_drawer(window, cx);
    }

    /// Zooms into the Mermaid preview under the pointer.
    pub(crate) fn on_mermaid_zoom_in_action(
        &mut self,
        _: &crate::components::MermaidZoomIn,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.zoom_hovered_mermaid(crate::components::MERMAID_KEYBOARD_ZOOM_STEP, cx);
    }

    /// Zooms out of the Mermaid preview under the pointer.
    pub(crate) fn on_mermaid_zoom_out_action(
        &mut self,
        _: &crate::components::MermaidZoomOut,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.zoom_hovered_mermaid(1.0 / crate::components::MERMAID_KEYBOARD_ZOOM_STEP, cx);
    }

    /// Applies a keyboard zoom step to the hovered Mermaid preview, letting the
    /// keystroke propagate when no preview is under the pointer.
    fn zoom_hovered_mermaid(&mut self, factor: f32, cx: &mut Context<Self>) {
        let hovered = self.document.visible_blocks().iter().find(|visible| {
            let block = visible.entity.read(cx);
            block.kind() == BlockKind::MermaidBlock && block.mermaid_hovered
        });
        match hovered.map(|visible| visible.entity.clone()) {
            Some(block) => block.update(cx, |block, cx| block.zoom_mermaid_preview(factor, cx)),
            None => cx.propagate(),
        }
    }

    /// Invalidates workspace caches after the current document path changes.
    pub(super) fn sync_workspace_after_document_path_change(&mut self, cx: &mut Context<Self>) {
        self.workspace.outline_source = None;
        if self.workspace.is_open {
            self.sync_workspace_models(cx);
        }
    }

    /// Refreshes both file and outline views from current editor state.
    fn sync_workspace_models(&mut self, cx: &mut Context<Self>) {
        self.sync_workspace_file_tree(cx);
        self.sync_workspace_outline(cx);
    }

    /// Uses the current file's parent directory as the workspace root.
    fn workspace_root_for_current_file(&self) -> Option<PathBuf> {
        self.file_path.as_ref()?.parent().map(Path::to_path_buf)
    }

    /// Ensures a root node exists and starts its lazy background scan.
    fn sync_workspace_file_tree(&mut self, cx: &mut Context<Self>) {
        let next_root = self.workspace_root_for_current_file();
        if self.workspace.root == next_root && self.workspace.file_tree.is_some() {
            self.workspace.selected = self
                .file_path
                .as_ref()
                .map(|path| WorkspaceSelection::File(path.clone()));
            return;
        }

        self.workspace.root = next_root.clone();
        self.workspace.file_tree = None;
        self.workspace.file_error = None;
        self.workspace.pending_scans.clear();

        let Some(root) = next_root else {
            self.workspace.selected = None;
            return;
        };

        // Validate the root path
        if root.as_os_str().is_empty() {
            self.workspace.file_error = Some("Invalid workspace path: empty path".to_string());
            self.workspace.selected = None;
            return;
        }

        self.workspace.file_tree = Some(WorkspaceTreeNode {
            id: file_node_id(&root),
            label: file_label(&root),
            kind: WorkspaceTreeKind::Directory(root.clone()),
            children: Vec::new(),
            unscanned: true,
            scan_error: None,
        });
        self.workspace.expanded.insert(file_node_id(&root));
        self.workspace.selected = self
            .file_path
            .as_ref()
            .map(|path| WorkspaceSelection::File(path.clone()));
        self.watch_root(root.clone(), cx);
        self.request_dir_scan(root, cx);
    }

    /// Watches the workspace root recursively so external changes refresh the
    /// tree. The watcher stays alive while the editor exists; failures degrade
    /// to a tree that only refreshes on document changes.
    fn watch_root(&mut self, root: PathBuf, cx: &mut Context<Self>) {
        let (sender, receiver) = mpsc::unbounded();
        let watcher_result =
            notify::recommended_watcher(move |event: Result<notify::Event, notify::Error>| {
                let Ok(event) = event else { return };
                for dir in affected_directories(&event.paths) {
                    let _ = sender.unbounded_send(dir);
                }
            });
        let mut watcher = match watcher_result {
            Ok(watcher) => watcher,
            Err(err) => {
                eprintln!("workspace watch unavailable: {err}");
                return;
            }
        };
        if let Err(err) = watcher.watch(&root, RecursiveMode::Recursive) {
            eprintln!("workspace watch failed: {err}");
            return;
        }
        self.workspace.watcher = Some(watcher);

        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let mut receiver = receiver;
            while let Some(dir) = receiver.next().await {
                let _ = this.update(cx, |editor, cx| {
                    let node_id = file_node_id(&dir);
                    if find_workspace_node_mut(editor.workspace.file_tree.as_mut(), &node_id)
                        .is_some()
                    {
                        editor.request_dir_scan(dir, cx);
                    }
                });
            }
        })
        .detach();
    }

    /// Rebuilds the heading outline only when serialized source changed.
    fn sync_workspace_outline(&mut self, cx: &mut Context<Self>) {
        let source = self.serialized_document_text(cx);
        if self.workspace.outline_source.as_deref() == Some(source.as_str()) {
            return;
        }

        let outline = build_outline_tree(&source);
        prune_outline_state(&mut self.workspace, &outline);
        self.workspace.outline_tree = outline;
        self.workspace.outline_source = Some(source);
    }

    /// Selects a panel tab and refreshes its models.
    fn set_workspace_tab(&mut self, tab: WorkspaceTab, cx: &mut Context<Self>) {
        if self.workspace.active_tab != tab {
            self.workspace.active_tab = tab;
            self.sync_workspace_models(cx);
            cx.notify();
        }
    }

    /// Toggles expansion of a directory or heading node by ID.
    fn toggle_workspace_node(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.workspace.expanded.remove(id) {
            cx.notify();
            return;
        }
        self.workspace.expanded.insert(id.to_string());
        self.request_scan_if_unscanned(id, cx);
        cx.notify();
    }

    /// Starts a background scan for an unscanned directory node.
    fn request_scan_if_unscanned(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(node) = find_workspace_node_mut(self.workspace.file_tree.as_mut(), id) else {
            return;
        };
        if !node.unscanned {
            return;
        }
        let path = match &node.kind {
            WorkspaceTreeKind::Directory(path) => path.clone(),
            _ => return,
        };
        self.request_dir_scan(path, cx);
    }

    /// Lists one directory level on a background thread.
    fn request_dir_scan(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let request_id = {
            let request_id = self
                .workspace
                .pending_scans
                .entry(path.clone())
                .or_insert(0);
            *request_id += 1;
            *request_id
        };
        let scan_task = cx
            .background_executor()
            .spawn(async move { scan_dir_level(&path) });
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let scan = scan_task.await;
            let _ = this.update(cx, |editor, cx| {
                editor.apply_dir_scan(scan, request_id, cx);
            });
        })
        .detach();
    }

    /// Applies a scan result to the node still awaiting it.
    fn apply_dir_scan(&mut self, scan: DirectoryScan, request_id: u64, cx: &mut Context<Self>) {
        let path = scan.path.clone();
        if self.workspace.pending_scans.get(&path).copied() != Some(request_id) {
            return;
        }
        self.workspace.pending_scans.remove(&path);

        let mut resume_paths = Vec::new();
        {
            let node_id = file_node_id(&path);
            let Some(node) = find_workspace_node_mut(self.workspace.file_tree.as_mut(), &node_id)
            else {
                return;
            };
            match scan.read_error {
                Some(error) => node.scan_error = Some(error),
                None => {
                    node.children = scan.children;
                    node.unscanned = false;
                    for child in &node.children {
                        if child.unscanned
                            && matches!(child.kind, WorkspaceTreeKind::Directory(_))
                            && self.workspace.expanded.contains(&child.id)
                        {
                            resume_paths.push(match &child.kind {
                                WorkspaceTreeKind::Directory(path) => path.clone(),
                                _ => unreachable!("directory child carries a directory path"),
                            });
                        }
                    }
                }
            }
        }

        for child_path in resume_paths {
            self.request_dir_scan(child_path, cx);
        }
        cx.notify();
    }

    /// Selects an outline heading and moves editor focus to its source line.
    fn select_outline_node(&mut self, id: String, line: usize, cx: &mut Context<Self>) {
        self.workspace.selected = Some(WorkspaceSelection::Outline(id));
        self.reveal_outline_heading(line, cx);
        cx.notify();
    }

    /// Maps an outline heading's source line to its owning block, then focuses
    /// and scrolls the editor so the body jumps to that heading.
    ///
    /// The outline is parsed from `serialized_document_text`, whose line offsets
    /// align with the per-block source spans produced by
    /// `build_source_target_mappings`, so the byte offset of the heading line
    /// lands exactly on the heading block's source range.
    fn reveal_outline_heading(&mut self, line: usize, cx: &mut Context<Self>) {
        let source = self.serialized_document_text(cx);
        let Some(target) = source_line_start(&source, line) else {
            return;
        };

        if self.view_mode == super::ViewMode::Source {
            let Some(block) = self.document.root_blocks().first().cloned() else {
                return;
            };
            let cursor = target.min(block.read(cx).visible_len());
            self.focus_block_range(&block, cursor..cursor, cx);
            self.request_active_block_scroll_into_view(cx);
            return;
        }

        let mappings = self.build_source_target_mappings(cx);
        let mapping = mappings
            .iter()
            .find(|mapping| mapping.full_source_range.contains(&target))
            .or_else(|| {
                mappings.iter().min_by_key(|mapping| {
                    Self::source_offset_distance(&mapping.full_source_range, target)
                })
            });

        let Some(mapping) = mapping else {
            return;
        };
        let Some(block) = self.focusable_entity_by_id(mapping.entity.entity_id()) else {
            return;
        };
        let source_offset = target
            .saturating_sub(mapping.full_source_range.start)
            .min(mapping.source_to_content.len().saturating_sub(1));
        let cursor = mapping.source_to_content[source_offset].min(block.read(cx).visible_len());
        self.focus_block_range(&block, cursor..cursor, cx);
        self.request_active_block_scroll_into_view(cx);
    }

    /// Selects a file and routes it through the guarded document replacement flow.
    fn open_workspace_file(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.workspace.selected = Some(WorkspaceSelection::File(path.clone()));
        self.request_dropped_markdown_replace(path, window, cx);
    }

    /// Renders the active workspace tab when the drawer is open.
    pub(super) fn render_workspace_panel(
        &mut self,
        theme: &Theme,
        strings: &I18nStrings,
        panel_width: f32,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.workspace.is_open {
            return None;
        }

        self.sync_workspace_models(cx);
        let editor = cx.entity().downgrade();
        let c = &theme.colors;
        let d = &theme.dimensions;
        let t = &theme.typography;

        let tab = |label: String, tab: WorkspaceTab, active: bool| {
            let tab_editor = editor.clone();
            let tab_id = match tab {
                WorkspaceTab::Files => "workspace-tab-files",
                WorkspaceTab::Outline => "workspace-tab-outline",
            };
            div()
                .id(tab_id)
                .h(px(30.0))
                .px(px(12.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(6.0))
                .bg(if active {
                    c.selection
                } else {
                    hsla(0.0, 0.0, 0.0, 0.0)
                })
                .hover(|this| this.bg(c.dialog_secondary_button_hover))
                .cursor_pointer()
                .text_size(px(t.text_size * 0.88))
                .text_color(if active {
                    c.text_default
                } else {
                    c.dialog_muted
                })
                .child(label)
                .on_click(move |_event, _window, cx| {
                    let _ = tab_editor.update(cx, |editor, cx| {
                        editor.set_workspace_tab(tab, cx);
                    });
                })
        };

        let body = match self.workspace.active_tab {
            WorkspaceTab::Files => self.render_workspace_files_tree(theme, strings, &editor),
            WorkspaceTab::Outline => self.render_workspace_outline_tree(theme, strings, &editor),
        };

        Some(
            div()
                .id("workspace-panel")
                .h_full()
                .w(px(panel_width))
                .flex()
                .flex_col()
                .flex_shrink_0()
                .bg(c.dialog_surface)
                .border_r(px(d.dialog_border_width))
                .border_color(c.dialog_border)
                .child(
                    div()
                        .px(px(12.0))
                        .pt(px(12.0))
                        .pb(px(8.0))
                        .flex()
                        .gap(px(8.0))
                        .border_b(px(d.dialog_border_width))
                        .border_color(c.dialog_border)
                        .child(tab(
                            strings.workspace_tab_files.clone(),
                            WorkspaceTab::Files,
                            self.workspace.active_tab == WorkspaceTab::Files,
                        ))
                        .child(tab(
                            strings.workspace_tab_outline.clone(),
                            WorkspaceTab::Outline,
                            self.workspace.active_tab == WorkspaceTab::Outline,
                        )),
                )
                .child(
                    div()
                        .id("workspace-panel-scroll")
                        .flex_1()
                        .min_h(px(0.0))
                        .overflow_y_scroll()
                        .px(px(8.0))
                        .py(px(10.0))
                        .child(body),
                )
                .into_any_element(),
        )
    }

    /// Renders the file tree or its empty/error state.
    fn render_workspace_files_tree(
        &self,
        theme: &Theme,
        strings: &I18nStrings,
        editor: &WeakEntity<Editor>,
    ) -> AnyElement {
        if self.workspace.root.is_none() {
            return self.render_workspace_empty_state(
                &strings.workspace_no_file_title,
                &strings.workspace_no_file_message,
                theme,
            );
        }

        if let Some(error) = self.workspace.file_error.as_ref() {
            return self.render_workspace_empty_state(
                &strings.workspace_scan_failed_title,
                error,
                theme,
            );
        }

        let Some(root) = self.workspace.file_tree.as_ref() else {
            return self.render_workspace_empty_state("", &strings.workspace_empty_files, theme);
        };

        div()
            .w_full()
            .flex()
            .flex_col()
            .children(self.render_workspace_nodes(std::slice::from_ref(root), 0, theme, editor))
            .into_any_element()
    }

    /// Renders the heading outline or its empty state.
    fn render_workspace_outline_tree(
        &self,
        theme: &Theme,
        strings: &I18nStrings,
        editor: &WeakEntity<Editor>,
    ) -> AnyElement {
        if self.workspace.outline_tree.is_empty() {
            return self.render_workspace_empty_state("", &strings.workspace_empty_outline, theme);
        }

        div()
            .w_full()
            .flex()
            .flex_col()
            .children(self.render_workspace_nodes(&self.workspace.outline_tree, 0, theme, editor))
            .into_any_element()
    }

    /// Renders a centered workspace empty-state message.
    fn render_workspace_empty_state(
        &self,
        title: &str,
        message: &str,
        theme: &Theme,
    ) -> AnyElement {
        let c = &theme.colors;
        let t = &theme.typography;
        let title = (!title.is_empty()).then(|| {
            div()
                .text_size(px(t.text_size))
                .font_weight(FontWeight::MEDIUM)
                .text_color(c.text_default)
                .child(title.to_string())
        });

        div()
            .w_full()
            .h_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(8.0))
            .px(px(22.0))
            .text_align(TextAlign::Center)
            .children(title)
            .child(
                div()
                    .text_size(px(t.text_size * 0.9))
                    .line_height(px(t.text_size * t.text_line_height))
                    .text_color(c.dialog_muted)
                    .child(message.to_string()),
            )
            .into_any_element()
    }

    /// Flattens expanded nodes into visible rows at their nesting depths.
    fn render_workspace_nodes(
        &self,
        nodes: &[WorkspaceTreeNode],
        depth: usize,
        theme: &Theme,
        editor: &WeakEntity<Editor>,
    ) -> Vec<AnyElement> {
        let mut elements = Vec::new();
        for node in nodes {
            elements.push(self.render_workspace_node(node, depth, theme, editor));
            if !self.workspace.expanded.contains(&node.id) {
                continue;
            }
            match &node.kind {
                WorkspaceTreeKind::Directory(_) if node.unscanned => match &node.scan_error {
                    Some(error) => {
                        elements.push(self.render_workspace_muted_row(error, depth + 1, theme))
                    }
                    None => {
                        elements.push(self.render_workspace_muted_row("…", depth + 1, theme));
                    }
                },
                _ if !node.children.is_empty() => {
                    elements.extend(self.render_workspace_nodes(
                        &node.children,
                        depth + 1,
                        theme,
                        editor,
                    ));
                }
                _ => {}
            }
        }
        elements
    }

    /// Renders an indented row for scan placeholders and directory errors.
    fn render_workspace_muted_row(&self, label: &str, depth: usize, theme: &Theme) -> AnyElement {
        let c = &theme.colors;
        let t = &theme.typography;
        div()
            .h(px(WORKSPACE_NODE_HEIGHT))
            .w_full()
            .overflow_hidden()
            .flex()
            .items_center()
            .pl(px(8.0 + depth as f32 * WORKSPACE_NODE_INDENT))
            .pr(px(8.0))
            .text_size(px(t.text_size * 0.9))
            .text_color(c.dialog_muted)
            .child(label.to_string())
            .into_any_element()
    }

    /// Renders a file, directory, or heading row with its navigation handler.
    fn render_workspace_node(
        &self,
        node: &WorkspaceTreeNode,
        depth: usize,
        theme: &Theme,
        editor: &WeakEntity<Editor>,
    ) -> AnyElement {
        let c = &theme.colors;
        let t = &theme.typography;
        let is_expanded = self.workspace.expanded.contains(&node.id);
        // Directories stay expandable even before their children are scanned.
        let has_children =
            matches!(node.kind, WorkspaceTreeKind::Directory(_)) || !node.children.is_empty();
        let selected = match (&self.workspace.selected, &node.kind) {
            (Some(WorkspaceSelection::File(selected)), WorkspaceTreeKind::MarkdownFile(path)) => {
                selected == path
            }
            (Some(WorkspaceSelection::Outline(selected)), _) => selected == &node.id,
            _ => false,
        };
        let node_id = node.id.clone();
        let click_editor = editor.clone();
        let click_kind = node.kind.clone();
        let arrow_node_id = node.id.clone();
        let arrow_editor = editor.clone();
        let arrow = if has_children {
            if is_expanded { "v" } else { ">" }
        } else {
            ""
        };

        let icon = match &node.kind {
            WorkspaceTreeKind::Directory(_) => Some((FOLDER_ICON, Hsla::from(rgba(0xf59e0bff)))),
            WorkspaceTreeKind::MarkdownFile(_) => {
                Some((MARKDOWN_ICON, Hsla::from(rgba(0x2563ebff))))
            }
            WorkspaceTreeKind::Heading { .. } => None,
        };

        let label_color = if selected {
            c.text_default
        } else {
            c.dialog_muted
        };

        let mut arrow_el = div()
            .w(px(14.0))
            .h(px(18.0))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(12.0))
            .text_color(c.dialog_muted)
            .child(arrow);
        if has_children {
            arrow_el = arrow_el.cursor_pointer().on_mouse_down(
                MouseButton::Left,
                move |_event, _window, cx| {
                    let _ = arrow_editor.update(cx, |editor, cx| {
                        editor.toggle_workspace_node(&arrow_node_id, cx);
                    });
                    cx.stop_propagation();
                },
            );
        }

        div()
            .id(("workspace-node", stable_node_hash(&node.id)))
            .h(px(WORKSPACE_NODE_HEIGHT))
            .w_full()
            .overflow_hidden()
            .flex()
            .items_center()
            .gap(px(6.0))
            .pl(px(8.0 + depth as f32 * WORKSPACE_NODE_INDENT))
            .pr(px(8.0))
            .rounded(px(6.0))
            .bg(if selected {
                c.selection
            } else {
                hsla(0.0, 0.0, 0.0, 0.0)
            })
            .hover(|this| this.bg(c.dialog_secondary_button_hover))
            .cursor_pointer()
            .child(arrow_el)
            .children(icon.map(|(path, color)| {
                svg()
                    .path(path)
                    .size(px(16.0))
                    .flex_shrink_0()
                    .text_color(color)
                    .into_any_element()
            }))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .overflow_hidden()
                    .truncate()
                    .text_size(px(t.text_size * 0.9))
                    .line_height(px(t.text_size * t.text_line_height))
                    .text_color(label_color)
                    .child(node.label.clone()),
            )
            .on_click(move |_event, window, cx| {
                let node_id = node_id.clone();
                let click_kind = click_kind.clone();
                let _ = click_editor.update(cx, |editor, cx| match click_kind {
                    WorkspaceTreeKind::Directory(_) => editor.toggle_workspace_node(&node_id, cx),
                    WorkspaceTreeKind::MarkdownFile(path) => {
                        editor.open_workspace_file(path, window, cx);
                    }
                    WorkspaceTreeKind::Heading { line, .. } => {
                        editor.select_outline_node(node_id, line, cx);
                    }
                });
            })
            .into_any_element()
    }
}

/// Returns a line's UTF-8 byte offset while preserving CRLF source positions.
fn source_line_start(source: &str, line: usize) -> Option<usize> {
    let mut line_start = 0;
    for (line_index, segment) in source.split_inclusive('\n').enumerate() {
        if line_index == line {
            return Some(line_start);
        }
        line_start += segment.len();
    }

    None
}

/// Recognizes `.md` files for the workspace tree, ignoring extension case.
fn is_markdown_file(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.to_string_lossy().eq_ignore_ascii_case("md"))
}

/// One-level scan result delivered from the background thread.
struct DirectoryScan {
    /// Directory that was listed.
    path: PathBuf,
    /// Eligible entries, directories before files.
    children: Vec<WorkspaceTreeNode>,
    /// Failure to list the directory at all.
    read_error: Option<String>,
}

/// Scans one directory level, retaining directories and `.md` files.
fn scan_dir_level(path: &Path) -> DirectoryScan {
    scan_dir_level_with_cap(path, MAX_DIRECTORY_ENTRIES)
}

/// Scans one directory level with an explicit entry cap.
fn scan_dir_level_with_cap(path: &Path, cap: usize) -> DirectoryScan {
    let mut children = Vec::new();

    let read_error = match fs::read_dir(path) {
        Ok(entries) => {
            for entry in entries.flatten() {
                let entry_path = entry.path();
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                let label = file_label(&entry_path);
                if label.starts_with('.') || IGNORED_DIRECTORY_NAMES.contains(&label.as_str()) {
                    continue;
                }
                if file_type.is_dir() {
                    children.push(WorkspaceTreeNode {
                        id: file_node_id(&entry_path),
                        label,
                        kind: WorkspaceTreeKind::Directory(entry_path),
                        children: Vec::new(),
                        unscanned: true,
                        scan_error: None,
                    });
                } else if file_type.is_file() && is_markdown_file(&entry_path) {
                    children.push(WorkspaceTreeNode {
                        id: file_node_id(&entry_path),
                        label,
                        kind: WorkspaceTreeKind::MarkdownFile(entry_path),
                        children: Vec::new(),
                        unscanned: false,
                        scan_error: None,
                    });
                }
            }
            None
        }
        Err(err) => Some(err.to_string()),
    };

    children.sort_by(|left, right| {
        let left_dir = matches!(left.kind, WorkspaceTreeKind::Directory(_));
        let right_dir = matches!(right.kind, WorkspaceTreeKind::Directory(_));
        right_dir
            .cmp(&left_dir)
            .then_with(|| left.label.to_lowercase().cmp(&right.label.to_lowercase()))
    });

    if children.len() > cap {
        children.truncate(cap);
        children.push(truncated_placeholder_node(path));
    }

    DirectoryScan {
        path: path.to_path_buf(),
        children,
        read_error,
    }
}

/// Builds the language-neutral node appended to truncated listings.
fn truncated_placeholder_node(path: &Path) -> WorkspaceTreeNode {
    WorkspaceTreeNode {
        id: format!("{}#truncated", file_node_id(path)),
        label: TRUNCATED_PLACEHOLDER_LABEL.to_string(),
        kind: WorkspaceTreeKind::Directory(path.to_path_buf()),
        children: Vec::new(),
        unscanned: false,
        scan_error: None,
    }
}

/// Uses the final path component as the displayed file or directory name.
fn file_label(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

/// Builds a path-based ID shared by file and directory nodes.
fn file_node_id(path: &Path) -> String {
    format!("file:{}", path.to_string_lossy())
}

/// Returns the parent directory of each changed path, deduplicated.
fn affected_directories(paths: &[PathBuf]) -> Vec<PathBuf> {
    paths
        .iter()
        .filter_map(|path| path.parent().map(Path::to_path_buf))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect()
}

/// Finds a file-tree node by ID, searching the root subtree.
fn find_workspace_node_mut<'a>(
    root: Option<&'a mut WorkspaceTreeNode>,
    id: &str,
) -> Option<&'a mut WorkspaceTreeNode> {
    let root = root?;
    if root.id == id {
        return Some(root);
    }
    for child in &mut root.children {
        if let Some(found) = find_workspace_node_mut(Some(child), id) {
            return Some(found);
        }
    }
    None
}

/// Hashes a node ID for GPUI element identity.
fn stable_node_hash(id: &str) -> u64 {
    use std::hash::{Hash, Hasher};

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    id.hash(&mut hasher);
    hasher.finish()
}

/// Clamps the panel's target viewport fraction to its pixel width bounds.
pub(super) fn workspace_panel_width_for_viewport(viewport_width: f32) -> f32 {
    let target = viewport_width * WORKSPACE_PANEL_TARGET_RATIO;
    target.clamp(WORKSPACE_PANEL_MIN_WIDTH, WORKSPACE_PANEL_MAX_WIDTH)
}

/// Removes expansion and selection IDs for headings absent from the new outline.
fn prune_outline_state(workspace: &mut WorkspaceState, outline: &[WorkspaceTreeNode]) {
    let mut current_ids = HashSet::new();
    collect_node_ids(outline, &mut current_ids);
    workspace
        .expanded
        .retain(|id| !is_outline_node_id(id) || current_ids.contains(id));

    if matches!(
        &workspace.selected,
        Some(WorkspaceSelection::Outline(id)) if !current_ids.contains(id)
    ) {
        workspace.selected = None;
    }
}

/// Collects every node ID recursively.
fn collect_node_ids(nodes: &[WorkspaceTreeNode], ids: &mut HashSet<String>) {
    for node in nodes {
        ids.insert(node.id.clone());
        collect_node_ids(&node.children, ids);
    }
}

/// Distinguishes heading IDs from file-tree IDs.
fn is_outline_node_id(id: &str) -> bool {
    id.starts_with("outline:")
}

/// Builds a nested ATX-heading outline while ignoring fenced code lines.
fn build_outline_tree(markdown: &str) -> Vec<WorkspaceTreeNode> {
    let mut roots = Vec::new();
    let mut stack: Vec<(u8, Vec<usize>)> = Vec::new();
    let mut fence: Option<(char, usize)> = None;

    for (line_index, line) in markdown.lines().enumerate() {
        let trimmed = line.trim_start();
        if let Some((marker, len)) = fence {
            if is_closing_fence(trimmed, marker, len) {
                fence = None;
            }
            continue;
        }

        if let Some(next_fence) = opening_fence(trimmed) {
            fence = Some(next_fence);
            continue;
        }

        let Some((level, title)) = BlockKind::parse_atx_heading_line(line) else {
            continue;
        };

        while stack
            .last()
            .is_some_and(|(parent_level, _)| *parent_level >= level)
        {
            stack.pop();
        }

        let node = WorkspaceTreeNode {
            id: format!("outline:{line_index}"),
            label: title,
            kind: WorkspaceTreeKind::Heading {
                line: line_index,
                level,
            },
            children: Vec::new(),
            unscanned: false,
            scan_error: None,
        };

        let siblings = if let Some((_, parent_path)) = stack.last() {
            children_at_path_mut(&mut roots, parent_path)
        } else {
            &mut roots
        };
        siblings.push(node);

        let mut node_path = stack
            .last()
            .map(|(_, path)| path.clone())
            .unwrap_or_default();
        node_path.push(siblings.len() - 1);
        stack.push((level, node_path));
    }

    roots
}

/// Returns the child vector at an index path through the outline tree.
fn children_at_path_mut<'a>(
    nodes: &'a mut Vec<WorkspaceTreeNode>,
    path: &[usize],
) -> &'a mut Vec<WorkspaceTreeNode> {
    let mut current = nodes;
    for &index in path {
        current = &mut current[index].children;
    }
    current
}

/// Recognizes a backtick or tilde fence of at least three markers.
fn opening_fence(trimmed: &str) -> Option<(char, usize)> {
    let marker = trimmed.chars().next()?;
    if marker != '`' && marker != '~' {
        return None;
    }
    let len = trimmed.chars().take_while(|ch| *ch == marker).count();
    (len >= 3).then_some((marker, len))
}

/// Accepts a matching fence run at least as long as the opener, with no trailing content.
fn is_closing_fence(trimmed: &str, marker: char, len: usize) -> bool {
    let count = trimmed.chars().take_while(|ch| *ch == marker).count();
    count >= len && trimmed[count..].trim().is_empty()
}

#[cfg(test)]
mod tests {
    use super::{
        WorkspaceSelection, WorkspaceState, WorkspaceTreeKind, affected_directories,
        build_outline_tree, prune_outline_state, scan_dir_level_with_cap, source_line_start,
        workspace_panel_width_for_viewport,
    };
    use std::fs;
    use std::path::PathBuf;

    use crate::components::{BlockKind, Editor};
    use gpui::{AppContext, TestAppContext};

    #[test]
    fn workspace_scan_keeps_dirs_and_md_files_only() {
        let root =
            std::env::temp_dir().join(format!("velotype-workspace-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(root.join("nested")).expect("create dirs");
        fs::write(root.join("a.md"), "a").expect("write md");
        fs::write(root.join("a.txt"), "ignored").expect("write txt");
        fs::write(root.join("nested").join("b.md"), "b").expect("write nested md");

        let scan = scan_dir_level_with_cap(&root, 2000);
        assert_eq!(scan.read_error, None);
        let labels = scan
            .children
            .iter()
            .map(|node| node.label.as_str())
            .collect::<Vec<_>>();
        assert_eq!(labels, vec!["nested", "a.md"]);
        assert!(matches!(
            scan.children[0].kind,
            WorkspaceTreeKind::Directory(_)
        ));
        assert!(scan.children[0].unscanned);
        assert!(matches!(
            scan.children[1].kind,
            WorkspaceTreeKind::MarkdownFile(_)
        ));
        assert!(!scan.children[1].unscanned);

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn workspace_scan_skips_hidden_and_ignored_entries() {
        let root =
            std::env::temp_dir().join(format!("velotype-workspace-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(root.join(".git")).expect("create dirs");
        fs::create_dir_all(root.join("node_modules")).expect("create dirs");
        fs::create_dir_all(root.join(".hidden")).expect("create dirs");
        fs::write(root.join("visible.md"), "a").expect("write md");
        fs::write(root.join(".hidden.md"), "b").expect("write hidden md");

        let scan = scan_dir_level_with_cap(&root, 2000);
        let labels = scan
            .children
            .iter()
            .map(|node| node.label.as_str())
            .collect::<Vec<_>>();
        assert_eq!(labels, vec!["visible.md"]);

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn workspace_scan_truncates_with_placeholder() {
        let root =
            std::env::temp_dir().join(format!("velotype-workspace-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).expect("create dir");
        for index in 0..5 {
            fs::write(root.join(format!("note-{index}.md")), "a").expect("write md");
        }

        let scan = scan_dir_level_with_cap(&root, 2);
        assert_eq!(scan.children.len(), 3);
        assert_eq!(scan.children[2].label, "…");
        assert!(scan.children[2].children.is_empty());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn workspace_scan_reports_unreadable_directory() {
        let file = std::env::temp_dir().join(format!(
            "velotype-workspace-test-{}.md",
            uuid::Uuid::new_v4()
        ));
        fs::write(&file, "a").expect("write file");

        let scan = scan_dir_level_with_cap(&file, 2000);
        assert!(scan.read_error.is_some());
        assert!(scan.children.is_empty());

        let _ = fs::remove_file(file);
    }

    #[test]
    fn outline_tree_skips_headings_inside_fenced_code() {
        let outline = build_outline_tree(
            "# Root\n\n```md\n# ignored\n```\n\n## Child\n\n### Grandchild\n\n# Next",
        );

        assert_eq!(outline.len(), 2);
        assert_eq!(outline[0].label, "Root");
        assert_eq!(outline[0].children[0].label, "Child");
        assert_eq!(outline[0].children[0].children[0].label, "Grandchild");
        assert_eq!(outline[1].label, "Next");
    }

    #[test]
    fn source_line_start_preserves_crlf_and_utf8_byte_offsets() {
        let source = "前言\r\n## 标题\r\n正文";
        assert_eq!(source_line_start(source, 0), Some(0));
        assert_eq!(source_line_start(source, 1), Some("前言\r\n".len()));
        assert_eq!(
            source_line_start(source, 2),
            Some("前言\r\n## 标题\r\n".len())
        );
        assert_eq!(source_line_start(source, 3), None);
    }

    #[test]
    fn outline_expansion_state_is_not_auto_populated_and_prunes_stale_ids() {
        let outline = build_outline_tree("# Root\n\n## Child\n\n# Next");
        let mut fresh = WorkspaceState::default();
        prune_outline_state(&mut fresh, &outline);
        assert!(fresh.expanded.is_empty());

        let mut existing = WorkspaceState::default();
        existing.expanded.insert("outline:0".to_string());
        existing.expanded.insert("outline:999".to_string());
        existing
            .expanded
            .insert("workspace-dir:C:/docs".to_string());
        existing.selected = Some(WorkspaceSelection::Outline("outline:999".to_string()));

        prune_outline_state(&mut existing, &outline);

        assert!(existing.expanded.contains("outline:0"));
        assert!(existing.expanded.contains("workspace-dir:C:/docs"));
        assert!(!existing.expanded.contains("outline:999"));
        assert_eq!(existing.selected, None);
    }

    #[test]
    fn workspace_panel_width_uses_ratio_with_bounds() {
        assert_eq!(workspace_panel_width_for_viewport(1000.0), 240.0);
        assert_eq!(workspace_panel_width_for_viewport(2000.0), 300.0);
        assert_eq!(workspace_panel_width_for_viewport(4000.0), 360.0);
    }

    #[gpui::test]
    async fn outline_node_click_focuses_and_queues_scroll_for_target_heading(
        cx: &mut TestAppContext,
    ) {
        let markdown =
            "# Alpha\n\nPara under alpha.\n\n## Beta\n\nPara under beta.\n\n# Gamma".to_string();
        let editor = cx.new(|cx| Editor::from_markdown(cx, markdown, None));

        editor.update(cx, |editor, cx| {
            let beta = editor
                .document
                .visible_blocks()
                .iter()
                .find(|visible| {
                    matches!(
                        visible.entity.read(cx).kind(),
                        BlockKind::Heading { level: 2 }
                    )
                })
                .expect("## Beta heading")
                .entity
                .clone();

            // The outline is parsed from the same serialized text, where
            // "## Beta" lands on line index 4.
            editor.select_outline_node("outline:4".into(), 4, cx);

            assert_eq!(editor.pending_focus, Some(beta.entity_id()));
            assert!(editor.pending_scroll_active_block_into_view);
            assert!(editor.pending_scroll_recheck_after_layout);
        });
    }

    #[gpui::test]
    async fn source_outline_click_places_caret_at_heading_line(cx: &mut TestAppContext) {
        let markdown = "前言\n\n# Alpha\n\n## Beta\n正文".to_string();
        let editor = cx.new(|cx| Editor::from_markdown(cx, markdown, None));

        editor.update(cx, |editor, cx| {
            editor.toggle_view_mode(cx);
            let source_block = editor.document.root_blocks()[0].clone();
            let expected = "前言\n\n# Alpha\n\n".len();

            editor.select_outline_node("outline:4".into(), 4, cx);

            assert_eq!(source_block.read(cx).selected_range, expected..expected);
            assert_eq!(editor.pending_focus, Some(source_block.entity_id()));
            assert!(editor.pending_scroll_active_block_into_view);
            assert!(editor.pending_scroll_recheck_after_layout);
        });
    }
}
