//! Unsaved-changes dialog and window-close interception.
//!
//! Closing a window keeps its tabs, saved or not, in the session. Closing a
//! dirty tab, or a dirty window when the session cannot be written, shows an
//! overlay offering three choices: save-and-close, discard-and-close, or keep
//! editing. Focus is restored to the previously active block when the dialog is
//! dismissed without closing.

use gpui::*;

use super::Editor;
use super::tabs::CloseTarget;

impl Editor {
    /// Offers the normal save flow while keeping this window available for a later update click.
    pub(crate) fn allow_update_restart(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.flush_session(cx)
            || (!self.document_dirty && !self.activate_inactive_dirty_tab(window, cx))
        {
            return true;
        }
        if self.update_save_prompt_active {
            return false;
        }
        self.update_save_prompt_active = true;
        let strings = cx.global::<crate::i18n::I18nManager>().strings_arc();
        let prompt = window.prompt(
            PromptLevel::Info,
            &strings.unsaved_changes_title,
            Some(&strings.update_save_first_message),
            &[
                strings.menu_save.as_str(),
                strings.unsaved_changes_cancel.as_str(),
            ],
            cx,
        );
        let handle = window.window_handle();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let save = prompt.await == Ok(0);
            let _ = cx.update_window(handle, |_, window, cx| {
                let _ = this.update(cx, |editor, cx| {
                    editor.update_save_prompt_active = false;
                    if save {
                        editor.pending_close_after_save = false;
                        editor.save_document(window, cx);
                    }
                });
            });
        })
        .detach();
        false
    }

    /// Closes a clean window immediately, or opens the unsaved-changes dialog.
    pub(crate) fn request_close_current_window(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_menu_bar(cx);
        self.hide_info_dialog(cx);
        self.pending_close_after_save = false;

        if self.on_window_should_close(window, cx) {
            self.close_dialog_restore_focus = None;
            self.close_window_session(window, cx);
            window.remove_window();
        }
    }

    /// Consumes the dialog's saved focus target and queues focus and scrolling.
    pub(crate) fn restore_focus_after_close_dialog(&mut self, cx: &mut Context<Self>) {
        if let Some(focus_id) = self.close_dialog_restore_focus.take() {
            self.pending_focus = Some(focus_id);
            self.pending_scroll_active_block_into_view = true;
            cx.notify();
        }
    }

    /// Hides the close overlay without changing the pending save or focus target.
    pub(crate) fn hide_unsaved_changes_dialog(&mut self, cx: &mut Context<Self>) {
        if self.show_unsaved_changes_dialog {
            self.show_unsaved_changes_dialog = false;
            cx.notify();
        }
    }

    /// Cancels close-after-save and restores focus when that flow was pending.
    pub(crate) fn abort_pending_close_after_save(&mut self, cx: &mut Context<Self>) {
        let had_pending_close = self.pending_close_after_save;
        self.pending_close_after_save = false;
        self.close_menu_bar(cx);
        self.hide_unsaved_changes_dialog(cx);
        if had_pending_close {
            self.restore_focus_after_close_dialog(cx);
        } else {
            self.close_dialog_restore_focus = None;
        }
    }

    /// Returns whether closing is allowed without losing unsaved documents.
    ///
    /// That is the case once the session is written. Otherwise dirty tabs show
    /// the unsaved-changes overlay, one at a time.
    pub(crate) fn on_window_should_close(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.flush_session(cx)
            || (!self.document_dirty && !self.activate_inactive_dirty_tab(window, cx))
        {
            return true;
        }

        self.show_unsaved_changes_for(CloseTarget::Window, window, cx);
        false
    }

    /// Shows the unsaved-changes overlay for the active tab or the window.
    pub(super) fn show_unsaved_changes_for(
        &mut self,
        target: CloseTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_target = target;
        self.close_menu_bar(cx);
        self.hide_info_dialog(cx);
        if !self.show_unsaved_changes_dialog {
            // A tab that was just loaded still has its focus pending.
            self.close_dialog_restore_focus = self
                .pending_focus
                .take()
                .or_else(|| self.document.focused_block_entity_id(window, cx));
            self.show_unsaved_changes_dialog = true;
            window.blur(cx);
            cx.notify();
        }
    }

    /// Closes the pending target after its active document was saved.
    pub(super) fn finish_close_after_save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match std::mem::take(&mut self.close_target) {
            CloseTarget::Tab => self.remove_active_tab(window, cx),
            CloseTarget::Window => {
                if self.on_window_should_close(window, cx) {
                    self.close_window_session(window, cx);
                    window.remove_window();
                }
            }
        }
    }

    /// Keeps the window open and restores the block focused before the close dialog.
    pub(crate) fn on_cancel_close_dialog(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_close_after_save = false;
        self.close_target = CloseTarget::Window;
        self.close_menu_bar(cx);
        self.hide_unsaved_changes_dialog(cx);
        self.restore_focus_after_close_dialog(cx);
    }

    /// Discards the pending tab or window without saving.
    pub(crate) fn on_discard_and_close(
        &mut self,
        _: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_close_after_save = false;
        self.close_dialog_restore_focus = None;
        self.close_menu_bar(cx);
        self.hide_unsaved_changes_dialog(cx);
        match std::mem::take(&mut self.close_target) {
            CloseTarget::Tab => self.remove_active_tab(window, cx),
            CloseTarget::Window if self.has_inactive_dirty_tab() => {
                // Drop this document, then ask about the next one.
                self.remove_active_tab(window, cx);
                self.on_window_should_close(window, cx);
            }
            CloseTarget::Window => window.remove_window(),
        }
    }

    /// Queues a save whose successful completion closes the pending target.
    pub(crate) fn on_save_and_close(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_close_after_save = true;
        self.close_menu_bar(cx);
        self.hide_unsaved_changes_dialog(cx);
        self.pending_save = true;
        cx.notify();
    }
}
