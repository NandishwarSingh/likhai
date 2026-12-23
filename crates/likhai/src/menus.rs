//! The menu bar, which also lists the keys.

use gpui_kit::component::input;
use gpui_kit::{App, Menu, MenuItem, OsAction, SystemMenuType};

use crate::keymap::{
    CloseTab, CloseWindow, GoToLine, New, OpenByName, OpenFolder, Quit, Save, SaveAs,
    SearchProject, SendToChat, ShowKeys, SwitchPane, ToggleAgents, ToggleChat, ToggleFiles,
    ToggleTerminal,
};

pub fn install(cx: &App) {
    let menu = |name: &'static str, items: Vec<MenuItem>| Menu::new(name).items(items);
    let line = MenuItem::separator;
    cx.set_menus([
        menu(
            "likhai",
            vec![
                MenuItem::os_submenu("Services", SystemMenuType::Services),
                line(),
                MenuItem::action("Quit likhai", Quit),
            ],
        ),
        menu(
            "File",
            vec![
                MenuItem::action("New", New),
                MenuItem::action("Open Folder…", OpenFolder),
                MenuItem::action("Open by Name", OpenByName),
                line(),
                MenuItem::action("Save", Save),
                MenuItem::action("Save As…", SaveAs),
                line(),
                MenuItem::action("Close Tab", CloseTab),
                MenuItem::action("Close Window", CloseWindow),
            ],
        ),
        menu(
            "Edit",
            vec![
                MenuItem::os_action("Undo", input::Undo, OsAction::Undo),
                MenuItem::os_action("Redo", input::Redo, OsAction::Redo),
                line(),
                MenuItem::os_action("Cut", input::Cut, OsAction::Cut),
                MenuItem::os_action("Copy", input::Copy, OsAction::Copy),
                MenuItem::os_action("Paste", input::Paste, OsAction::Paste),
                MenuItem::os_action("Select All", input::SelectAll, OsAction::SelectAll),
                line(),
                MenuItem::action("Find", input::Search),
                MenuItem::action("Search the Project", SearchProject),
                MenuItem::action("Go to Line", GoToLine),
            ],
        ),
        menu(
            "View",
            vec![
                MenuItem::action("Files", ToggleFiles),
                MenuItem::action("Chat", ToggleChat),
                MenuItem::action("Agents and Tasks", ToggleAgents),
                MenuItem::action("Terminal", ToggleTerminal),
                line(),
                MenuItem::action("Switch Between Chat and Code", SwitchPane),
                MenuItem::action("Send the Code to the Chat", SendToChat),
            ],
        ),
        menu("Help", vec![MenuItem::action("Keys", ShowKeys)]),
    ]);
}
