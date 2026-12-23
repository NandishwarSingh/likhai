//! nano's modern keys, on top of the editor's own Mac keys.
//!
//! Bound after the kit's keys: for the same key in the same place the last
//! binding wins, so Ctrl+F finds instead of moving right.

use gpui_kit::component::input;
use gpui_kit::{App, KeyBinding, actions};

actions!(
    likhai,
    [
        /// Saves the file.
        Save,
        /// Saves the file under another name.
        SaveAs,
        /// Closes the tab.
        CloseTab,
        /// Opens a file by name.
        OpenByName,
        /// A new file, chat or terminal, depending on where you are.
        New,
        FindNext,
        FindPrevious,
        /// Starts or ends a selection that the arrow keys extend.
        ToggleMark,
        GoToLine,
        /// Says where the cursor is.
        ShowPosition,
        /// Cuts the whole line when nothing is selected.
        CutLine,
        ToggleTerminal,
        ToggleFiles,
        /// Moves between the chat and the code.
        SwitchPane,
        ToggleChat,
        /// The tasks and agents in place of the chat, again for the chat.
        ToggleAgents,
        /// What the chat changed in the files, again for the code.
        ToggleChanges,
        /// From a task to all of them, and from there to the chat.
        Back,
        /// Puts the selected code, or the whole file, with the next message.
        SendToChat,
        Narrower,
        Wider,
        Shorter,
        Taller,
        NextTab,
        PreviousTab,
        SearchProject,
        /// Every error and warning in the project.
        ShowProblems,
        NextProblem,
        PreviousProblem,
        /// Back to where the last jump to a definition came from.
        GoBack,
        /// Has a model explain the selected code.
        ExplainCode,
        /// Has a model write a better version of the selected code.
        FixCode,
        /// Which model answers.
        ChooseModel,
        ShowKeys,
        NewWindow,
        OpenFolder,
        CloseWindow,
        Quit,
    ]
);

/// Where a key works, for the help screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    Everywhere,
    Chat,
    Code,
    Files,
    Terminal,
    Agents,
    Changes,
    /// What a model said about some code.
    Answer,
    /// A change it wants to make.
    Proposal,
}

/// The few keys worth showing all the time at the bottom of the window.
pub fn short_hints(place: Place) -> &'static [(&'static str, &'static str)] {
    match place {
        Place::Code => &[
            ("^S", "save"),
            ("^F", "find"),
            ("^R", "replace"),
            ("^K", "cut line"),
            ("^A", "mark"),
            ("^J", "line"),
            ("F12", "definition"),
            ("^O", "open"),
            ("^Q", "close"),
            ("Cmd+L", "to chat"),
            ("^]", "chat"),
            ("F1", "all keys"),
        ],
        Place::Chat => &[
            ("Enter", "send"),
            ("Shift+Enter", "new line"),
            ("Esc", "stop"),
            ("Cmd+Shift+A", "attach"),
            ("Cmd+Alt+C", "changes"),
            ("^N", "new chat"),
            ("^PgUp ^PgDn", "switch"),
            ("^O", "open a file"),
            ("^]", "code"),
            ("F1", "all keys"),
        ],
        Place::Files => &[
            ("Enter", "open"),
            ("F2", "rename"),
            ("^N", "new file"),
            ("Delete", "to Trash"),
            ("Cmd+Z", "undo"),
            ("^L", "hide"),
            ("F1", "all keys"),
        ],
        Place::Terminal => &[
            ("^T", "fold"),
            ("^N", "new terminal"),
            ("^PgUp ^PgDn", "switch"),
            ("Cmd+W", "close"),
            ("^]", "code"),
            ("F1", "all keys"),
        ],
        Place::Agents => &[
            ("Esc", "back"),
            ("^PgUp ^PgDn", "switch"),
            ("Up Down", "choose or scroll"),
            ("Enter", "open or send"),
            ("Cmd+Enter", "put in the project"),
            ("^]", "code"),
            ("F1", "all keys"),
        ],
        Place::Changes => &[
            ("Up Down", "choose"),
            ("Enter", "open"),
            ("Delete", "undo"),
            ("Cmd+Z", "take back"),
            ("Space", "fold"),
            ("Tab", "reply or whole chat"),
            ("Esc", "close"),
            ("F1", "all keys"),
        ],
        Place::Answer => &[
            ("Esc", "close"),
            ("Up Down", "scroll"),
            ("Tab", "ask more"),
            ("Cmd+Alt+M", "who answers"),
            ("^]", "code"),
            ("F1", "all keys"),
        ],
        Place::Proposal => &[
            ("Enter", "make the change"),
            ("Esc", "leave it"),
            ("Up Down", "scroll"),
            ("Tab", "say what's wrong"),
            ("Cmd+Alt+M", "who answers"),
            ("F1", "all keys"),
        ],
        Place::Everywhere => &[
            ("^O", "open a file"),
            ("Cmd+Shift+F", "search"),
            ("^L", "files"),
            ("^T", "terminal"),
            ("^]", "code"),
            ("F1", "all keys"),
        ],
    }
}

pub struct Hint {
    pub key: &'static str,
    pub label: &'static str,
    pub place: Place,
}

const fn hint(key: &'static str, label: &'static str, place: Place) -> Hint {
    Hint { key, label, place }
}

/// Every key, as the help screen lists them.
pub const HINTS: &[Hint] = &[
    hint("Ctrl+]", "switch between chat and code", Place::Everywhere),
    hint(
        "Ctrl+N",
        "new file, chat or terminal, depending on where you are",
        Place::Everywhere,
    ),
    hint(
        "Ctrl+PgUp / Ctrl+PgDn",
        "previous / next tab",
        Place::Everywhere,
    ),
    hint("Ctrl+T", "terminal, again folds it", Place::Everywhere),
    hint("Ctrl+L", "files, again hides them", Place::Everywhere),
    hint("Ctrl+O", "open a file by name", Place::Everywhere),
    hint("Cmd+Shift+F", "search the whole project", Place::Everywhere),
    hint("Cmd+Shift+M", "errors and warnings", Place::Everywhere),
    hint("Ctrl+Q", "close the tab", Place::Everywhere),
    hint("Cmd+O", "open a folder in a new window", Place::Everywhere),
    hint("Cmd+Shift+W", "close the window", Place::Everywhere),
    hint("Cmd+Alt+B", "fold the chat", Place::Everywhere),
    hint("Cmd+Alt+A", "agents and tasks", Place::Everywhere),
    hint("Cmd+Alt+C", "what the chat changed", Place::Everywhere),
    hint(
        "Cmd+Alt+arrows",
        "make this pane larger or smaller",
        Place::Everywhere,
    ),
    hint(
        "Cmd+Alt+M",
        "which model answers # commands",
        Place::Everywhere,
    ),
    hint("F1", "every key", Place::Everywhere),
    hint("Enter", "send, Shift+Enter for a new line", Place::Chat),
    hint("Esc", "stop the reply", Place::Chat),
    hint("Cmd+1 to Cmd+9", "answer what the chat asks", Place::Chat),
    hint("Cmd+Shift+A", "attach files", Place::Chat),
    hint("Up", "the last message again", Place::Chat),
    hint("Up / Down", "choose a task or scroll", Place::Agents),
    hint("Enter", "open the task", Place::Agents),
    hint("Backspace", "cancel the task", Place::Agents),
    hint(
        "Cmd+Enter",
        "put a task's changes in, or take them out",
        Place::Agents,
    ),
    hint("Esc", "back to the tasks or the chat", Place::Agents),
    hint("Up / Down", "choose a file or a piece", Place::Changes),
    hint("Delete", "undo the file or the piece", Place::Changes),
    hint("Cmd+Z", "take the last undo back", Place::Changes),
    hint("Enter", "open the file there", Place::Changes),
    hint("Tab", "one reply or the whole chat", Place::Changes),
    hint("Cmd+L", "selected code to the chat", Place::Code),
    hint("Ctrl+S", "save", Place::Code),
    hint("Ctrl+W", "save as", Place::Code),
    hint("Ctrl+Z / Ctrl+Y", "undo / redo", Place::Code),
    hint("Ctrl+X", "cut", Place::Code),
    hint("Ctrl+C", "copy", Place::Code),
    hint("Ctrl+V", "paste", Place::Code),
    hint("Ctrl+K", "cut the line", Place::Code),
    hint(
        "Ctrl+A",
        "mark, then move to select, again to stop",
        Place::Code,
    ),
    hint("Ctrl+F", "find", Place::Code),
    hint("Ctrl+R", "find and replace", Place::Code),
    hint("Ctrl+G / Ctrl+D", "next / previous match", Place::Code),
    hint("Ctrl+J", "go to a line", Place::Code),
    hint("Ctrl+P", "where the cursor is", Place::Code),
    hint("Ctrl+Space", "completions, Tab takes one", Place::Code),
    hint("Cmd+I", "what this is", Place::Code),
    hint("F12", "where it's defined, also Cmd+click", Place::Code),
    hint("Ctrl+-", "back from there", Place::Code),
    hint("F8 / Shift+F8", "next / previous error", Place::Code),
    hint("Cmd+E", "explain the code here", Place::Code),
    hint("Cmd+Shift+E", "fix the code here", Place::Code),
    hint(
        "#explain! #fix! #model!",
        "on a line of their own, then Enter",
        Place::Code,
    ),
];

/// The code editor, and not the other text fields, which share its keys.
const CODE: Option<&str> = Some("Input && mode == editor");
const TEXT: Option<&str> = Some("Input");
/// Keys typed in a terminal belong to the program in it, except the few that
/// move around the window.
const NOT_TERMINAL: Option<&str> = Some("Workspace && !Terminal");

pub fn bind(cx: &mut App) {
    cx.bind_keys([
        // Text editing, also in the chat's message field.
        KeyBinding::new("ctrl-c", input::Copy, TEXT),
        KeyBinding::new("ctrl-x", input::Cut, TEXT),
        KeyBinding::new("ctrl-v", input::Paste, TEXT),
        KeyBinding::new("ctrl-z", input::Undo, TEXT),
        KeyBinding::new("ctrl-y", input::Redo, TEXT),
        // Code only.
        KeyBinding::new("ctrl-f", input::Search, CODE),
        KeyBinding::new("ctrl-b", input::Search, CODE),
        KeyBinding::new("ctrl-r", input::Replace, CODE),
        KeyBinding::new("ctrl-k", CutLine, CODE),
        KeyBinding::new("ctrl-a", ToggleMark, CODE),
        KeyBinding::new("ctrl-g", FindNext, CODE),
        KeyBinding::new("ctrl-d", FindPrevious, CODE),
        KeyBinding::new("ctrl-j", GoToLine, CODE),
        KeyBinding::new("ctrl-p", ShowPosition, CODE),
        KeyBinding::new("ctrl-space", input::ShowCompletions, CODE),
        KeyBinding::new("cmd-i", input::ShowHover, CODE),
        KeyBinding::new("f12", input::GoToDefinition, CODE),
        KeyBinding::new("ctrl--", GoBack, NOT_TERMINAL),
        KeyBinding::new("f8", NextProblem, NOT_TERMINAL),
        KeyBinding::new("shift-f8", PreviousProblem, NOT_TERMINAL),
        KeyBinding::new("cmd-e", ExplainCode, NOT_TERMINAL),
        KeyBinding::new("cmd-shift-e", FixCode, NOT_TERMINAL),
        KeyBinding::new("cmd-alt-m", ChooseModel, Some("Workspace")),
        KeyBinding::new("ctrl-s", Save, NOT_TERMINAL),
        KeyBinding::new("cmd-s", Save, NOT_TERMINAL),
        KeyBinding::new("ctrl-w", SaveAs, NOT_TERMINAL),
        KeyBinding::new("cmd-shift-s", SaveAs, NOT_TERMINAL),
        KeyBinding::new("ctrl-q", CloseTab, NOT_TERMINAL),
        KeyBinding::new("ctrl-o", OpenByName, NOT_TERMINAL),
        KeyBinding::new("ctrl-l", ToggleFiles, NOT_TERMINAL),
        // The window, from anywhere.
        KeyBinding::new("cmd-w", CloseTab, Some("Workspace")),
        KeyBinding::new("cmd-p", OpenByName, Some("Workspace")),
        KeyBinding::new("cmd-b", ToggleFiles, Some("Workspace")),
        KeyBinding::new("cmd-n", New, Some("Workspace")),
        KeyBinding::new("ctrl-n", New, Some("Workspace")),
        KeyBinding::new("ctrl-t", ToggleTerminal, Some("Workspace")),
        KeyBinding::new("ctrl-]", SwitchPane, Some("Workspace")),
        KeyBinding::new("cmd-alt-b", ToggleChat, Some("Workspace")),
        KeyBinding::new("cmd-alt-a", ToggleAgents, Some("Workspace")),
        KeyBinding::new("cmd-alt-c", ToggleChanges, Some("Workspace")),
        KeyBinding::new("escape", Back, Some("Agent || Task || Tasks")),
        KeyBinding::new("cmd-l", SendToChat, NOT_TERMINAL),
        KeyBinding::new("cmd-l", SendToChat, CODE),
        KeyBinding::new("cmd-alt-left", Narrower, Some("Workspace")),
        KeyBinding::new("cmd-alt-right", Wider, Some("Workspace")),
        KeyBinding::new("cmd-alt-down", Shorter, Some("Workspace")),
        KeyBinding::new("cmd-alt-up", Taller, Some("Workspace")),
        KeyBinding::new("ctrl-pagedown", NextTab, Some("Workspace")),
        KeyBinding::new("ctrl-pageup", PreviousTab, Some("Workspace")),
        KeyBinding::new("cmd-shift-]", NextTab, Some("Workspace")),
        KeyBinding::new("cmd-shift-[", PreviousTab, Some("Workspace")),
        KeyBinding::new("cmd-shift-f", SearchProject, Some("Workspace")),
        KeyBinding::new("cmd-shift-m", ShowProblems, Some("Workspace")),
        KeyBinding::new("f1", ShowKeys, Some("Workspace")),
        KeyBinding::new("cmd-o", OpenFolder, None),
        KeyBinding::new("cmd-shift-n", NewWindow, None),
        KeyBinding::new("cmd-shift-w", CloseWindow, None),
        KeyBinding::new("cmd-q", Quit, None),
    ]);
}
