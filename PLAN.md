# likhai: plan

A native Mac code editor in Rust, started from the terminal. The middle of the window is a chat with [agentNet](https://github.com/NandishwarSingh/agentNet), the code it changes sits beside it, and every agent it runs is visible. Finished means a week of real work without opening VS Code. Written 2026-12-24.

Rules for this file:

- It is the source of truth. Every step is also a GitHub issue; after any change here, run the sync and the issues follow. Never change an issue by hand instead of this file.
- A step is done only when its "Done when" holds as written, with the evidence in its status. If it holds only in part, its status says which part.
- Step IDs never change once given. A new step takes the next free number in its phase, wherever it sits in the table; a dropped step stays, marked dropped.
- Anything a step puts on screen is checked twice before it's done: once with the keyboard alone, once with the mouse alone.
- The speed budget below is measured at the end of every phase. A phase over budget isn't finished.

## Speed budget

Measured on an M5 MacBook Air with 16 GB, release build.

| What | Target |
|---|---|
| Cold start to first frame | under 200 ms |
| Key press to finished frame, p99 | under 8 ms |
| Memory with a project open, no chats | under 150 MB |
| Each extra terminal pane, without the program in it | under 20 MB |
| CPU when idle | 0% |

## Decisions

- 2026-12-24: new editor in Rust with a full GUI, started from the terminal. Replaces zig-editor.
- 2026-12-24: the middle of the window is the chat with the changed code beside it, not a plain editor. That's the reason to use it over Zed.
- 2026-12-24: built on GPUI and GPUI Kit. Our own engine would take too long before there's an editor. Both are pinned to exact versions because GPUI is before 1.0.
- 2026-12-24: likhai is native to agentNet. The main chat is our own screen talking to agentNet's boss, with Claude running in the background, never Claude Code's terminal screen.
- 2026-12-24: several chats per project, all sharing the same agentNet workers.
- 2026-12-24: clicking a worker lets you watch it live, talk to it and manage it.
- 2026-12-24: version 1 includes syntax colours, completion and errors, reviewing changes, and # commands.
- 2026-12-24: completion and errors cover TypeScript, React, HTML, CSS, Rust, Java and Python first.
- 2026-12-24: dark and quiet look, sharp corners, one accent colour, with a light theme too.
- 2026-12-24: nano's modern keys, and everything works without a mouse.
- 2026-12-24: Apache-2.0.
- 2026-12-24: full mouse control too. The keyboard still does everything, and now the mouse does as well, so nothing is keyboard only.
- 2026-12-24: agentNet has one boss slot, so likhai starts its own chats with agentNet's tools and instructions instead of going through `agentNet up`.

Not in version 1: extensions, collaboration, a debugger, Windows, Linux.

## Phases

| Phase | Name | When | Starts after | Gate |
|---|---|---|---|---|
| A | Quick tests | 24 to 25 Dec | now | A2 to A5 each pass with the numbers written down, or their fallback is picked and written under Decisions |
| B | The editor | from 28 Dec | A | A real change to likhai is written, saved and committed using only likhai, inside the speed budget |
| C | Chat with agentNet | | B | A working day with 4 chats open, with no agentNet event missed or sent to the wrong chat |
| D | The agents | | C | One task goes from asking for it to a passed check without opening a terminal |
| E | Reviewing changes | | C | Ten real changes reviewed in likhai, with every undone piece leaving the file byte for byte as it was |
| F | Languages | | B | Completion answers within 300 ms at p95 on a warm server, in each language of F4 to F7 |
| G | # commands | | E | #fix, #explain and #model each work on a real file with a free model and with Claude |
| H | Daily use and release | | D, E, F, G | 7 days in a row without opening VS Code |

## Where it stands on 2026-12-24

| Phase | State |
|---|---|
| A | Not started |
| B to H | Not started |

## Phase A: Quick tests (24 to 25 Dec)

| Step | What | Done when | Status | Area | Owner |
|---|---|---|---|---|---|
| A1 | Rust project that opens an empty window | `cargo run` opens a GPUI window, gpui and gpui-component are pinned to exact versions, and CI builds and tests every push | doing | infra | |
| A2 | Try GPUI Kit's editor on a 200,000-line file with nano keys | 1,000 scripted keystrokes give a saved file identical to the expected one, key to finished frame is under 8 ms at p99, and memory stays under 200 MB. If not, we write our own editor view on GPUI | todo | editor | |
| A3 | Draw a terminal pane with libghostty-vt inside GPUI | vim, htop and a Claude session survive resize, scrollback, a 200-line paste and Ctrl+C with nothing garbled. If not, use alacritty_terminal | todo | terminal | |
| A4 | Run agentNet's boss without a terminal, from our own process | A script sends three messages and gets streamed replies, allows one permission and denies another, queues an agentNet task and hears its result, then picks up the same chat after being killed | doing | chat | |
| A5 | Measure start time and idle use | Cold start to first frame is under 200 ms over 20 runs, and CPU is 0% over a quiet minute | todo | speed | |
| A6 | Use the terminal pane and the chat for real | 30 minutes of normal work in both, with every problem listed on this issue | todo | chat, terminal | owner |

## Phase B: The editor (from 28 Dec)

### B.1 Starting it

| Step | What | Done when | Status | Area | Owner |
|---|---|---|---|---|---|
| B1 | `likhai .` opens the folder and gives the prompt back | A second `likhai` uses the running app instead of starting another, and it still works after the app crashed and left its socket behind | todo | cli | |
| B2 | `likhai file:120` and `likhai --wait` | It opens at that line, and `git commit` works with likhai set as git's editor | todo | cli | |

### B.2 The window

| Step | What | Done when | Status | Area | Owner |
|---|---|---|---|---|---|
| B3 | Window layout: chats, agents and files on the left, chat in the middle, code beside it, terminals at the bottom | Every pane can be reached, resized and folded from the keyboard and by dragging or clicking, and the sizes survive a restart | todo | ui | |
| B4 | Dark and light themes, fonts and the one accent colour | Both themes pass 4.5:1 contrast for text, and the look is approved from screenshots | todo | ui | owner |
| B5 | File tree | Opens, creates, renames and moves files to the Trash, hides what .gitignore hides, and shows changes made outside likhai within a second | todo | files | |
| B6 | Tabs that come back | Open files, cursor places and chats return after a restart | todo | files | |

### B.3 Editing

| Step | What | Done when | Status | Area | Owner |
|---|---|---|---|---|---|
| B7 | Nano's modern keys with hints at the bottom | Every key from zig-editor works or has a listed replacement, and F1 shows them all | todo | editor | |
| B8 | Safe saving, also when an agent changes the same file | Saving never leaves a half-written file, and when the file changed on disk you choose between the two versions with nothing lost | todo | editor | |
| B9 | Undo, redo, find and replace | Random edits followed by undoing everything give back the original file, in a test with thousands of rounds | todo | editor | |
| B10 | Open any file by name and search the whole project | On a 50,000-file folder the first results show within 100 ms | todo | files | |
| B11 | Syntax colours | TypeScript, TSX, HTML, CSS, Rust, Java, Python, JSON, Markdown, C, Go and Zig are coloured, and typing stays inside the budget | todo | editor | |
| B12 | Terminal tabs | Several terminals per project open and fold with Ctrl+T, and closing one that's still running something asks first | todo | terminal | |
| B13 | Full mouse control in the code | Click places the cursor, double click takes a word and triple click a line, dragging selects and scrolls past the edge, Shift+click extends, a selection can be dragged to a new place, and right click has cut, copy, paste and the rest | todo | editor, mouse | |
| B14 | Full mouse control in the window | Pane borders drag, tabs drag to reorder and close with a middle click, files drag between folders with undo, files drop in from Finder, and the tree, tabs, chats and agents each have a right-click menu | todo | ui, mouse | |
| B15 | Mouse in the terminal panes | vim and htop get clicks and scrolling, plain output can be selected and copied, Shift+drag selects even when a program wants the mouse, and Cmd+click opens a link or a file at its line | todo | terminal, mouse | |

## Phase C: Chat with agentNet

### C.1 One chat

| Step | What | Done when | Status | Area | Owner |
|---|---|---|---|---|---|
| C1 | Start agentNet's service when it isn't running | Opening a project gives a working chat, and a missing or logged-out agentNet or Claude gives a message that says what to do | todo | chat | |
| C2 | The chat screen | Replies stream in with formatted text and code, commands and edits fold into one line each, and a 2,000-message chat scrolls inside the budget | todo | chat, ui | |
| C3 | Permission requests as cards | Allow, always allow and deny work from the keyboard, and nothing runs before an answer | todo | chat | |
| C4 | Questions with choices | When the boss asks something with options, they show as a list you can pick from or answer in your own words | todo | chat | |
| C5 | Send files, selected code and images, and stop a reply | Each reaches the boss by key, by button and by dragging it into the chat, and stopping halts the work within a second and keeps the chat usable | todo | chat | |
| C6 | Chat history | Old chats are listed per project and carry on where they stopped, also after a restart | todo | chat | |

### C.2 Several chats

| Step | What | Done when | Status | Area | Owner |
|---|---|---|---|---|---|
| C7 | Several chats per project, with names and a dot for the one that needs you | With 4 chats running, the dot shows within a second of a chat finishing or asking | todo | chat, ui | |
| C8 | Mac notification when a chat needs you and likhai is in the background | It says which chat and what it wants, and clicking it opens that chat | todo | chat | |
| C9 | agentNet remembers which chat queued a task | Needs a change in agentNet: events carry the chat that asked, so a result never lands in another chat | todo | agentnet | |

## Phase D: The agents

| Step | What | Done when | Status | Area | Owner |
|---|---|---|---|---|---|
| D1 | List of agents, always visible | Shows each worker's state, model and current task within a second of a change, reading agentNet's database without ever writing to it | todo | agents | |
| D2 | Watch an agent work live | Messages, commands and edits read clearly for both Claude Code and Command Code workers, and an 800 KB log opens within 200 ms | todo | agents | |
| D3 | The task queue | Every task shows its state, worker and check result, and can be cancelled | todo | agents | |
| D4 | Talk to an agent | You can answer its question, send work back with feedback and give it a new task. If it's busy, likhai says the message waits until it finishes | todo | agents | |
| D5 | Add, remove and log in agents | All three work without leaving likhai, with the login in a terminal pane, and removing one asks first | todo | agents | |
| D6 | Pause and resume an agent | Needs a new command in agentNet. A paused worker takes no new tasks and finishes the one it has | todo | agentnet | |
| D7 | Show how much of each agent's limit is used | Claude workers already report it while they run. Command Code workers don't, so agentNet has to read it; until then likhai says it isn't known instead of guessing | todo | agentnet, agents | |

## Phase E: Reviewing changes

| Step | What | Done when | Status | Area | Owner |
|---|---|---|---|---|---|
| E1 | The code beside the chat follows what it changes | The file shows at the changed line within a second, and it stops following once you click into the code | todo | review | |
| E2 | See everything a chat changed as a diff | Shown per message and for the whole chat, including new, deleted and renamed files, without needing git | todo | review | |
| E3 | Keep or undo each piece | Undoing a piece leaves the rest alone, works on a file you've edited since, and can itself be undone | todo | review | |
| E4 | Review what an agent sent back | Its diff, test output and summary show together, with buttons to apply it or send it back | todo | review, agents | |

## Phase F: Languages

| Step | What | Done when | Status | Area | Owner |
|---|---|---|---|---|---|
| F1 | Language server client | A server starts on the first file of its language, restarts after a crash without freezing the window, and stops when its last file closes | todo | languages | |
| F2 | Completion with Tab | The list opens while typing, Tab accepts, and it never blocks a key press | todo | languages | |
| F3 | Errors, hover and go to definition | Errors are underlined and listed, and all three work from the keyboard | todo | languages | |
| F4 | TypeScript, React, HTML and CSS | Works on a real React project, under 300 ms at p95 | todo | languages | |
| F5 | Rust | Works on likhai's own code, under 300 ms at p95 | todo | languages | |
| F6 | Python | Picks the project's virtual environment, under 300 ms at p95. The server still has to be chosen, none is installed yet | todo | languages | |
| F7 | Java | Works on a real project, under 300 ms at p95 once warm. Its server takes about 4 seconds to start, so likhai shows that it's loading | todo | languages | |
| F8 | Say what's missing | When a language server isn't installed, likhai shows the exact command to install it and doesn't nag again | todo | languages | |

## Phase G: # commands

| Step | What | Done when | Status | Area | Owner |
|---|---|---|---|---|---|
| G1 | Typing # commands without getting in the way of normal # | Python comments, Markdown headings, CSS ids and C includes never open the menu by accident, covered by a test file for each | todo | commands | |
| G2 | #explain | Explains the selected code in the side pane and doesn't touch the file | todo | commands | |
| G3 | #fix | Shows its change as a diff first and only edits the file when accepted | todo | commands, review | |
| G4 | #model | Switches between Claude, free OpenRouter models and a local model. Keys live in the Mac's Keychain, and a paid model is never picked by itself | todo | commands | |
| G5 | Clear errors when a model is down or out of quota | Each failure says what happened and offers the next model, and the file is never left half changed | todo | commands | |

## Phase H: Daily use and release

| Step | What | Done when | Status | Area | Owner |
|---|---|---|---|---|---|
| H1 | Never lose unsaved text | After a forced kill in the middle of typing, everything up to the last second comes back | todo | editor | |
| H2 | Speed budget as an automatic check | One command measures every number in the budget and fails when one is over | todo | speed | |
| H3 | Safety pass on agent and terminal output | Text from agents, files and terminals can't run anything, read the clipboard or open a link by itself, with a test for each | todo | security | |
| H4 | Install with one command | It installs and starts on a Mac that has never had Rust on it. Signing needs a paid Apple developer account, so that's a separate decision | todo | infra | owner |
| H5 | README with real screenshots and measured numbers | Everything it claims can be checked by running likhai | todo | docs | |
| H6 | Seven days without VS Code | 7 days in a row, with every reason to open something else filed as an issue | todo | docs | owner |
