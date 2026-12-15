//! The mode stack: what owns the keyboard, and what is on screen because of
//! it.
//!
//! A mode is on screen exactly while it is on a stack, so nothing can hold
//! the keyboard for an overlay that isn't showing (the description editor
//! eating keys after a view switch) or let keys fall through one that is (the
//! popup menu passing them to file navigation).
//!
//! There are two stacks and the top of them decides. Global overlays live
//! on [`crate::Diffui`]; the ones bound to one tab's document live on
//! [`crate::TabState`], and the keyboard reads the *active* tab's — so a tab
//! switch can never leave an off-screen mode holding the keys.
//!
//! Layering is deliberate: [`Mode::Confirm`] stacks (a second guarded mutation
//! arriving while one dialog is open queues behind it and is raised when that
//! one resolves), every other kind replaces its own peer.

use crate::commands::Context;
use crate::find::FindState;
use crate::keymap::{Chord, ChordKey};
use crate::keys as keyboard;
use crate::menu::OverlayMenu;
use crate::palette::PaletteState;
use crate::{ConfirmDialog, DescriptionEditor, Diffui, DraftUi, OpenRepoDialog, TabState};

/// The modes, declared once: each variant, the keyboard context it puts the
/// keys in, and its accessors (`get` and `get_mut` on the stack's owner).
/// Generates [`Mode`], [`TabMode`], [`ModeKind`] and their `kind` and
/// `context`.
macro_rules! modes {
    ($(
        $(#[$enum_meta:meta])*
        $Enum:ident on $Owner:ty {
            $(
                $(#[$meta:meta])*
                $Variant:ident $(($Payload:ty $(; $get:ident $(, $get_mut:ident)?)?))? => $Context:ident,
            )*
        }
    )*) => {
        $(
            $(#[$enum_meta])*
            #[derive(Debug)]
            pub(crate) enum $Enum {
                $( $(#[$meta])* $Variant $(($Payload))?, )*
            }

            impl $Enum {
                pub(crate) fn kind(&self) -> ModeKind {
                    match self {
                        $( Self::$Variant { .. } => ModeKind::$Variant, )*
                    }
                }

                pub(crate) fn context(&self) -> Context {
                    match self {
                        $( Self::$Variant { .. } => Context::$Context, )*
                    }
                }
            }

            impl $Owner {
                $($($(
                    pub(crate) fn $get(&self) -> Option<&$Payload> {
                        match self.mode(ModeKind::$Variant) {
                            Some($Enum::$Variant(state)) => Some(state),
                            _ => None,
                        }
                    }
                    $(
                        pub(crate) fn $get_mut(&mut self) -> Option<&mut $Payload> {
                            match self.mode_mut(ModeKind::$Variant) {
                                Some($Enum::$Variant(state)) => Some(state),
                                _ => None,
                            }
                        }
                    )?
                )?)?)*
            }
        )*

        /// What a mode is, independent of what it holds. Used to decide whether
        /// a push replaces an existing mode or stacks on top of it.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub(crate) enum ModeKind {
            $($( $Variant, )*)*
        }
    };
}

modes! {
    /// A window-level mode. These sit above every tab, so they live on the
    /// app, and each floats above the whole shell.
    Mode on Diffui {
        Palette(PaletteState; palette, palette_mut) => Palette,
        /// A popup menu (toolbar dropdown or right-click). Non-macOS only;
        /// macOS pops a native `NSMenu`, which owns the keyboard itself while
        /// it runs, so nothing there constructs this variant and the dead-code
        /// lint would otherwise fail a macOS build with warnings denied.
        #[cfg_attr(target_os = "macos", allow(dead_code))]
        Menu(OverlayMenu; menu, menu_mut) => Menu,
        /// A guarded mutation's confirmation. These stack: `confirm` is the
        /// one on top, and the ones under it surface as it resolves.
        Confirm(ConfirmDialog; confirm) => Confirm,
        OpenRepo(OpenRepoDialog; open_repo_dialog, open_repo_dialog_mut) => OpenRepo,
        ActivityPopover => ActivityPopover,
        /// The all-tabs switcher popover anchored under the strip's `▾` button.
        TabList(crate::geometry::Rectangle; tab_list_anchor) => TabList,
        /// The bookmark-name prompt (create / rename).
        NamePrompt(crate::bookmarks::NamePrompt) => Prompt,
        /// The create / update pull request dialog.
        PullRequest(crate::forge_dialog::PrDialog) => PullRequest,
        /// Submit stack's preview, and its progress once confirmed.
        StackSubmit(crate::forge_dialog::StackDialog; stack_dialog, stack_dialog_mut) => StackSubmit,
        /// The keyboard-shortcut cheat sheet.
        Shortcuts => Shortcuts,
        /// The settings dialog.
        Settings => Settings,
        /// git or ssh asking for a credential.
        Credential(crate::credentials::CredentialDialog) => Credential,
        /// A jj CLI run's output.
        CliOutput(crate::cli_output::OutputView) => Output,
        /// Asking whether a plugin may run.
        PluginPermission(crate::plugins::PermissionDialog) => PluginPermission,
    }

    /// A mode bound to one tab: it names rows, files, or text that belong to
    /// that tab's document and would point at the wrong thing anywhere else.
    TabMode on TabState {
        Find(FindState; find, find_mut) => Find,
        Description(DescriptionEditor; description_editor, description_editor_mut) => Description,
        /// Target mode — an in-progress rebase/squash/merge destination pick.
        Draft(DraftUi; op_draft, op_draft_mut) => Draft,
        /// Line-select mode: the diff's changed lines are pickable one by one.
        Lines(crate::changes::LineSelect; line_select) => Lines,
        /// A reply to a review note being written under its thread.
        NoteReply(crate::notes::NoteReply; note_reply, note_reply_mut) => NoteReply,
    }
}

impl TabMode {
    /// Where this mode sits in the tab's stack, regardless of the order the
    /// two were opened in.
    ///
    /// The find bar is a strip laid over whatever else is on screen, and the
    /// key it owns is Escape. Push order alone put a draft started after it on
    /// top, so Escape cancelled the draft and left the find bar sitting there
    /// — the opposite of what the visible layering says.
    fn layer(&self) -> u8 {
        match self {
            TabMode::Description(_)
            | TabMode::Draft(_)
            | TabMode::Lines(_)
            | TabMode::NoteReply(_) => 0,
            TabMode::Find(_) => 1,
        }
    }
}

/// Whether a chord unclaimed by `context` may be re-resolved against
/// [`Context::Base`].
///
/// Target mode lets ⌘/⌥/⌃ combos past: its plain keys are the destination
/// picker, but combos (tab switching, the wrap toggle) still belong to the
/// window. Line-select mode only claims the few keys that walk and pick lines,
/// so everything else — split, squash, the palette — works from inside it.
/// Every other mode is modal — a confirmation dialog in particular passes
/// nothing, because the mutation behind it is one the jj CLI itself refuses.
pub(crate) fn passes_through(context: Context, chord: &Chord) -> bool {
    match context {
        Context::Draft => chord.mods.any_command_like(),
        Context::Lines => true,
        _ => false,
    }
}

/// Whether a chord in `context` requires that no focused widget consumed the
/// key. The revset box is an inline text input with no overlay of its own, so
/// without this its keystrokes would also drive file navigation. Escape is
/// exempt in target mode: leaving the mode has to work from inside that box.
/// In every context, a field keeps the ⌃ chords it edits with.
pub(crate) fn needs_unconsumed(context: Context, chord: &Chord) -> bool {
    if is_cocoa_text_chord(chord) {
        return true;
    }
    match context {
        Context::Base | Context::Lines => !chord.mods.any_command_like() || is_text_undo(chord),
        Context::Draft => {
            (!chord.mods.any_command_like()
                && !matches!(chord.key, ChordKey::Named(keyboard::Named::Escape)))
                || is_text_undo(chord)
        }
        // ⌘C copies what's selected in the output; only with nothing selected
        // does it mean the whole output.
        Context::Output => is_copy(chord),
        _ => false,
    }
}

fn is_copy(chord: &Chord) -> bool {
    chord.mods.command
        && !chord.mods.alt
        && matches!(&chord.key, ChordKey::Char(c) if c.eq_ignore_ascii_case("c"))
}

/// ⌃A, ⌃E, ⌃K, …: on macOS a focused text field takes them as caret and
/// delete keys ([`crate::keys::cocoa_text_key`]) and reports the key consumed,
/// so a command bound to one yields while a field has it, as in native apps.
fn is_cocoa_text_chord(chord: &Chord) -> bool {
    let ChordKey::Char(key) = &chord.key else {
        return false;
    };
    let mut chars = key.chars();
    let (Some(latin), None) = (chars.next(), chars.next()) else {
        return false;
    };
    let mut modifiers = keyboard::Modifiers::empty();
    for (held, modifier) in [
        (chord.mods.control, keyboard::Modifiers::CTRL),
        (chord.mods.shift, keyboard::Modifiers::SHIFT),
        (chord.mods.alt, keyboard::Modifiers::ALT),
        (chord.mods.command, keyboard::Modifiers::LOGO),
    ] {
        if held {
            modifiers |= modifier;
        }
    }
    cfg!(target_os = "macos") && crate::keys::cocoa_text_key(latin, modifiers, true).is_some()
}

/// ⌘Z / ⌘⇧Z: a focused text field (the revset box) takes them as its own
/// undo/redo and reports the key consumed, and they must not also undo a jj
/// operation behind the user's back.
fn is_text_undo(chord: &Chord) -> bool {
    chord.mods.command
        && !chord.mods.alt
        && matches!(&chord.key, ChordKey::Char(c) if c.eq_ignore_ascii_case("z"))
}

impl Diffui {
    /// The context the keyboard is in: the top of the global stack, else the
    /// top of the *active* tab's stack, else the base UI.
    pub(crate) fn key_context(&self) -> Context {
        match self.modes.last() {
            Some(mode) => mode.context(),
            // The split prompt is a modal over the tab, above its own modes.
            None if crate::changes::split_shown(self) => Context::Split,
            None if crate::conflicts::editor_shown(self).is_some() => Context::ConflictEdit,
            None => match self.active().modes.last() {
                // Line-select mode outlives what it applies to (another
                // revision showing, the history view); it stops taking keys
                // then rather than swallowing j/k for nothing.
                Some(TabMode::Lines(_))
                    if crate::changes::live_line_select(self.active()).is_none() =>
                {
                    Context::Base
                }
                Some(mode) => mode.context(),
                None => Context::Base,
            },
        }
    }

    /// Push a global mode. Everything but a confirmation replaces its own kind,
    /// so two palettes (or two menus) cannot coexist.
    pub(crate) fn push_mode(&mut self, mode: Mode) {
        if mode.kind() != ModeKind::Confirm {
            self.modes.retain(|open| open.kind() != mode.kind());
        }
        self.modes.push(mode);
    }

    /// Drop the topmost open mode of `kind` and hand it back. Only
    /// [`ModeKind::Confirm`] ever has more than one open at a time, and a
    /// queued confirmation is meant to survive the one above it resolving —
    /// so this removes one, never the whole kind.
    pub(crate) fn pop_mode(&mut self, kind: ModeKind) -> Option<Mode> {
        let index = self.modes.iter().rposition(|mode| mode.kind() == kind)?;
        Some(self.modes.remove(index))
    }

    pub(crate) fn mode(&self, kind: ModeKind) -> Option<&Mode> {
        self.modes.iter().rev().find(|mode| mode.kind() == kind)
    }

    pub(crate) fn mode_mut(&mut self, kind: ModeKind) -> Option<&mut Mode> {
        self.modes.iter_mut().rev().find(|mode| mode.kind() == kind)
    }

    pub(crate) fn activity_popover_open(&self) -> bool {
        self.mode(ModeKind::ActivityPopover).is_some()
    }
}

impl TabState {
    /// Push a per-tab mode, replacing any open mode of the same kind and
    /// slotting it in by [layer](TabMode::layer) rather than always on top —
    /// so a find bar opened before a draft starts still owns Escape.
    pub(crate) fn push_mode(&mut self, mode: TabMode) {
        self.modes.retain(|open| open.kind() != mode.kind());
        let at = self
            .modes
            .iter()
            .position(|open| open.layer() > mode.layer())
            .unwrap_or(self.modes.len());
        self.modes.insert(at, mode);
    }

    pub(crate) fn pop_mode(&mut self, kind: ModeKind) -> Option<TabMode> {
        let index = self.modes.iter().rposition(|mode| mode.kind() == kind)?;
        Some(self.modes.remove(index))
    }

    fn mode(&self, kind: ModeKind) -> Option<&TabMode> {
        self.modes.iter().rev().find(|mode| mode.kind() == kind)
    }

    fn mode_mut(&mut self, kind: ModeKind) -> Option<&mut TabMode> {
        self.modes.iter_mut().rev().find(|mode| mode.kind() == kind)
    }
}

#[cfg(test)]
mod stack_tests {
    use super::*;
    use crate::tabs::tests::{app, push_tab};
    use crate::{ConfirmDialog, OpenRepoDialog, PendingMutation, TabId, activity, mutations};

    fn confirm(title: &str) -> ConfirmDialog {
        ConfirmDialog {
            title: title.into(),
            body: crate::prose::Prose::new(),
            confirm_label: "Do it".to_owned(),
            look: Default::default(),
            pending: crate::Held::Mutation(PendingMutation {
                op: mutations::MutationOp::Undo { operation_id: None },
                tab_id: TabId(0),
                activity_id: activity::ActivityId(0),
                allow_immutable: false,
            }),
        }
    }

    #[test]
    fn the_top_of_the_stack_owns_the_keyboard() {
        let mut ui = app();
        assert_eq!(ui.key_context(), Context::Base);
        ui.push_mode(Mode::OpenRepo(OpenRepoDialog::default()));
        assert_eq!(ui.key_context(), Context::OpenRepo);
        ui.push_mode(Mode::Confirm(confirm("first")));
        assert_eq!(ui.key_context(), Context::Confirm);
        ui.pop_mode(ModeKind::Confirm);
        assert_eq!(ui.key_context(), Context::OpenRepo);
        ui.pop_mode(ModeKind::OpenRepo);
        assert_eq!(ui.key_context(), Context::Base);
    }

    #[test]
    fn a_second_mode_of_a_kind_replaces_the_first_but_confirmations_queue() {
        let mut ui = app();
        ui.push_mode(Mode::OpenRepo(OpenRepoDialog::default()));
        ui.push_mode(Mode::OpenRepo(OpenRepoDialog::default()));
        assert_eq!(ui.modes.len(), 1, "two dialogs would fight over one card");

        // A confirmation raised while one is open waits under it: dismissing
        // the top one surfaces the next rather than dropping its mutation.
        ui.push_mode(Mode::Confirm(confirm("first")));
        ui.push_mode(Mode::Confirm(confirm("second")));
        assert_eq!(
            ui.confirm().map(|d| d.title.to_string()).as_deref(),
            Some("second")
        );
        ui.pop_mode(ModeKind::Confirm);
        assert_eq!(
            ui.confirm().map(|d| d.title.to_string()).as_deref(),
            Some("first")
        );
    }

    #[test]
    fn a_per_tab_mode_only_owns_the_keyboard_while_its_tab_is_on_screen() {
        crate::tabs::tests::with_cx(|_| {
            let mut ui = app();
            let first = push_tab(&mut ui, "/tmp/first");
            let _second = push_tab(&mut ui, "/tmp/second");
            ui.active = 0;
            ui.tab_mut(first)
                .expect("the tab is open")
                .push_mode(TabMode::Find(crate::find::FindState::default()));
            assert_eq!(ui.key_context(), Context::Find);

            // The find bar belongs to the tab it was opened on; switching away
            // must not leave it holding keys for a document it isn't showing.
            ui.active = 1;
            assert_eq!(ui.key_context(), Context::Base);
            ui.active = 0;
            assert_eq!(ui.key_context(), Context::Find);
        });
    }

    #[test]
    fn a_line_select_mode_that_no_longer_applies_holds_no_keys() {
        crate::tabs::tests::with_cx(|_| {
            let mut ui = app();
            let tab = push_tab(&mut ui, "/tmp/first");
            ui.active = 0;
            // This tab has no diff to pick lines from.
            ui.tab_mut(tab)
                .expect("the tab is open")
                .push_mode(TabMode::Lines(crate::changes::LineSelect::new(
                    diffui_core::RevisionSelection::WorkingCopy,
                    0,
                )));
            assert_eq!(ui.key_context(), Context::Base);
        });
    }

    #[test]
    fn switching_tabs_closes_the_description_editor() {
        crate::tabs::tests::with_cx(|cx| {
            let mut ui = app();
            let first = push_tab(&mut ui, "/tmp/first");
            let second = push_tab(&mut ui, "/tmp/second");
            ui.active = 0;
            ui.tab_mut(first)
                .expect("the tab is open")
                .push_mode(TabMode::Description(crate::DescriptionEditor {
                    target: diffui_core::RevisionSelection::WorkingCopy,
                    original: String::new(),
                    content: String::new(),
                    saving_activity: None,
                    switch_blocked: false,
                    commit: false,
                    wc_change: None,
                    generating: None,
                }));

            ui.activate_tab(second, cx);

            assert_eq!(ui.active_tab_id(), Some(second));
            assert!(
                ui.tab_mut(first)
                    .expect("the tab is open")
                    .description_editor()
                    .is_none()
            );
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keymap::Chord;

    fn chord(raw: &str) -> Chord {
        Chord::parse(raw).expect("a parsable chord")
    }

    /// Escape belongs to whatever is visually on top, and the find bar is a
    /// strip over the sidebar. Opened before a draft starts, push order alone
    /// buried it — Escape cancelled the draft and left the find bar open.
    #[test]
    fn a_find_bar_stays_above_a_draft_started_after_it() {
        let mut tab = TabState::empty();
        tab.push_mode(TabMode::Find(FindState::default()));
        tab.push_mode(TabMode::Draft(DraftUi::new(diffui_core::OpDraft::squash(
            diffui_core::DraftSource {
                selection: diffui_core::RevisionSelection::WorkingCopy,
                commit_id: "abc".to_owned(),
                label: "abc".to_owned(),
            },
        ))));

        assert_eq!(
            tab.modes.last().map(TabMode::context),
            Some(Context::Find),
            "the find bar keeps the keyboard"
        );
        // …and closing it hands the keyboard back to the draft underneath.
        tab.pop_mode(ModeKind::Find);
        assert_eq!(tab.modes.last().map(TabMode::context), Some(Context::Draft));
    }

    #[test]
    fn a_confirmation_passes_nothing_through() {
        for raw in ["cmd+k", "esc", "j", "alt+z"] {
            assert!(!passes_through(Context::Confirm, &chord(raw)));
        }
    }

    #[test]
    fn target_mode_passes_modifier_combos_but_keeps_the_plain_keys() {
        assert!(passes_through(Context::Draft, &chord("cmd+w")));
        assert!(passes_through(Context::Draft, &chord("alt+z")));
        assert!(!passes_through(Context::Draft, &chord("j")));
        assert!(!passes_through(Context::Draft, &chord("esc")));
    }

    #[test]
    fn line_select_mode_claims_its_keys_and_passes_the_rest() {
        assert!(passes_through(Context::Lines, &chord("X")));
        assert!(passes_through(Context::Lines, &chord("cmd+k")));
        // A focused input still keeps the plain keys it is typing.
        assert!(needs_unconsumed(Context::Lines, &chord("j")));
        assert!(!needs_unconsumed(Context::Lines, &chord("cmd+k")));
    }

    #[test]
    fn a_focused_input_keeps_the_plain_keys_it_is_typing() {
        // Plain keys belong to whatever has focus; combos never do.
        assert!(needs_unconsumed(Context::Base, &chord("j")));
        assert!(needs_unconsumed(Context::Base, &chord("esc")));
        assert!(!needs_unconsumed(Context::Base, &chord("cmd+w")));
        assert!(!needs_unconsumed(Context::Base, &chord("alt+z")));
        // Leaving target mode has to work from inside the revset box.
        assert!(needs_unconsumed(Context::Draft, &chord("j")));
        assert!(!needs_unconsumed(Context::Draft, &chord("esc")));
        // An overlay owns its keys outright; its own input is the focused one.
        assert!(!needs_unconsumed(Context::Palette, &chord("esc")));
        assert!(!needs_unconsumed(Context::Find, &chord("enter")));
    }

    /// A command bound to ⌃A must not take it from the field moving its caret.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_selection_in_the_output_keeps_its_copy() {
        assert!(needs_unconsumed(Context::Output, &chord("cmd+c")));
        assert!(!needs_unconsumed(Context::Output, &chord("esc")));
    }

    #[test]
    fn a_focused_input_keeps_its_cocoa_chords() {
        for context in [Context::Base, Context::Palette, Context::Draft] {
            for raw in ["ctrl+a", "ctrl+e", "ctrl+k", "ctrl+n", "ctrl+shift+a"] {
                assert!(needs_unconsumed(context, &chord(raw)), "{raw}");
            }
            assert!(!needs_unconsumed(context, &chord("ctrl+x")));
            assert!(!needs_unconsumed(context, &chord("cmd+a")));
            assert!(!needs_unconsumed(context, &chord("ctrl+alt+a")));
        }
    }
}
