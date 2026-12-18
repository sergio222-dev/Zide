//! Search Everywhere prototype: double-Shift popup with file and text search over a real project.
//!
//! `zide-ui [root]` indexes `root` (default: the current directory) in the background;
//! the window shows up before the index is ready (ADR-009). Tab switches between the Files and
//! Text tabs. Timings go to stderr.

use std::{
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

mod agent_settings;
mod ai;
mod branches;
mod changed_files;
mod chat;
mod commit;
mod completion;
mod conflicts;
mod definition;
mod diff_view;
mod file_icon;
mod fileops;
mod fonts;
mod git_state;
mod gitlog;
mod gitop;
mod indent;
mod layout;
mod markdown;
mod merge_editor;
mod meter;
mod minimap;
mod nav;
mod overlay;
mod projects;
mod push;
mod rows;
mod session;
mod settings;
mod sound;
mod stash_tab;
mod statusbar;
mod sticky;
mod theme;
mod tree_ops;
mod usages;
mod viewer;
mod welcome;
mod which_key;

use git_state::GitState;
use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::component::IndexPath;
use gpui_kit::component::WindowExt;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::command::{Command, CommandItem, CommandState};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::tag::Tag;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;
use overlay::Overlay;
use viewer::{Effect, FindStatus, FormatRequest, HighlightKey, Viewer};
use welcome::{OpenProject, Welcome};
use zide_core::{Change, DoubleShiftDetector, ProjectWatcher, Scan, scan_project, watch_project};
use zide_index::FileIndex;
use zide_lsp::{Client, CompletionTrigger, Error as LspError, server_for};
use zide_search::{
    ActionHit, ActionText, FileHit, FileQuery, TextHit, TextQuery, TextSearchError, search_actions,
    search_files, search_files_with_recent, search_text,
};
use zide_stubs::{StubCache, StubKind, StubStore, SymbolHit, search_symbols};
use zide_text::{FindQuery, Revision};
use zide_tree::{Outcome as TreeOutcome, Tree};

actions!(
    zide,
    [
        SwitchTab,
        ToggleRegex,
        ToggleCase,
        ToggleWord,
        FindInFile,
        ReplaceInFile,
        ReplaceAll,
        FindNext,
        FindPrevious,
        GoToFile,
        GoToSymbol,
        FindAction,
        FindInFiles,
        RecentFiles,
        ToggleProjectTree,
        RevealOpenFile,
        AddToGit,
        ToggleClaudeChat,
        ToggleGitLog,
        ToggleCommitPanel,
        CommitNow,
        ToggleMarkdownPreview,
        NavigateBack,
        NavigateForward,
        FindUsages,
        GoToDefinition,
        SwitchBranch,
        PushCommits,
        PullBranch,
        MergeBranch,
        RebaseBranch,
        ReformatCode,
        ExtendSelection,
        FocusTree,
        FocusEditor,
        ShrinkSelection,
        NextMethod,
        CollapseRegion,
        ExpandRegion,
        CollapseAll,
        ExpandAll,
        PreviousMethod,
    ]
);

/// Text search toggles, like IntelliJ's Regex / Match Case / Words buttons.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct TextOptions {
    regex: bool,
    case_sensitive: bool,
    whole_word: bool,
}

/// GitHub repository releases are published to.
const UPDATE_REPO: &str = "sergio222-dev/Zide";
/// How often a running Zide looks for a newer release.
const UPDATE_INTERVAL: Duration = Duration::from_secs(60 * 60);
const MAX_FILE_RESULTS: usize = 200;
const MAX_SYMBOL_RESULTS: usize = 200;
const MAX_RECENT: usize = 50;
/// Height of a row of the project tree, in pixels.
const TREE_ROW_HEIGHT: f32 = 22.;
/// The width of the project tree panel.
const TREE_WIDTH: f32 = 260.;
const MAX_TEXT_RESULTS: usize = 1000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Files,
    Symbols,
    Text,
    Actions,
    /// Files opened in this session (Ctrl+E); not part of the Tab cycle.
    Recent,
    /// Projects opened before, from the Actions tab; not part of the Tab cycle.
    Projects,
    /// The color themes, from the Actions tab (the Theme command); not part of the Tab cycle.
    Themes,
}

impl Tab {
    fn next(self) -> Self {
        match self {
            Tab::Files => Tab::Symbols,
            Tab::Symbols => Tab::Text,
            Tab::Text => Tab::Actions,
            Tab::Actions | Tab::Recent | Tab::Projects | Tab::Themes => Tab::Files,
        }
    }
}

/// A command of the IDE (ADR-011): searched by name and synonyms, run from the Actions tab.
struct ActionDef {
    name: &'static str,
    synonyms: &'static [&'static str],
    /// The GPUI action behind the command, when it has one: its keymap binding is shown.
    action: Option<Box<dyn Action>>,
    /// Commands that act on the popup itself keep it open; the others close it first.
    closes_popup: bool,
    /// For a setting that is switched on and off: whether it is on. The row shows it, and
    /// running the command flips it.
    state: Option<fn(&Workspace) -> bool>,
    /// Offered only while git reports conflicts.
    only_when_conflicted: bool,
    run: fn(&mut Workspace, &mut Window, &mut Context<Workspace>),
}

fn action_registry() -> Vec<ActionDef> {
    vec![
        ActionDef {
            name: "Go to File",
            synonyms: &["find files", "open file"],
            action: Some(Box::new(GoToFile)),
            closes_popup: false,
            only_when_conflicted: false,
            state: None,
            run: |ws, _, cx| ws.show_tab(Tab::Files, cx),
        },
        ActionDef {
            name: "Reformat Code",
            synonyms: &["format", "beautify", "prettify", "indent"],
            action: Some(Box::new(ReformatCode)),
            closes_popup: true,
            only_when_conflicted: false,
            state: None,
            run: |ws, _, cx| ws.reformat(cx),
        },
        ActionDef {
            name: "Go to Definition",
            synonyms: &["declaration", "gd", "jump to definition", "goto definition"],
            action: Some(Box::new(GoToDefinition)),
            closes_popup: true,
            only_when_conflicted: false,
            state: None,
            run: |ws, _, cx| ws.go_to_definition(cx),
        },
        ActionDef {
            name: "Push Commits",
            synonyms: &["push", "publish", "git", "outgoing", "upload"],
            action: Some(Box::new(PushCommits)),
            closes_popup: true,
            only_when_conflicted: false,
            state: None,
            run: |ws, window, cx| ws.toggle_push(window, cx),
        },
        ActionDef {
            name: "Pull",
            synonyms: &["pull", "update", "fetch", "git", "download", "incoming"],
            action: Some(Box::new(PullBranch)),
            closes_popup: true,
            only_when_conflicted: false,
            state: None,
            run: |ws, window, cx| ws.toggle_git_op(zide_git::Op::Pull, window, cx),
        },
        ActionDef {
            name: "Merge",
            synonyms: &["merge", "git", "combine", "integrate"],
            action: Some(Box::new(MergeBranch)),
            closes_popup: true,
            only_when_conflicted: false,
            state: None,
            run: |ws, window, cx| ws.toggle_git_op(zide_git::Op::Merge, window, cx),
        },
        ActionDef {
            name: "Rebase",
            synonyms: &["rebase", "git", "replay", "onto"],
            action: Some(Box::new(RebaseBranch)),
            closes_popup: true,
            only_when_conflicted: false,
            state: None,
            run: |ws, window, cx| ws.toggle_git_op(zide_git::Op::Rebase, window, cx),
        },
        ActionDef {
            name: "Stash Changes",
            synonyms: &["stash", "shelve", "save changes", "set aside", "git"],
            action: None,
            closes_popup: true,
            only_when_conflicted: false,
            state: None,
            run: |ws, window, cx| ws.stash_changes(window, cx),
        },
        ActionDef {
            name: "Switch Branch",
            synonyms: &["branches", "checkout", "git", "change branch"],
            action: Some(Box::new(SwitchBranch)),
            closes_popup: true,
            only_when_conflicted: false,
            state: None,
            run: |ws, window, cx| ws.open_branches(window, cx),
        },
        ActionDef {
            name: "Find Usages",
            synonyms: &["references", "occurrences", "where used"],
            action: Some(Box::new(FindUsages)),
            closes_popup: false,
            only_when_conflicted: false,
            state: None,
            run: |ws, window, cx| ws.find_usages(window, cx),
        },
        ActionDef {
            name: "Toggle Project Tree",
            synonyms: &["file explorer", "project view", "sidebar"],
            action: Some(Box::new(ToggleProjectTree)),
            closes_popup: true,
            only_when_conflicted: false,
            state: None,
            run: |ws, window, cx| ws.toggle_tree(window, cx),
        },
        ActionDef {
            name: "Toggle Commit Panel",
            synonyms: &["commit", "git", "changes", "stage"],
            action: Some(Box::new(ToggleCommitPanel)),
            closes_popup: true,
            only_when_conflicted: false,
            state: None,
            run: |ws, window, cx| ws.toggle_commit(window, cx),
        },
        ActionDef {
            name: "Select Opened File in Project Tree",
            synonyms: &["reveal", "locate", "scroll to file", "show in tree"],
            action: Some(Box::new(RevealOpenFile)),
            closes_popup: true,
            only_when_conflicted: false,
            state: None,
            run: |ws, _, cx| ws.reveal_open_file(cx),
        },
        ActionDef {
            name: "Fetch",
            synonyms: &[
                "update branches",
                "refresh branches",
                "remote",
                "tags",
                "git fetch",
            ],
            action: None,
            closes_popup: true,
            only_when_conflicted: false,
            state: None,
            run: |ws, _, cx| ws.fetch(cx),
        },
        ActionDef {
            name: "Resolve Conflicts",
            synonyms: &[
                "merge",
                "conflict",
                "conflicts",
                "rebase",
                "theirs",
                "yours",
            ],
            action: None,
            closes_popup: true,
            only_when_conflicted: true,
            state: None,
            run: |ws, window, cx| ws.open_conflicts(window, cx),
        },
        ActionDef {
            name: "Add to Git",
            synonyms: &["track", "stage", "git add", "vcs"],
            action: Some(Box::new(AddToGit)),
            closes_popup: true,
            only_when_conflicted: false,
            state: None,
            run: |ws, _, cx| ws.add_to_git(cx),
        },
        ActionDef {
            name: "Open Git Log",
            synonyms: &["git", "log", "history", "commits", "graph"],
            action: Some(Box::new(ToggleGitLog)),
            closes_popup: true,
            only_when_conflicted: false,
            state: None,
            run: |ws, window, cx| ws.open_git_log(window, cx),
        },
        ActionDef {
            name: "Open Claude Chat",
            synonyms: &["claude", "ai", "assistant", "chat"],
            action: Some(Box::new(ToggleClaudeChat)),
            closes_popup: true,
            only_when_conflicted: false,
            state: None,
            run: |ws, window, cx| ws.open_claude(window, cx),
        },
        ActionDef {
            name: "Claude: Resume Session",
            synonyms: &["claude", "history", "sessions", "continue", "resume"],
            action: None,
            closes_popup: true,
            only_when_conflicted: false,
            state: None,
            run: |ws, window, cx| ws.claude_history(window, cx),
        },
        ActionDef {
            name: "Claude: Bare Mode",
            synonyms: &["claude", "test", "minimal", "cheap", "bare"],
            action: None,
            closes_popup: false,
            only_when_conflicted: false,
            state: Some(|ws| ws.claude_bare),
            run: |ws, _, cx| ws.toggle_claude_bare(cx),
        },
        ActionDef {
            name: "Claude: Confirm Before Stopping",
            synonyms: &["claude", "escape", "stop", "cancel", "interrupt"],
            action: None,
            closes_popup: false,
            only_when_conflicted: false,
            state: Some(|_| settings::confirm_stop()),
            run: |ws, _, cx| ws.toggle_confirm_stop(cx),
        },
        ActionDef {
            name: "Claude: New Chat",
            synonyms: &["claude", "new", "clear", "session"],
            action: None,
            closes_popup: true,
            only_when_conflicted: false,
            state: None,
            run: |ws, window, cx| ws.claude_new(window, cx),
        },
        ActionDef {
            name: "Toggle Markdown Preview",
            synonyms: &["markdown", "md", "render"],
            action: Some(Box::new(ToggleMarkdownPreview)),
            closes_popup: true,
            only_when_conflicted: false,
            state: None,
            run: |ws, _, cx| ws.toggle_md_preview(cx),
        },
        ActionDef {
            name: "Navigate Back",
            synonyms: &["previous location", "go back", "history"],
            action: Some(Box::new(NavigateBack)),
            closes_popup: true,
            only_when_conflicted: false,
            state: None,
            run: |ws, _, cx| ws.navigate(true, cx),
        },
        ActionDef {
            name: "Navigate Forward",
            synonyms: &["next location", "go forward", "history"],
            action: Some(Box::new(NavigateForward)),
            closes_popup: true,
            only_when_conflicted: false,
            state: None,
            run: |ws, _, cx| ws.navigate(false, cx),
        },
        ActionDef {
            name: "Recent Files",
            synonyms: &["recent", "history", "switcher"],
            action: Some(Box::new(RecentFiles)),
            closes_popup: false,
            only_when_conflicted: false,
            state: None,
            run: |ws, _, cx| ws.show_tab(Tab::Recent, cx),
        },
        ActionDef {
            name: "Go to Symbol",
            synonyms: &["symbols", "function", "class", "method"],
            action: Some(Box::new(GoToSymbol)),
            closes_popup: false,
            only_when_conflicted: false,
            state: None,
            run: |ws, _, cx| ws.show_tab(Tab::Symbols, cx),
        },
        ActionDef {
            name: "Find Action",
            synonyms: &["commands", "actions"],
            action: Some(Box::new(FindAction)),
            closes_popup: false,
            only_when_conflicted: false,
            state: None,
            run: |ws, _, cx| ws.show_tab(Tab::Actions, cx),
        },
        ActionDef {
            name: "Find in File",
            synonyms: &["search in file", "find in editor"],
            action: Some(Box::new(FindInFile)),
            closes_popup: true,
            only_when_conflicted: false,
            state: None,
            run: |ws, window, cx| ws.open_find(false, window, cx),
        },
        ActionDef {
            name: "Replace in File",
            synonyms: &["find and replace", "substitute"],
            action: Some(Box::new(ReplaceInFile)),
            closes_popup: true,
            only_when_conflicted: false,
            state: None,
            run: |ws, window, cx| ws.open_find(true, window, cx),
        },
        ActionDef {
            name: "Find in Files",
            synonyms: &["grep", "ripgrep", "search text"],
            action: Some(Box::new(FindInFiles)),
            closes_popup: false,
            only_when_conflicted: false,
            state: None,
            run: |ws, _, cx| ws.show_tab(Tab::Text, cx),
        },
        ActionDef {
            name: "Switch Tab",
            synonyms: &["next tab"],
            action: Some(Box::new(SwitchTab)),
            closes_popup: false,
            only_when_conflicted: false,
            state: None,
            run: |ws, _, cx| ws.switch_tab(cx),
        },
        ActionDef {
            name: "Toggle Regex",
            synonyms: &["regular expression"],
            action: Some(Box::new(ToggleRegex)),
            closes_popup: false,
            only_when_conflicted: false,
            state: None,
            run: |ws, _, cx| ws.toggle_text_option(|o| o.regex = !o.regex, cx),
        },
        ActionDef {
            name: "Toggle Match Case",
            synonyms: &["case sensitive"],
            action: Some(Box::new(ToggleCase)),
            closes_popup: false,
            only_when_conflicted: false,
            state: None,
            run: |ws, _, cx| ws.toggle_text_option(|o| o.case_sensitive = !o.case_sensitive, cx),
        },
        ActionDef {
            name: "Toggle Whole Word",
            synonyms: &["words"],
            action: Some(Box::new(ToggleWord)),
            closes_popup: false,
            only_when_conflicted: false,
            state: None,
            run: |ws, _, cx| ws.toggle_text_option(|o| o.whole_word = !o.whole_word, cx),
        },
        ActionDef {
            name: "Reload Project",
            synonyms: &["rescan", "refresh", "reindex"],
            action: None,
            closes_popup: true,
            only_when_conflicted: false,
            state: None,
            run: |ws, _, cx| ws.rescan(cx),
        },
        ActionDef {
            name: "Configure Agent",
            synonyms: &["claude command", "sandbox", "agent servers", "settings"],
            action: None,
            closes_popup: true,
            only_when_conflicted: false,
            state: None,
            run: |ws, window, cx| ws.configure_agent(window, cx),
        },
        ActionDef {
            name: "Fonts",
            synonyms: &[
                "font family",
                "typeface",
                "editor font",
                "ui font",
                "settings",
            ],
            action: None,
            closes_popup: true,
            only_when_conflicted: false,
            state: None,
            run: |ws, window, cx| ws.configure_fonts(window, cx),
        },
        ActionDef {
            name: "Update Zide",
            synonyms: &["upgrade", "check for updates", "new version"],
            action: None,
            closes_popup: true,
            only_when_conflicted: false,
            state: None,
            run: |_, _, cx| cx.emit(UpdateRequested),
        },
        ActionDef {
            name: "Open",
            synonyms: &["open project", "open folder", "switch project"],
            action: None,
            closes_popup: true,
            only_when_conflicted: false,
            state: None,
            run: |_, _, cx| cx.emit(OpenRequested),
        },
        ActionDef {
            name: "Recent Projects",
            synonyms: &["open recent", "switch project", "projects", "history"],
            action: None,
            closes_popup: false,
            only_when_conflicted: false,
            state: None,
            run: |ws, _, cx| ws.show_tab(Tab::Projects, cx),
        },
        ActionDef {
            name: "Theme",
            synonyms: &[
                "color scheme",
                "colors",
                "colour",
                "dark",
                "light",
                "appearance",
                "themes",
            ],
            action: None,
            closes_popup: false,
            only_when_conflicted: false,
            state: None,
            run: |ws, _, cx| ws.show_tab(Tab::Themes, cx),
        },
        ActionDef {
            name: "Close Project",
            synonyms: &[
                "close folder",
                "welcome",
                "dashboard",
                "home",
                "start screen",
            ],
            action: None,
            closes_popup: true,
            only_when_conflicted: false,
            state: None,
            run: |_, _, cx| cx.emit(CloseRequested),
        },
        ActionDef {
            name: "Quit",
            synonyms: &["exit", "close ide"],
            action: None,
            closes_popup: true,
            only_when_conflicted: false,
            state: None,
            run: |_, _, cx| cx.quit(),
        },
        ActionDef {
            name: "Show Minimap",
            synonyms: &["minimap", "overview", "map", "hide minimap"],
            action: None,
            closes_popup: false,
            only_when_conflicted: false,
            state: Some(|ws| ws.minimap),
            run: |ws, _, cx| ws.toggle_minimap(cx),
        },
        ActionDef {
            name: "Show Ignored Files",
            synonyms: &[
                "hidden",
                "gitignore",
                "ignored",
                "dotfiles",
                "tree",
                "files",
            ],
            action: None,
            closes_popup: false,
            only_when_conflicted: false,
            state: Some(|ws| ws.show_ignored),
            run: |ws, _, cx| ws.toggle_show_ignored(cx),
        },
    ]
}

/// What Find Action searches: the name and synonyms of each command of `registry`.
fn action_texts(registry: &[ActionDef]) -> Vec<ActionText> {
    registry
        .iter()
        .map(|def| ActionText {
            name: def.name.to_string(),
            synonyms: def.synonyms.iter().map(|s| s.to_string()).collect(),
        })
        .collect()
}

/// The find / replace bar of the editor (not a popup: it lives in the window layout).
struct FindPanel {
    find: Entity<InputState>,
    replace: Entity<InputState>,
    show_replace: bool,
    options: TextOptions,
    _subscriptions: Vec<Subscription>,
}

/// What the background text search tells the UI.
enum TextMessage {
    Hits(Vec<TextHit>),
    Done(Result<usize, TextSearchError>),
}

struct Popup {
    input: Entity<InputState>,
    query: String,
    tab: Tab,
    files: Arc<Vec<FileHit>>,
    text: Arc<Vec<TextHit>>,
    text_status: String,
    /// Where the Text rows came from, beside the count (e.g. a language server).
    note: String,
    actions: Arc<Vec<ActionHit>>,
    /// The Projects rows: the projects opened before that match the query.
    projects: Arc<Vec<PathBuf>>,
    /// The Themes rows: the themes whose name matches the query.
    themes: Arc<Vec<&'static theme::Theme>>,
    /// While the Themes tab shows the selected theme: the one to go back to.
    preview: ThemePreview,
    /// Draws the Actions rows; the query, matching and selection stay Zide's.
    commands: Entity<CommandState>,
    symbols: Arc<Vec<SymbolHit>>,
    options: TextOptions,
    selected: usize,
    /// Text tab filters: file mask (`*.rs`) and directory (`crates/ui`).
    mask_input: Entity<InputState>,
    dir_input: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

impl Popup {
    fn len(&self) -> usize {
        match self.tab {
            Tab::Files => self.files.len(),
            Tab::Symbols => self.symbols.len(),
            Tab::Text => self.text.len(),
            Tab::Actions => self.actions.len(),
            Tab::Recent => self.files.len(),
            Tab::Projects => self.projects.len(),
            Tab::Themes => self.themes.len(),
        }
    }

    fn select(&mut self, row: usize) {
        self.selected = row;
    }

    fn move_selection(&mut self, delta: isize) {
        let last = self.len().saturating_sub(1);
        self.select(self.selected.saturating_add_signed(delta).min(last));
    }
}

/// What is known of the language server of a language.
enum LspState {
    Starting,
    Ready(Arc<Client>),
    /// It could not run (not installed, crashed on startup): the reason, to show once.
    Unavailable(String),
}

/// What the Markdown preview shows and where it was last scrolled to.
struct MdPreview {
    state: Entity<markdown::TextViewState>,
    /// The file and revision whose text `state` holds.
    path: String,
    revision: Revision,
    /// The editor's first visible line when the preview was last scrolled to follow it.
    synced_top: Option<usize>,
}

/// The user asked for "Update Zide"; the [`Shell`] owns updates, so the workspace only asks.
struct UpdateRequested;

impl EventEmitter<UpdateRequested> for Workspace {}

/// The user asked for "Open": the [`Shell`] asks for a folder and swaps the project in.
struct OpenRequested;

impl EventEmitter<OpenRequested> for Workspace {}

/// The user asked for "Close Project": the [`Shell`] goes back to the welcome screen.
struct CloseRequested;

impl EventEmitter<CloseRequested> for Workspace {}

/// The user chose a project from "Recent Projects": the [`Shell`] swaps it in.
struct ProjectRequested(PathBuf);

impl EventEmitter<ProjectRequested> for Workspace {}

/// What fills the area under the toolbar: the editor (with the tree and the commit panel beside
/// it), or the chat or the git log covering it. One at a time.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Center {
    Editor,
    Chat,
    Log,
}

struct Workspace {
    focus: FocusHandle,
    /// Editor font size, changed with Ctrl+wheel and shared by every file.
    font_size: f32,
    /// Whether the editor shows the minimap.
    minimap: bool,
    /// Whether the tree and the searches list what git ignores.
    show_ignored: bool,
    /// When the last Space was pressed in Normal mode: two in a row open the popup.
    last_space: Option<Instant>,
    /// The keymap group of the half-typed Vim command the key hints panel is for, and whether
    /// its delay is over (see [`which_key::DELAY`]).
    which_key: Option<(Vec<zide_vim::Key>, bool)>,
    /// The diff of a commit panel file is on screen, in a dialog.
    diff_open: bool,
    /// The frame-rate overlay, when started with `ZIDE_FPS=1`.
    meter: Option<meter::FrameMeter>,
    /// The project tree on the left.
    tree: Tree,
    tree_visible: bool,
    /// The Claude chat, created the first time it is opened.
    claude: Option<Entity<chat::Chats>>,
    /// Whether a supported `claude` is installed, once known.
    claude_installed: bool,
    /// Whether the editor, the chat or the git log fills the area.
    center: Center,
    /// The git log tab, created the first time it is opened.
    log: Option<Entity<gitlog::LogPanel>>,
    /// What was last written as the layout, to write it only when it changes.
    saved_layout: Option<session::Layout>,
    commit: Option<commit::CommitPanel>,
    commit_open: bool,
    /// What git says of each changed file, for the colors of the project tree.
    /// The entry the tree copied (`y`), for `p`.
    tree_clipboard: Option<String>,
    /// A path the next scan selects in the tree (the one just moved or pasted).
    tree_reveal: Option<String>,
    /// The checked-out branch and the state of each changed file.
    git: GitState,
    /// Chats started from now on run `claude` with none of the user's configuration, which
    /// makes a test turn cheap; see `zide_claude::Options::minimal`.
    claude_bare: bool,
    /// Sees the chat's keys before the input box turns them into its own actions.
    _claude_keys: Subscription,
    /// The git dialog floating over the workspace, if any.
    overlay: Overlay,
    /// The rendered Markdown beside the editor (Ctrl+Shift+M), for `.md` files.
    md_preview: bool,
    md: Option<MdPreview>,
    /// Where the cursor was before each jump, for the mouse's back and forward buttons.
    nav: nav::NavHistory,
    /// Keys go to the tree instead of the editor.
    tree_focused: bool,
    /// A `g` was typed in the tree (`gg` goes to the top).
    tree_g: bool,
    /// The file and word whose usages were last asked of a language server.
    highlight_requested: Option<(String, HighlightKey)>,
    /// Set to give up on the completion asked last, once typing made it stale.
    completion_asked: Option<Arc<AtomicBool>>,
    /// The local model that suggests ghost text, and its indicator.
    ai: ai::Ai,
    /// The same for the signature of the call being typed.
    signature_asked: Option<Arc<AtomicBool>>,
    /// And for the documentation of the selected completion item.
    resolve_asked: Option<Arc<AtomicBool>>,
    tree_scroll: UniformListScrollHandle,
    /// Language servers by `ServerSpec::name`, started the first time they are needed.
    lsp: std::collections::HashMap<&'static str, LspState>,
    root: PathBuf,
    /// `None` while the project is still being scanned.
    index: Option<Arc<FileIndex>>,
    popup: Option<Popup>,
    viewer: Option<Viewer>,
    /// Files opened earlier in the session, with their cursor, undo history and search.
    parked: std::collections::HashMap<String, Viewer>,
    /// The find / replace panel above the editor.
    find: Option<FindPanel>,
    /// Bumped on every search; results of an older search are dropped.
    search_generation: u64,
    cancel_search: Option<Arc<AtomicBool>>,
    /// Files opened from the popup (indices into `index`), most recent first.
    recent: Vec<usize>,
    /// Bumped on every scan; the result of an older scan is dropped.
    scan_generation: u64,
    changes_tx: async_channel::Sender<Change>,
    /// A language server published diagnostics (one pending wake-up is enough).
    diagnostics_tx: async_channel::Sender<()>,
    /// The file and text revision the language server was last sent, to diagnose.
    diagnosed: Option<(String, Revision)>,
    /// Bumped on every symbol indexing; the result of an older one is dropped.
    symbols_generation: u64,
    /// Set to stop the symbol indexing in progress when a newer one starts: a burst of file
    /// changes would otherwise run as many full indexings at once, each with its own copy of
    /// every symbol, and the allocator keeps that peak long after they end.
    symbols_cancel: Arc<AtomicBool>,
    /// The last store an indexing finished, whose stubs the next one reuses even while
    /// `symbols` is `None` (after a rescan, or when a newer indexing cancelled the previous).
    stub_source: Option<Arc<StubStore>>,
    _watcher: Option<ProjectWatcher>,
    /// `None` until the symbols of the current index are parsed.
    symbols: Option<Arc<StubStore>>,
    registry: std::rc::Rc<Vec<ActionDef>>,
    action_texts: Vec<ActionText>,
    /// Where notifications are shown.
    window: AnyWindowHandle,
    /// What runs in the background, oldest first; the status bar shows a loader for the last.
    busy: Vec<&'static str>,
}

impl Workspace {
    fn new(root: PathBuf, window: &Window, cx: &mut Context<Self>) -> Self {
        // file-system changes arrive on a watcher thread; a foreground task reacts to them
        let (changes_tx, changes_rx) = async_channel::unbounded::<Change>();
        Self::check_claude(cx);
        // the branch moves with commits, checkouts and fetches, none of which the watcher reports
        let git_root = root.clone();
        cx.spawn(async move |this, cx| {
            loop {
                let root = git_root.clone();
                let status = cx
                    .background_executor()
                    .spawn(async move { zide_git::branch_status(&root) })
                    .await;
                let updated = this.update(cx, |this, cx| {
                    if this.git.set_branch(status) {
                        cx.notify();
                    }
                });
                if updated.is_err() {
                    break;
                }
                cx.background_executor().timer(Duration::from_secs(5)).await;
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            while let Ok(change) = changes_rx.recv().await {
                let reacted = this.update(cx, |this, cx| {
                    this.reload_open_file(cx); // an editor that saves by renaming reports Files
                    match change {
                        Change::Files => this.rescan(cx),
                        // same file list: the symbol indices stay valid and unchanged files are reused
                        Change::Contents => {
                            let previous = this.symbols.clone();
                            this.index_symbols(previous, cx);
                            this.refresh_commit(cx);
                        }
                    }
                });
                if reacted.is_err() {
                    break;
                }
            }
        })
        .detach();

        let (diagnostics_tx, diagnostics_rx) = async_channel::bounded::<()>(1);
        cx.spawn(async move |this, cx| {
            while diagnostics_rx.recv().await.is_ok() {
                if this
                    .update(cx, |this, cx| this.apply_diagnostics(cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();

        let registry = action_registry();
        // The input box binds the arrows, Tab and Ctrl+V to actions, and actions run before
        // the key listeners, so only an interceptor sees those keys first.
        let this = cx.weak_entity();
        let claude_keys = cx.intercept_keystrokes(move |event, window, cx| {
            this.update(cx, |this, cx| {
                // the popups and dialogs over the chat own the keys (Esc closes them, not the chat)
                if this.center == Center::Chat
                    && this.popup.is_none()
                    && !this.overlay.is_open()
                    && !window.has_active_dialog(cx)
                {
                    this.claude_key(&event.keystroke, window, cx);
                }
            })
            .ok();
        });
        let mut workspace = Self {
            _claude_keys: claude_keys,
            focus: cx.focus_handle(),
            font_size: viewer::DEFAULT_FONT_SIZE,
            minimap: true,
            show_ignored: false,
            last_space: None,
            which_key: None,
            diff_open: false,
            meter: meter::FrameMeter::from_env(),
            tree: Tree::new(),
            tree_visible: false,
            claude: None,
            claude_installed: false,
            claude_bare: false,
            center: Center::Editor,
            log: None,
            saved_layout: None,
            commit: None,
            commit_open: false,
            tree_clipboard: None,
            tree_reveal: None,
            git: GitState::default(),
            overlay: Overlay::None,
            md_preview: false,
            md: None,
            nav: nav::NavHistory::default(),
            tree_focused: false,
            tree_g: false,
            highlight_requested: None,
            completion_asked: None,
            ai: ai::Ai::default(),
            signature_asked: None,
            resolve_asked: None,
            tree_scroll: UniformListScrollHandle::new(),
            lsp: std::collections::HashMap::new(),
            root,
            index: None,
            popup: None,
            viewer: None,
            parked: std::collections::HashMap::new(),
            find: None,
            search_generation: 0,
            cancel_search: None,
            recent: Vec::new(),
            scan_generation: 0,
            changes_tx,
            diagnostics_tx,
            diagnosed: None,
            symbols_generation: 0,
            symbols_cancel: Arc::default(),
            stub_source: None,
            _watcher: None,
            symbols: None,
            action_texts: action_texts(&registry),
            registry: std::rc::Rc::new(registry),
            window: window.window_handle(),
            busy: Vec::new(),
        };
        workspace.show_ignored = session::show_ignored(&workspace.root).unwrap_or(false);
        workspace.rescan(cx);
        workspace.minimap = session::minimap(&workspace.root).unwrap_or(true);
        if let Some(size) = session::font_size(&workspace.root) {
            workspace.font_size = size.clamp(viewer::MIN_FONT_SIZE, viewer::MAX_FONT_SIZE);
        }
        if let Some(last) = session::last_file(&workspace.root) {
            workspace.open_file(&last, None, cx);
        }
        workspace
    }

    /// Scans the project in the background and swaps the index in when done. Used at startup
    /// and whenever the watcher reports changes; only the latest scan is applied.
    fn rescan(&mut self, cx: &mut Context<Self>) {
        self.scan_generation += 1;
        let generation = self.scan_generation;
        let root = self.root.clone();
        let show_ignored = self.show_ignored;
        let changes = self.changes_tx.clone();
        cx.spawn(async move |this, cx| {
            let started = Instant::now();
            // scan, then watch the directories of that scan (a new directory means another
            // rescan); adding thousands of watches must not block the UI thread either
            let (paths, ignored, dirs, watcher) = cx
                .background_executor()
                .spawn(async move {
                    let scan = scan_project(&root, show_ignored).unwrap_or_else(|e| {
                        eprintln!("scan failed: {e}");
                        Scan::default()
                    });
                    let watcher = watch_project(&root, &scan.dirs, move |change| {
                        let _ = changes.send_blocking(change);
                    });
                    (scan.files, scan.ignored, scan.dirs, watcher)
                })
                .await;
            match &watcher {
                Ok(w) if w.unwatched > 0 => eprintln!("{} directories not watched", w.unwatched),
                Err(e) => eprintln!("watching failed: {e}"),
                _ => {}
            }
            eprintln!("indexed {} files in {:?}", paths.len(), started.elapsed());
            this.update(cx, |this, cx| {
                if this.scan_generation != generation {
                    return;
                }
                this.tree.set_entries(&paths, &dirs);
                if let Some(viewer) = &this.viewer {
                    this.tree.reveal(viewer.path()); // the file restored at startup
                }
                if let Some(path) = this.tree_reveal.take() {
                    this.tree.reveal(&path);
                }
                this.replace_index(FileIndex::with_ignored(paths, ignored), cx);
                this._watcher = watcher.ok();
                // the old store indexes the old file list: keep it only to reuse its stubs
                let previous = this.symbols.take();
                this.index_symbols(previous, cx);
                this.refresh_commit(cx);
                this.search_again(cx);
            })
            .ok();
        })
        .detach();
    }

    /// Parses the symbols of the current files in the background; stale results are dropped.
    fn index_symbols(&mut self, previous: Option<Arc<StubStore>>, cx: &mut Context<Self>) {
        let Some(index) = self.index.clone() else {
            return;
        };
        self.symbols_generation += 1;
        let generation = self.symbols_generation;
        self.symbols_cancel.store(true, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        self.symbols_cancel = cancel.clone();
        let previous = previous.or_else(|| self.stub_source.clone());
        let root = self.root.clone();
        self.begin_busy("Indexing symbols...", cx);
        cx.spawn(async move |this, cx| {
            let started = Instant::now();
            let symbols = cx
                .background_executor()
                .spawn(async move {
                    // reuse the running store, or else what the last run left on disk
                    let cache_path = StubCache::path_for(&root);
                    let cache = match &previous {
                        Some(previous) => Some(previous.cache()),
                        None => cache_path.as_deref().and_then(StubCache::load),
                    };
                    let store = StubStore::build(index, &root, cache.as_ref(), &cancel)?;
                    // writing the cache serializes every symbol of the project: only when a
                    // newer indexing will not, and when it would say something new
                    let unchanged = cache.as_ref().is_some_and(|c| store.same_stubs_as(c));
                    if !unchanged
                        && !cancel.load(Ordering::Relaxed)
                        && let Some(path) = cache_path
                        && let Err(e) = store.save(&path)
                    {
                        eprintln!("saving the stub cache failed: {e}");
                    }
                    drop(cache);
                    (!cancel.load(Ordering::Relaxed)).then_some(store)
                })
                .await;
            let Some(symbols) = symbols else {
                this.update(cx, |this, cx| this.end_busy("Indexing symbols...", cx))
                    .ok();
                return;
            };
            eprintln!(
                "indexed {} symbols in {:?} ({} files reused)",
                symbols.len(),
                started.elapsed(),
                symbols.reused()
            );
            this.update(cx, |this, cx| {
                this.end_busy("Indexing symbols...", cx);
                if this.symbols_generation == generation {
                    let symbols = Arc::new(symbols);
                    this.stub_source = Some(symbols.clone());
                    this.symbols = Some(symbols);
                    this.search_again(cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// Swaps in a fresh index, keeping the recent files that still exist.
    fn replace_index(&mut self, index: FileIndex, cx: &mut App) {
        if let Some(old) = &self.index {
            let wanted: Vec<&String> = self.recent.iter().map(|&i| &old.paths()[i]).collect();
            let found: std::collections::HashMap<&str, usize> = index
                .paths()
                .iter()
                .enumerate()
                .filter(|(_, path)| wanted.contains(path))
                .map(|(i, path)| (path.as_str(), i))
                .collect();
            self.recent = wanted
                .iter()
                .filter_map(|path| found.get(path.as_str()).copied())
                .collect();
        }
        self.index = Some(Arc::new(index));
        self.sync_chat_files(cx);
    }

    /// Shows what another program wrote to the open file, unless it has unsaved edits.
    fn reload_open_file(&mut self, cx: &mut Context<Self>) {
        if self.viewer.as_mut().is_some_and(|viewer| viewer.reload()) {
            self.refresh_git(cx);
        }
        cx.notify();
    }

    /// Saves the open file; called whenever the user's attention leaves the editor.
    fn autosave(&mut self, cx: &mut Context<Self>) {
        self.remember_view(); // it runs whenever the user leaves: another window, a popup, closing
        if self.viewer.as_mut().is_some_and(|viewer| viewer.save()) {
            self.refresh_git(cx);
        }
    }

    /// Keeps where the open file is scrolled to and its caret, for the next time it is opened.
    fn remember_view(&self) {
        if let Some(viewer) = &self.viewer
            && let Some(view) = viewer.view()
        {
            session::remember_view(&self.root, viewer.path(), view);
        }
    }

    /// Asks git, off the UI thread, who last changed each line of the open file and what the last
    /// commit had, to mark the lines that differ.
    /// The window got the focus: git may have changed while it was away (a commit, checkout,
    /// merge or conflict in a terminal), and its watcher does not report the `.git` folder.
    fn refresh_on_focus(&mut self, cx: &mut Context<Self>) {
        self.refresh_commit(cx); // the changes, the tree's colors, the conflict check
        self.refresh_git(cx); // the gutter compares with HEAD
        let root = self.root.clone();
        cx.spawn(async move |this, cx| {
            let status = cx
                .background_executor()
                .spawn(async move { zide_git::branch_status(&root) })
                .await;
            this.update(cx, |this, cx| {
                if this.git.set_branch(status) {
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn refresh_git(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.viewer.as_ref().map(|viewer| viewer.path().to_string()) else {
            return;
        };
        let root = self.root.clone();
        cx.spawn(async move |this, cx| {
            let asked = path.clone();
            let (blame, on_disk, head) = cx
                .background_executor()
                .spawn(async move {
                    // the text git blames: the file on disk
                    let on_disk = std::fs::read_to_string(root.join(&asked)).unwrap_or_default();
                    (
                        zide_git::blame(&root, &asked),
                        on_disk,
                        zide_git::head_content(&root, &asked),
                    )
                })
                .await;
            this.update(cx, |this, cx| {
                // The viewer may have moved on to another file meanwhile.
                if let Some(viewer) = this.viewer.as_mut().filter(|v| v.path() == path) {
                    viewer.set_blame(blame, on_disk);
                    viewer.set_head(head);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn open_popup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.end_theme_preview(cx);
        self.autosave(cx);
        self.refresh_commit(cx); // what git says now, for the actions that depend on it
        self.overlay.clear();
        let input = cx.new(|cx| InputState::new(window, cx));
        let subscription = cx.subscribe(&input, |this, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                let query = input.read(cx).value().to_string();
                if let Some(popup) = &mut this.popup {
                    popup.query = query;
                    popup.note.clear();
                }
                this.search_again(cx);
            }
        });
        let mask_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("File mask, e.g. *.rs"));
        let dir_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Directory, e.g. crates/ui"));
        let filter_subscriptions: Vec<_> = [&mask_input, &dir_input]
            .into_iter()
            .map(|filter| {
                cx.subscribe(filter, |this, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change)
                        && this.popup.as_ref().is_some_and(|p| p.tab == Tab::Text)
                    {
                        this.search_again(cx);
                    }
                })
            })
            .collect();
        input.update(cx, |state, cx| state.focus(window, cx));
        let commands = cx.new(|cx| CommandState::new(window, cx));
        self.popup = Some(Popup {
            input,
            query: String::new(),
            tab: Tab::Files,
            files: Arc::default(),
            text: Arc::default(),
            text_status: String::new(),
            note: String::new(),
            actions: Arc::default(),
            projects: Arc::default(),
            themes: Arc::default(),
            preview: ThemePreview::default(),
            commands,
            symbols: Arc::default(),
            options: TextOptions::default(),
            selected: 0,
            mask_input,
            dir_input,
            _subscriptions: [subscription]
                .into_iter()
                .chain(filter_subscriptions)
                .collect(),
        });
        self.search_again(cx);
    }

    fn toggle_option(&mut self, toggle: fn(&mut TextOptions), cx: &mut Context<Self>) {
        let Some(popup) = &mut self.popup else {
            return self.toggle_find_option(toggle, cx);
        };
        if popup.tab != Tab::Text {
            return;
        }
        toggle(&mut popup.options);
        self.search_again(cx);
    }

    /// Opens the find panel (with the replace row when `replace`) for the open file.
    fn open_find(&mut self, replace: bool, window: &mut Window, cx: &mut Context<Self>) {
        // the panel is the editor's: under the chat or the log its box is not drawn, and the
        // focus would go to nothing on screen, leaving every key unheard until a click
        match self.center {
            Center::Editor => {}
            Center::Log => return self.focus_log_search(window, cx),
            Center::Chat => return,
        }
        let Some(viewer) = &self.viewer else {
            return;
        };
        self.tree_focused = false; // the search box takes the keys
        let selected = viewer.selected_text();
        if self.popup.is_some() {
            self.close_popup(window, cx);
        }
        if self.find.is_none() {
            let find = cx.new(|cx| InputState::new(window, cx).placeholder("Find"));
            let replace_input = cx.new(|cx| InputState::new(window, cx).placeholder("Replace"));
            let on_find = cx.subscribe(&find, |this, _, event: &InputEvent, cx| match event {
                InputEvent::Change => this.run_find(cx),
                InputEvent::PressEnter { shift, .. } => this.find_step(!*shift, cx),
                _ => {}
            });
            let on_replace = cx.subscribe(&replace_input, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.replace_one(cx);
                }
            });
            self.find = Some(FindPanel {
                find,
                replace: replace_input,
                show_replace: false,
                options: TextOptions::default(),
                _subscriptions: vec![on_find, on_replace],
            });
        }
        if let Some(panel) = &mut self.find {
            panel.show_replace |= replace;
            if let Some(text) = selected {
                panel
                    .find
                    .update(cx, |state, cx| state.set_value(text, window, cx));
            }
            panel.find.update(cx, |state, cx| state.focus(window, cx));
        }
        self.run_find(cx);
        cx.notify();
    }

    fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(viewer) = &mut self.viewer {
            viewer.hide_find();
        }
        self.find = None;
        self.focus.focus(window, cx);
        cx.notify();
    }

    /// Searches the open file for what the panel says.
    fn run_find(&mut self, cx: &mut Context<Self>) {
        let (Some(panel), Some(viewer)) = (&self.find, &mut self.viewer) else {
            return;
        };
        viewer.set_find(&FindQuery {
            pattern: panel.find.read(cx).value().to_string(),
            case_sensitive: panel.options.case_sensitive,
            whole_word: panel.options.whole_word,
            regex: panel.options.regex,
        });
        cx.notify();
    }

    /// F3 / Shift+F3: the next match of what is being searched. With the caret on a word that
    /// is not a match of the current search, that word is searched instead, without opening the
    /// panel. With neither, the panel opens.
    fn step_or_open_find(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let panel_open = self.find.is_some();
        let Some(viewer) = &mut self.viewer else {
            return;
        };
        if viewer.has_find() && (panel_open || viewer.cursor_on_match()) {
            return self.find_step(forward, cx);
        }
        match viewer.word_to_search() {
            Some(word) => {
                viewer.search_word(&word, forward);
                cx.notify();
            }
            None if viewer.has_find() => self.find_step(forward, cx),
            None => self.open_find(false, window, cx),
        }
    }

    fn find_step(&mut self, forward: bool, cx: &mut Context<Self>) {
        if let Some(viewer) = &mut self.viewer {
            viewer.jump(forward, false);
            cx.notify();
        }
    }

    fn replace_one(&mut self, cx: &mut Context<Self>) {
        let (Some(panel), Some(viewer)) = (&self.find, &mut self.viewer) else {
            return;
        };
        viewer.replace_current(panel.replace.read(cx).value().as_ref());
        cx.notify();
    }

    fn replace_everywhere(&mut self, cx: &mut Context<Self>) {
        let (Some(panel), Some(viewer)) = (&self.find, &mut self.viewer) else {
            return;
        };
        viewer.replace_all(panel.replace.read(cx).value().as_ref());
        cx.notify();
    }

    fn toggle_find_option(&mut self, toggle: fn(&mut TextOptions), cx: &mut Context<Self>) {
        if let Some(panel) = &mut self.find {
            toggle(&mut panel.options);
            self.run_find(cx);
        }
    }

    /// Opens the popup on `tab` (Go to File, Go to Symbol, Find Action, Find in Files).
    /// Alt+F7: every whole-word occurrence of the identifier under the cursor, in the Text tab.
    /// Textual for now: a language server will say which ones really are usages.
    fn find_usages(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(word) = self.viewer.as_ref().and_then(Viewer::word_at_cursor) else {
            return;
        };
        if self.popup.is_none() {
            self.open_popup(window, cx);
        }
        let Some(popup) = &mut self.popup else {
            return;
        };
        popup.query = word.clone();
        popup.options = TextOptions {
            regex: false,
            case_sensitive: true,
            whole_word: true,
        };
        let input = popup.input.clone();
        input.update(cx, |state, cx| state.set_value(word.clone(), window, cx));
        self.show_tab(Tab::Text, cx);
        // the text matches above are shown at once; a language server refines them
        self.semantic_usages(word, cx);
    }

    /// The running language server of the open file, with the file's path and language.
    fn open_file_server(
        &self,
    ) -> Option<(
        &'static zide_lsp::ServerSpec,
        &'static str,
        PathBuf,
        Arc<Client>,
    )> {
        let relative = self.viewer.as_ref()?.path();
        let (spec, language) = server_for(relative)?;
        let Some(LspState::Ready(client)) = self.lsp.get(spec.name) else {
            return None;
        };
        Some((spec, language, self.root.join(relative), client.clone()))
    }

    /// Shows what the language server last published about the open file.
    fn apply_diagnostics(&mut self, cx: &mut Context<Self>) {
        let Some((_, _, path, client)) = self.open_file_server() else {
            return;
        };
        if let Some(viewer) = &mut self.viewer
            && viewer.set_diagnostics(client.diagnostics(&path))
        {
            cx.notify();
        }
    }

    /// Sends the open file's text to its language server, a moment after the last edit, so the
    /// server diagnoses it; the answer arrives as a publish (`apply_diagnostics`).
    fn request_diagnostics(&mut self, cx: &mut Context<Self>) {
        let Some((spec, language, path, client)) = self.open_file_server() else {
            return; // not started yet: tried again at the next frame
        };
        let Some(viewer) = &self.viewer else {
            return;
        };
        let current = (viewer.path().to_string(), viewer.revision());
        if self.diagnosed.as_ref() == Some(&current) {
            return;
        }
        let opened = self.diagnosed.as_ref().map(|(file, _)| file) != Some(&current.0);
        self.diagnosed = Some(current.clone());
        let text = viewer.text();
        let lines = text.lines().count() as u32 + 1;
        if opened {
            self.apply_diagnostics(cx); // what the server already said about this file
        }
        cx.spawn(async move |this, cx| {
            if !opened {
                cx.background_executor()
                    .timer(Duration::from_millis(300))
                    .await;
            }
            let wanted = this
                .update(cx, |this, _| this.diagnosed.as_ref() == Some(&current))
                .unwrap_or(false);
            if !wanted {
                return; // edited again while waiting: the newer text is sent instead
            }
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    client.sync(&path, language, &text)?;
                    client.pull_diagnostics(&path)?;
                    // a hint that fails to come is not worth losing the server for
                    let hints = client.parameter_hints(&path, lines).unwrap_or_default();
                    Ok::<_, LspError>(hints)
                })
                .await;
            this.update(cx, |this, cx| {
                match outcome {
                    Err(LspError::Closed | LspError::Io(_)) => {
                        this.lsp.remove(spec.name);
                        this.diagnosed = None; // a new server has not been sent the file
                    }
                    Err(_) => {}
                    Ok(hints) => {
                        // what a server that does not publish answered
                        this.apply_diagnostics(cx);
                        if let Some(viewer) = this.viewer.as_mut().filter(|v| v.path() == current.0)
                            && viewer.set_hints(hints, current.1)
                        {
                            cx.notify();
                        }
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    /// Asks the language server where the word under the caret is used, once the caret rests on
    /// it for a moment; until the answer arrives the viewer highlights by text.
    fn request_highlights(&mut self, cx: &mut Context<Self>) {
        let Some(viewer) = &self.viewer else {
            return;
        };
        let Some(target) = viewer.highlight_target() else {
            self.highlight_requested = None;
            return;
        };
        let relative = viewer.path().to_string();
        let Some((spec, language)) = server_for(&relative) else {
            return;
        };
        let Some(LspState::Ready(client)) = self.lsp.get(spec.name) else {
            return; // not started yet: ask again at the next frame
        };
        let request = (relative, target.key);
        if self.highlight_requested.as_ref() == Some(&request) {
            return;
        }
        self.highlight_requested = Some(request.clone());
        let client = client.clone();
        let text = viewer.text();
        let path = self.root.join(&request.0);
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(120))
                .await;
            let wanted = this
                .update(cx, |this, _| {
                    this.highlight_requested.as_ref() == Some(&request)
                })
                .unwrap_or(false);
            if !wanted {
                return; // the caret moved on while waiting
            }
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    client.sync(&path, language, &text)?;
                    client.document_highlight(&path, target.line, target.character)
                })
                .await;
            this.update(cx, |this, cx| {
                if matches!(outcome, Err(LspError::Closed | LspError::Io(_))) {
                    this.lsp.remove(spec.name);
                }
                if this.highlight_requested.as_ref() != Some(&request) {
                    return;
                }
                if let (Ok(ranges), Some(viewer)) = (
                    outcome,
                    this.viewer.as_mut().filter(|v| v.path() == request.0),
                ) {
                    viewer.set_semantic(request.1, ranges);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Ctrl+W / Ctrl+Shift+W in the editor.
    fn change_selection(&mut self, extend: bool, cx: &mut Context<Self>) {
        if self.popup.is_some() || self.tree_focused {
            return;
        }
        if let Some(viewer) = &mut self.viewer {
            if extend {
                viewer.extend_selection();
            } else {
                viewer.shrink_selection();
            }
            cx.notify();
        }
    }

    /// Alt+Down / Alt+Up in the editor.
    /// Ctrl+minus / plus (Ctrl+Shift for all of them): `command` is a `z` fold command.
    fn fold(&mut self, command: char, cx: &mut Context<Self>) {
        if self.popup.is_some() {
            cx.propagate();
            return;
        }
        if self.tree_focused && self.tree_visible {
            // the tree has no regions to fold: the *All* commands open or close every folder
            match command {
                'R' => self.tree.expand_all(),
                'M' => self.tree.collapse_all(),
                _ => return cx.propagate(),
            }
            self.scroll_tree_to_selection();
            return cx.notify();
        }
        if self.tree_focused {
            cx.propagate();
            return;
        }
        if let Some(viewer) = &mut self.viewer {
            viewer.fold_command(command);
            cx.notify();
        }
    }

    fn jump_to_method(&mut self, forward: bool, cx: &mut Context<Self>) {
        if self.popup.is_some() || self.tree_focused {
            cx.propagate(); // the popup and the tree move their selection with Down / Up
            return;
        }
        if let Some(viewer) = &mut self.viewer {
            viewer.next_method(forward);
            cx.notify();
        }
    }

    /// Shows `text` in the editor's status line (when a file is open).
    fn set_notice(&mut self, text: String, cx: &mut Context<Self>) {
        if let Some(viewer) = &mut self.viewer {
            viewer.set_notice(Some(text));
        }
        cx.notify();
    }

    /// Asks the configured `claude` for its version (it starts a process: not on the UI
    /// thread); Claude's features show only when it answers with a supported one.
    fn check_claude(cx: &mut Context<Self>) {
        let protocol = settings::protocol();
        cx.spawn(async move |this, cx| {
            let ready =
                cx.background_executor()
                    .spawn(async move {
                        match protocol {
                            settings::Protocol::Claude => zide_claude::installed()
                                .is_some_and(zide_claude::Version::is_supported),
                            settings::Protocol::Acp => {
                                zide_acp::probe(&zide_claude::launcher()).is_ok()
                            }
                        }
                    })
                    .await;
            this.update(cx, |this, cx| {
                this.claude_installed = ready;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Background work started: the status bar shows `label` until [`Self::end_busy`].
    fn begin_busy(&mut self, label: &'static str, cx: &mut Context<Self>) {
        self.busy.push(label);
        cx.notify();
    }

    /// The work of one [`Self::begin_busy`] with this `label` is over.
    fn end_busy(&mut self, label: &'static str, cx: &mut Context<Self>) {
        if let Some(at) = self.busy.iter().position(|busy| *busy == label) {
            self.busy.remove(at);
            cx.notify();
        }
    }

    /// The status bar's indicator for the open file's language server; `None` without a file or
    /// when its language has no server.
    fn server_indicator(&self) -> Option<statusbar::ServerIndicator> {
        let (spec, _) = server_for(self.viewer.as_ref()?.path())?;
        let server = match self.lsp.get(spec.name) {
            None => statusbar::Server::Stopped,
            Some(LspState::Starting) => statusbar::Server::Starting,
            Some(LspState::Ready(client)) => statusbar::Server::Ready(client.label()),
            Some(LspState::Unavailable(why)) => statusbar::Server::Unavailable(why),
        };
        Some(statusbar::server_indicator(spec.command, server))
    }

    /// What the status bar says is going on in the background, if anything.
    fn busy_label(&self) -> Option<&'static str> {
        self.busy.last().copied()
    }

    fn notify(&self, notification: Notification, cx: &mut Context<Self>) {
        self.window
            .update(cx, |_, window, cx| {
                window.push_notification(notification.placement(Anchor::BottomRight), cx)
            })
            .ok();
    }

    /// Reformat Code (IntelliJ's Ctrl+Alt+L): the Visual selection if there is one, else the
    /// whole file, as its language server formats it.
    fn reformat(&mut self, cx: &mut Context<Self>) {
        let Some(viewer) = self.viewer.as_mut() else {
            return;
        };
        let relative = viewer.path().to_string();
        let Some((spec, language)) = server_for(&relative) else {
            viewer.set_notice(Some("no formatter for this file".into()));
            return cx.notify();
        };
        let Some(request) = viewer.format_request() else {
            return;
        };
        let client = match self.lsp.get(spec.name) {
            Some(LspState::Ready(client)) => client.clone(),
            Some(LspState::Unavailable(why)) => {
                viewer.set_notice(Some(format!("not formatted: {why}")));
                return cx.notify();
            }
            Some(LspState::Starting) | None => {
                viewer.set_notice(Some("not formatted: the formatter is starting".into()));
                self.warm_server(&relative, cx);
                return cx.notify();
            }
        };
        let path = self.root.join(&relative);
        cx.spawn(async move |this, cx| {
            let FormatRequest {
                revision,
                text,
                range,
            } = request;
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    client.sync(&path, language, &text)?;
                    client.format(&path, range)
                })
                .await;
            this.update(cx, |this, cx| {
                if matches!(outcome, Err(LspError::Closed | LspError::Io(_))) {
                    this.lsp.remove(spec.name);
                }
                let Some(viewer) = this.viewer.as_mut().filter(|v| v.path() == relative) else {
                    return;
                };
                match outcome {
                    Ok(edits) => {
                        // false: typed meanwhile, the edits no longer fit
                        if viewer.apply_format(revision, edits) {
                            viewer.set_notice(None);
                        }
                    }
                    Err(e) => viewer.set_notice(Some(format!("not formatted: {e}"))),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Starts the language server of `path`'s language in the background, once, so it has
    /// loaded the project by the time it is asked something.
    fn warm_server(&mut self, path: &str, cx: &mut Context<Self>) {
        let Some((spec, _)) = server_for(path) else {
            return;
        };
        if self.lsp.contains_key(spec.name) {
            return;
        }
        self.lsp.insert(spec.name, LspState::Starting);
        let root = self.root.clone();
        let published = self.diagnostics_tx.clone();
        cx.spawn(async move |this, cx| {
            let started = cx
                .background_executor()
                .spawn(async move {
                    Client::start(spec, &root, move || {
                        let _ = published.try_send(());
                    })
                    .map(Arc::new)
                })
                .await;
            this.update(cx, |this, cx| {
                match started {
                    Ok(client) => {
                        this.lsp.insert(spec.name, LspState::Ready(client));
                    }
                    Err(e) => {
                        eprintln!("{}: {e}", spec.command);
                        this.lsp
                            .insert(spec.name, LspState::Unavailable(setup_hint(spec, &e)));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Asks the language server of the open file for the real usages of the symbol under the
    /// cursor and swaps them in for the text matches when they arrive.
    fn semantic_usages(&mut self, word: String, cx: &mut Context<Self>) {
        let (Some(viewer), Some(index)) = (&self.viewer, self.index.clone()) else {
            return;
        };
        let Some((spec, language)) = server_for(viewer.path()) else {
            return; // no server for this language: the text matches stand
        };
        let client = match self.lsp.get(spec.name) {
            Some(LspState::Ready(client)) => client.clone(),
            Some(LspState::Unavailable(why)) => {
                return self.set_usages_note(&word, format!("{why} · text matches"), cx);
            }
            Some(LspState::Starting) | None => {
                let path = viewer.path().to_string();
                self.warm_server(&path, cx); // it died, or was never asked for: start it
                let note = format!("{} is starting · text matches", spec.command);
                return self.set_usages_note(&word, note, cx);
            }
        };
        let label = client.label().to_string();
        let (line, character) = viewer.lsp_position();
        let text = viewer.text();
        let path = self.root.join(viewer.path());
        let root = self.root.clone();
        cx.spawn(async move |this, cx| {
            let started = Instant::now();
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    client.sync(&path, language, &text)?;
                    let found = client.references(&path, line, character)?;
                    Ok::<_, LspError>(usages::hits(&root, &index, &found))
                })
                .await;
            eprintln!("usages from {label} in {:?}", started.elapsed());
            this.update(cx, |this, cx| {
                // a dead server is started anew by the next request
                if matches!(outcome, Err(LspError::Closed | LspError::Io(_))) {
                    this.lsp.remove(spec.name);
                }
                this.apply_usages(&word, &label, outcome, cx);
            })
            .ok();
        })
        .detach();
    }

    fn set_usages_note(&mut self, word: &str, note: String, cx: &mut Context<Self>) {
        if let Some(popup) = &mut self.popup
            && popup.tab == Tab::Text
            && popup.query == word
        {
            popup.note = note;
            cx.notify();
        }
    }

    /// Shows what the language server found, unless the popup moved on to another query.
    fn apply_usages(
        &mut self,
        word: &str,
        command: &str,
        result: Result<Vec<TextHit>, LspError>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(hits) if !hits.is_empty() => {
                if !self
                    .popup
                    .as_ref()
                    .is_some_and(|p| p.tab == Tab::Text && p.query == word)
                {
                    return;
                }
                self.cancel_running_search(); // the text matches no longer matter
                if let Some(popup) = &mut self.popup {
                    popup.text_status = format!("{} usages", hits.len());
                    popup.note = format!("by {command}");
                    popup.text = Arc::new(hits);
                    popup.select(0);
                }
                cx.notify();
            }
            Ok(_) => self.set_usages_note(word, format!("{command} found none · text matches"), cx),
            Err(e) => self.set_usages_note(word, format!("{e} · text matches"), cx),
        }
    }

    /// `gd` / Ctrl+B: jumps to the definition of the word under the cursor. The language server
    /// answers when it can; otherwise the symbol index does, by name, and the status line says so.
    fn go_to_definition(&mut self, cx: &mut Context<Self>) {
        let (Some(viewer), Some(index)) = (&self.viewer, self.index.clone()) else {
            return;
        };
        let Some(word) = viewer.word_at_cursor() else {
            return self.set_notice(
                "go to definition: no identifier under the cursor".into(),
                cx,
            );
        };
        let Some((spec, language)) = server_for(viewer.path()) else {
            let why = "there is no language server for this file".to_string();
            return self.definition_by_name(&word, &why, cx);
        };
        let client = match self.lsp.get(spec.name) {
            Some(LspState::Ready(client)) => client.clone(),
            Some(LspState::Unavailable(why)) => {
                let why = why.clone();
                return self.definition_by_name(&word, &why, cx);
            }
            Some(LspState::Starting) | None => {
                let path = viewer.path().to_string();
                self.warm_server(&path, cx);
                let why = format!("{} is starting", spec.command);
                return self.definition_by_name(&word, &why, cx);
            }
        };
        let label = client.label().to_string();
        let (line, character) = viewer.lsp_position();
        let text = viewer.text();
        let path = self.root.join(viewer.path());
        let root = self.root.clone();
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    client.sync(&path, language, &text)?;
                    let found = client.definition(&path, line, character)?;
                    Ok::<_, LspError>(definition::in_project(&root, &index, &found))
                })
                .await;
            this.update(cx, |this, cx| {
                // a dead server is started anew by the next request
                if matches!(outcome, Err(LspError::Closed | LspError::Io(_))) {
                    this.lsp.remove(spec.name);
                }
                match outcome {
                    Ok(targets) if !targets.is_empty() => this.jump_to(&targets, None, cx),
                    Ok(_) => {
                        let why = format!("{label} found no definition in the project");
                        this.definition_by_name(&word, &why, cx);
                    }
                    Err(e) => this.definition_by_name(&word, &e.to_string(), cx),
                }
            })
            .ok();
        })
        .detach();
    }

    /// The fallback of Go to Definition: the declarations of the symbol index named `word`.
    /// `why` is what kept the language server from answering.
    fn definition_by_name(&mut self, word: &str, why: &str, cx: &mut Context<Self>) {
        let (Some(index), Some(symbols), Some(viewer)) =
            (self.index.clone(), self.symbols.clone(), &self.viewer)
        else {
            let note = format!("go to definition: {why} · the symbol index is not ready yet");
            return self.set_notice(note, cx);
        };
        let targets = definition::by_name(&self.root, &index, &symbols, word, viewer.path());
        if targets.is_empty() {
            let note = format!(
                "go to definition: {why} · no declaration named `{word}` in the symbol index"
            );
            return self.set_notice(note, cx);
        }
        let via = format!("{why} · jumped by name in the symbol index, which may be approximate");
        self.jump_to(&targets, Some(via), cx);
    }

    /// Moves the cursor to the first of `targets`, recording where it was for Back. `fallback`
    /// says why the language server did not answer, when it did not.
    fn jump_to(
        &mut self,
        targets: &[definition::Target],
        fallback: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = targets.first() else {
            return;
        };
        self.record_jump();
        if self.viewer.as_ref().is_none_or(|v| v.path() != target.path) {
            self.show_file(&target.path, None, cx);
        }
        let mut note = fallback.map(|why| format!("go to definition: {why}"));
        if targets.len() > 1 {
            let several = format!("{} definitions, showing the first", targets.len());
            note = Some(match note {
                Some(note) => format!("{note} · {several}"),
                None => several,
            });
        }
        if let Some(viewer) = &mut self.viewer {
            viewer.go_to_spot(target.line, target.column);
            viewer.set_notice(note);
        }
        cx.notify();
    }

    fn open_tab(&mut self, tab: Tab, window: &mut Window, cx: &mut Context<Self>) {
        if self.popup.is_none() {
            self.open_popup(window, cx);
        }
        self.show_tab(tab, cx);
    }

    /// A key typed while no popup is open: the find panel or the editor gets it.
    fn scroll_tree_to_selection(&self) {
        if let Some(row) = self.tree.selected() {
            self.tree_scroll
                .scroll_to_item(row, ScrollStrategy::Nearest);
            self.scroll_tree_sideways(row);
        }
    }

    /// Scrolls the tree sideways so the icon of `row` sits in the middle of the panel, as far as
    /// the width of the tree allows (a tree that fits does not scroll).
    fn scroll_tree_sideways(&self, row: usize) {
        const ICON_AT: f32 = 24.; // chevron column + gap, after the indent
        const ICON: f32 = 16.;
        let rows = self.tree.shared_rows();
        let Some(row) = rows.get(row) else { return };
        let handle = self.tree_scroll.0.borrow().base_handle.clone();
        let viewport = f32::from(handle.bounds().size.width);
        let viewport = if viewport > 0. { viewport } else { TREE_WIDTH };
        let icon_middle = ICON_AT + 14. * row.depth as f32 + ICON / 2.;
        let max = f32::from(handle.max_offset().x);
        let mut offset = handle.offset();
        offset.x = px(-(icon_middle - viewport / 2.).clamp(0., max));
        handle.set_offset(offset);
    }

    /// Alt+1: shows the tree and focuses it; from the tree, hides it again (like IntelliJ).
    fn toggle_tree(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // the tree belongs to the editor: from the chat or the git log, Alt+1 goes back to it first
        if self.close_tab(window, cx) {
            return;
        }
        self.autosave(cx);
        self.leave_commit_list();
        match (self.tree_visible, self.tree_focused) {
            (true, true) => {
                self.tree_visible = false;
                self.tree_focused = false;
            }
            _ => {
                self.tree_visible = true;
                self.tree_focused = true;
                self.scroll_tree_to_selection();
            }
        }
        cx.notify();
    }

    /// Alt+Shift+`: shows the tree scrolled to the file open in the editor, selected and centered
    /// (IntelliJ's *Select Opened File*). The keyboard stays where it was.
    fn reveal_open_file(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.viewer.as_ref().map(|viewer| viewer.path().to_string()) else {
            return;
        };
        self.tree_visible = true;
        self.tree.reveal(&path);
        if let Some(row) = self.tree.selected() {
            // in the middle of the panel, when the tree is long enough to scroll
            self.tree_scroll.scroll_to_item(row, ScrollStrategy::Center);
            self.scroll_tree_sideways(row);
        }
        cx.notify();
    }

    /// Ctrl+Shift+M: shows or hides the rendered Markdown beside the editor.
    fn toggle_md_preview(&mut self, cx: &mut Context<Self>) {
        self.md_preview.toggle();
        cx.notify();
    }

    /// The preview of the open file, when it is Markdown and the preview is on. The text goes
    /// from the buffer to the preview only when its revision changed, and the preview follows
    /// the editor's scroll.
    fn markdown_preview(&mut self, cx: &mut Context<Self>) -> Option<markdown::TextView> {
        let viewer = self
            .viewer
            .as_ref()
            .filter(|v| markdown::is_markdown(v.path()))?;
        if !self.md_preview {
            return None;
        }
        let (path, revision) = (viewer.path(), viewer.revision());
        let md = match &mut self.md {
            Some(md) => {
                if md.path != path || md.revision != revision {
                    let text = viewer.text();
                    md.state.update(cx, |state, cx| state.set_text(&text, cx));
                    md.path = path.to_string();
                    md.revision = revision;
                    md.synced_top = None;
                }
                md
            }
            None => self.md.insert(MdPreview {
                state: cx.new(|cx| markdown::TextViewState::markdown(&viewer.text(), cx)),
                path: path.to_string(),
                revision,
                synced_top: None,
            }),
        };
        if let Some((top, bottom)) = viewer.visible_lines()
            && md.synced_top != Some(top)
        {
            // Revealing only scrolls as far as needed to show the line: going down, that is the
            // line at the bottom edge, so aim at the editor's last line to keep both aligned.
            let down = md.synced_top.is_some_and(|previous| top > previous);
            let lines: Vec<usize> = if down {
                (top..=bottom).rev().collect()
            } else {
                (top..=bottom).collect()
            };
            md.synced_top = Some(top);
            for range in lines
                .into_iter()
                .filter_map(|line| viewer.line_source_range(line))
            {
                if md
                    .state
                    .update(cx, |state, cx| state.reveal_range(range, cx).is_ok())
                {
                    break;
                }
            }
        }
        let state = md.state.clone();
        let workspace = cx.entity();
        Some(markdown::preview(
            &state,
            self.root.clone(),
            path.to_string(),
            move |path, cx| {
                workspace.update(cx, |this, cx| this.open_link(&path, cx));
            },
        ))
    }

    /// A click on a link of the Markdown preview: opens the project file it names, if any.
    fn open_link(&mut self, path: &str, cx: &mut Context<Self>) {
        let known = self
            .index
            .as_ref()
            .is_some_and(|index| index.paths().iter().any(|p| p == path));
        if known {
            self.open_file(path, None, cx);
            self.tree_focused = false;
            cx.notify();
        }
    }

    /// Ctrl+H / Ctrl+L: moves the focus to the project tree (showing it if hidden) or back to
    /// the editor.
    fn focus_tree(&mut self, tree: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.popup.is_some() || (!tree && self.viewer.is_none()) {
            return;
        }
        self.autosave(cx); // leaving a panel is a save
        self.leave_commit_list();
        self.focus.focus(window, cx); // the commit message gives the keyboard back
        if tree {
            self.tree_visible = true;
            self.scroll_tree_to_selection();
        }
        self.tree_focused = tree;
        cx.notify();
    }

    /// Keys while the tree has the focus: Vim motions, arrows and Enter.
    fn tree_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        use zide_vim::Key;
        let pending_g = std::mem::take(&mut self.tree_g);
        let outcome = match (event.keystroke.key.as_str(), vim_key(event)) {
            ("down", _) | (_, Some(Key::Char('j'))) => {
                self.tree.move_by(1);
                TreeOutcome::None
            }
            ("up", _) | (_, Some(Key::Char('k'))) => {
                self.tree.move_by(-1);
                TreeOutcome::None
            }
            ("right", _) | (_, Some(Key::Char('l'))) => self.tree.expand(),
            ("left", _) | (_, Some(Key::Char('h'))) => {
                self.tree.collapse();
                TreeOutcome::None
            }
            (_, Some(Key::Ctrl(c @ ('d' | 'u')))) => {
                self.tree.move_half_page(self.tree_visible_rows(), c == 'd');
                TreeOutcome::None
            }
            (_, Some(Key::Enter)) => self.tree.activate(),
            (_, Some(Key::Char('G'))) => {
                self.tree.select_last();
                TreeOutcome::None
            }
            (_, Some(Key::Char('g'))) => {
                if pending_g {
                    self.tree.select_first();
                } else {
                    self.tree_g = true;
                }
                TreeOutcome::None
            }
            (_, Some(Key::Esc)) => {
                self.tree_focused = false;
                TreeOutcome::None
            }
            (_, Some(Key::Char('m'))) => {
                self.tree_move(window, cx);
                TreeOutcome::None
            }
            (_, Some(Key::Char('d'))) => {
                self.tree_delete(window, cx);
                TreeOutcome::None
            }
            (_, Some(Key::Char('y'))) => {
                self.tree_copy();
                TreeOutcome::None
            }
            (_, Some(Key::Char('p'))) => {
                self.tree_paste(cx);
                TreeOutcome::None
            }
            (_, Some(Key::Char('a'))) => {
                self.tree_new(window, cx);
                TreeOutcome::None
            }
            _ => TreeOutcome::None,
        };
        self.apply_tree_outcome(outcome, cx);
    }

    /// How many tree rows fit on screen, as of the last layout.
    fn tree_visible_rows(&self) -> usize {
        self.tree_scroll
            .0
            .borrow()
            .last_item_size
            .map_or(0, |size| {
                (f32::from(size.item.height) / TREE_ROW_HEIGHT) as usize
            })
    }

    fn apply_tree_outcome(&mut self, outcome: TreeOutcome, cx: &mut Context<Self>) {
        if let TreeOutcome::Open(path) = outcome {
            self.open_file(&path, None, cx);
            self.tree_focused = false; // the file is for editing
        }
        self.scroll_tree_to_selection();
        cx.notify();
    }

    fn project_tree(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let rows = self.tree.shared_rows();
        let selected = self.tree.selected();
        let focused = self.tree_focused;
        let git_status = self.git.status();
        let workspace = cx.entity();
        // the widest row sets the scrollable width (an indent step is about two characters)
        let widest = rows
            .iter()
            .enumerate()
            .max_by_key(|(_, row)| row.depth * 2 + row.name.chars().count())
            .map(|(index, _)| index);
        let list = uniform_list("project-tree", rows.len(), move |range, _, _| {
            range
                .map(|index| {
                    let row = &rows[index];
                    let workspace = workspace.clone();
                    let background = match (selected == Some(index), focused) {
                        (true, true) => Some(theme::current().tree_focused),
                        (true, false) => Some(theme::current().tree_selected),
                        _ => None,
                    };
                    let line = div()
                        .id(("tree-row", index))
                        .w_full()
                        .h(px(TREE_ROW_HEIGHT))
                        .flex()
                        .items_center()
                        .gap_1()
                        .pl(px(8. + 14. * row.depth as f32))
                        .pr(px(16.))
                        .whitespace_nowrap()
                        .child(div().w(px(12.)).flex_shrink_0().child(
                            match (row.dir, row.expanded) {
                                (false, _) => "",
                                (true, true) => "▾",
                                (true, false) => "▸",
                            },
                        ))
                        .child({
                            let (icon, color) =
                                file_icon::for_row(&row.name, row.dir, row.expanded);
                            Icon::new(icon)
                                .size_4()
                                .flex_shrink_0()
                                .text_color(rgb(color))
                        })
                        .child(
                            div()
                                .flex_shrink_0()
                                .when_some(
                                    git_status.get(&row.path).filter(|_| !row.dir),
                                    |d, kind| d.text_color(rgb(commit::kind_color(*kind))),
                                )
                                .child(row.name.clone()),
                        )
                        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                            workspace.update(cx, |this, cx| {
                                this.tree_focused = true;
                                let outcome = this.tree.click(index);
                                this.apply_tree_outcome(outcome, cx);
                            });
                        });
                    match background {
                        Some(color) => line.bg(rgb(color)),
                        None => line,
                    }
                })
                .collect()
        })
        .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
        .with_width_from_item(widest)
        .track_scroll(&self.tree_scroll)
        .size_full();
        let (expand, collapse) = (cx.entity(), cx.entity());
        let tool = |id: &'static str, icon: IconName| {
            div()
                .id(id)
                .p_1()
                .rounded(px(3.))
                .text_color(rgb(theme::current().muted))
                .hover(|d| {
                    d.bg(rgb(theme::current().tree_selected))
                        .text_color(rgb(theme::current().strong))
                })
                .child(Icon::new(icon).size_4())
        };
        div()
            .id("project-tree")
            .flex()
            .flex_col()
            .flex_shrink_0()
            .w(px(TREE_WIDTH))
            .h_full()
            .border_r_1()
            .border_color(rgb(theme::current().border))
            .bg(rgb(theme::current().background))
            .text_color(rgb(theme::current().text))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap_1()
                    .px_2()
                    .h(px(26.))
                    .flex_shrink_0()
                    .child(tool("tree-expand-all", IconName::ChevronsUpDown).on_click(
                        move |_, _, cx| {
                            expand.update(cx, |this, cx| {
                                this.tree.expand_all();
                                cx.notify();
                            })
                        },
                    ))
                    .child(
                        tool("tree-collapse-all", IconName::ChevronsDownUp).on_click(
                            move |_, _, cx| {
                                collapse.update(cx, |this, cx| {
                                    this.tree.collapse_all();
                                    this.scroll_tree_to_selection();
                                    cx.notify();
                                })
                            },
                        ),
                    ),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(list)
                    .child(Scrollbar::new(&self.tree_scroll)),
            )
    }

    /// Registers a Space; true when it is the second of a double tap.
    fn space_twice(&mut self) -> bool {
        let now = Instant::now();
        let double = self
            .last_space
            .take()
            .is_some_and(|t| now.duration_since(t) <= DoubleShiftDetector::DEFAULT_INTERVAL);
        if !double {
            self.last_space = Some(now);
        }
        double
    }

    fn editor_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let in_panel = self.find.as_ref().is_some_and(|panel| {
            [&panel.find, &panel.replace]
                .iter()
                .any(|input| input.read(cx).focus_handle(cx).is_focused(window))
        });
        if in_panel {
            if event.keystroke.key == "escape" {
                self.close_find(window, cx);
                cx.stop_propagation();
            }
            return; // the input handles its own keys
        }
        if self.commit_open && self.commit.as_ref().is_some_and(|panel| panel.list_focused) {
            self.commit_key(event, window, cx);
            cx.stop_propagation();
            return;
        }
        let m = event.keystroke.modifiers;
        let plain = !(m.control || m.alt || m.platform || m.shift);
        let in_tree = self.tree_focused && self.tree_visible;
        let idle = in_tree || self.viewer.as_ref().is_none_or(Viewer::awaits_command);
        if event.keystroke.key == "space" && plain && idle {
            if self.space_twice() {
                self.open_popup(window, cx);
            }
            cx.stop_propagation();
            return;
        }
        self.last_space = None;
        if in_tree {
            self.tree_key(event, window, cx);
            cx.stop_propagation();
            return;
        }
        if self.completion_key(event, cx) {
            self.resolve_selected(cx);
            cx.stop_propagation();
            cx.notify();
            return;
        }
        let (Some(viewer), Some(key)) = (&mut self.viewer, vim_key(event)) else {
            return;
        };
        // the system clipboard is the register: pastes read it, yanks and deletes write it
        if viewer.may_paste(key)
            && let Some(text) = cx.read_from_clipboard().and_then(|item| item.text())
        {
            viewer.offer_clipboard(&text);
        }
        let was_inserting = viewer.inserting();
        let effect = viewer.handle_key(key);
        viewer.settle_popups();
        if let Some(text) = viewer.take_yank() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
        self.wait_which_key(cx);
        self.signature_as_typed(key, cx);
        // the key that enters Insert mode (`i`, `a`, `o`) is not typed text: no popup for it
        if was_inserting {
            self.complete_as_typed(key, cx);
        } else {
            self.cancel_completion();
        }
        self.ghost_as_typed(cx);
        self.resolve_selected(cx);
        if key == zide_vim::Key::Esc && self.find.is_some() {
            self.close_find(window, cx);
        }
        if effect == Effect::OpenFind {
            self.open_find(false, window, cx);
        }
        if effect == Effect::GoToDefinition {
            self.go_to_definition(cx);
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// The keys of the keymap group the editor waits in (`d`, `ci`, `z`), if any.
    fn waiting_group(&self) -> Option<Vec<zide_vim::Key>> {
        self.viewer.as_ref()?.waiting_group()
    }

    /// After a key in the editor: when a command is left half typed, the key hints panel shows
    /// what can finish it once [`which_key::DELAY`] passes without another key. A key that
    /// stays in the same group (a count typed after `d`) keeps the panel as it is.
    fn wait_which_key(&mut self, cx: &mut Context<Self>) {
        let group = self.waiting_group();
        if group.is_some() && self.which_key.as_ref().map(|(keys, _)| keys) == group.as_ref() {
            return;
        }
        let Some(group) = group else {
            self.which_key = None;
            return;
        };
        self.which_key = Some((group.clone(), false));
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(which_key::DELAY).await;
            let _ = this.update(cx, |this, cx| {
                let still = this.waiting_group();
                if let Some((waiting, shown)) = &mut this.which_key
                    && *waiting == group
                    && still.as_ref() == Some(waiting)
                {
                    *shown = true;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The key hints panel, when its delay is over and the editor still waits in the same
    /// group (a click may have dropped the command since).
    fn which_key_panel(&self) -> Option<Div> {
        let (waiting, true) = self.which_key.as_ref()? else {
            return None;
        };
        let viewer = self.viewer.as_ref()?;
        if viewer.waiting_group().as_ref() != Some(waiting) {
            return None;
        }
        let (group, next) = viewer.hints()?;
        Some(
            div()
                .absolute()
                .bottom_2()
                .right_4()
                .child(which_key::render(group, &next)),
        )
    }

    /// The keys of the completion popup, and Ctrl+Space to open it, ahead of the editor's:
    /// Up/Down or Ctrl+N/Ctrl+P move, Enter accepts (Tab is for the model's suggestion). True when the key was one of them.
    fn completion_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) -> bool {
        let Some(viewer) = &mut self.viewer else {
            return false;
        };
        let m = event.keystroke.modifiers;
        let plain = !(m.control || m.alt || m.platform || m.shift);
        let ctrl = m.control && !(m.alt || m.platform || m.shift);
        let key = event.keystroke.key.as_str();
        if ctrl && key == "space" && viewer.inserting() {
            self.request_completion(CompletionTrigger::Invoked, true, cx);
            return true;
        }
        if viewer.completion_state().is_none() {
            return false; // Tab is the `SwitchTab` action, which takes a suggestion
        }
        let step = match key {
            "down" if plain => 1,
            "up" if plain => -1,
            "n" if ctrl => 1,
            "p" if ctrl => -1,
            "enter" if plain => {
                self.accept_completion(None, cx);
                return true;
            }
            _ => return false,
        };
        viewer.move_completion(step);
        true
    }

    /// After a key typed in the editor: asks for completion when a word grows or a trigger
    /// character (`.`) is typed, unless the open popup already holds every item; anything else
    /// gives up on the question in flight.
    fn complete_as_typed(&mut self, key: zide_vim::Key, cx: &mut Context<Self>) {
        use zide_vim::Key;
        let Some(viewer) = &self.viewer else {
            return;
        };
        if !viewer.inserting() {
            return self.cancel_completion();
        }
        let open = viewer.completion_state();
        let triggers = self
            .open_file_server()
            .map(|(.., client)| client.completion_triggers().to_vec())
            .unwrap_or_default();
        let trigger = match key {
            Key::Char(c) if c.is_alphanumeric() || matches!(c, '_' | '$') => match open {
                Some(true) => return, // the popup narrows itself down
                Some(false) => CompletionTrigger::Incomplete,
                None => CompletionTrigger::Invoked,
            },
            // a space or a quote some servers list would open the popup all the time
            Key::Char(c) if !c.is_whitespace() && triggers.contains(&c.to_string()) => {
                CompletionTrigger::Character(c)
            }
            Key::Backspace if open == Some(false) => CompletionTrigger::Incomplete,
            Key::Backspace if open.is_some() => return,
            _ => return self.cancel_completion(),
        };
        self.request_completion(trigger, false, cx);
    }

    /// Asks the open file's language server what fits at the caret, a moment after the last
    /// key, and opens the popup with the answer unless typing moved off the word meanwhile.
    /// Without a server, or when it offers nothing for a word, the project's symbols and the
    /// file's words stand in (see [`completion::local_completion`]); `by_hand` (Ctrl+Space)
    /// offers them in any file, typing only in code. A newer question cancels this one.
    fn request_completion(
        &mut self,
        trigger: CompletionTrigger,
        by_hand: bool,
        cx: &mut Context<Self>,
    ) {
        self.cancel_completion();
        let server = self.open_file_server();
        let Some(viewer) = &self.viewer else {
            return;
        };
        let Some(point) = viewer.completion_point() else {
            return;
        };
        let file = viewer.path().to_string();
        // prose would pop words up at every key
        if server.is_none() && !by_hand && zide_stubs::language_for_path(&file).is_none() {
            return;
        }
        let asked = Arc::new(AtomicBool::new(false));
        self.completion_asked = Some(asked.clone());
        let text = viewer.text();
        let project = self.symbols.clone().zip(self.index.clone());
        let server_name = server.as_ref().map(|(spec, ..)| spec.name);
        cx.spawn(async move |this, cx| {
            // a burst of keys asks once, after the last of them
            cx.background_executor()
                .timer(Duration::from_millis(30))
                .await;
            if asked.load(Ordering::Relaxed) {
                return;
            }
            let outcome = cx
                .background_executor()
                .spawn({
                    let asked = asked.clone();
                    let file = file.clone();
                    async move {
                        let answer = match &server {
                            Some((_, language, path, client)) => {
                                client.sync(path, language, &text)?;
                                let (line, character) = (point.line, point.character);
                                client.completion(path, line, character, trigger, &asked)?
                            }
                            None => zide_lsp::Completion::default(),
                        };
                        // after `.` the words of the file would only be noise
                        if !answer.items.is_empty()
                            || matches!(trigger, CompletionTrigger::Character(_))
                        {
                            return Ok(answer);
                        }
                        let typed: String = text
                            .chars()
                            .skip(point.start)
                            .take(point.cursor - point.start)
                            .collect();
                        let project = project.as_ref().map(|(store, index)| (&**store, &**index));
                        Ok::<_, LspError>(completion::local_completion(
                            &text,
                            point.start..point.cursor,
                            &typed,
                            &file,
                            project,
                        ))
                    }
                })
                .await;
            this.update(cx, |this, cx| {
                if matches!(outcome, Err(LspError::Closed | LspError::Io(_)))
                    && let Some(name) = server_name
                {
                    this.lsp.remove(name);
                }
                if asked.load(Ordering::Relaxed) {
                    return; // a newer question took over
                }
                this.completion_asked = None;
                let (Ok(completion), Some(viewer)) =
                    (outcome, this.viewer.as_mut().filter(|v| v.path() == file))
                else {
                    return;
                };
                viewer.show_completion(completion, point.start);
                this.resolve_selected(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// After a key typed in the editor: asks for the signature of the call when a character the
    /// server lists opens or moves through one (`(`, `,`), and again at any edit while a
    /// signature is up, so its parameter follows the cursor and it goes once the call is left.
    fn signature_as_typed(&mut self, key: zide_vim::Key, cx: &mut Context<Self>) {
        use zide_vim::Key;
        let Some(viewer) = &self.viewer else {
            return;
        };
        if !viewer.inserting() {
            return cancel(&mut self.signature_asked);
        }
        let shown = viewer.signature_shown();
        let Some((.., client)) = self.open_file_server() else {
            return;
        };
        let (triggers, retriggers) = client.signature_triggers();
        let listed = |c: char, list: &[String]| list.iter().any(|t| t.chars().eq([c]));
        let trigger = match key {
            Key::Char(c) if listed(c, triggers) || (shown && listed(c, retriggers)) => Some(c),
            Key::Char(_) | Key::Backspace if shown => None,
            _ => return,
        };
        self.request_signature(trigger, shown, cx);
    }

    /// Asks the open file's language server for the signature of the call at the caret, a
    /// moment after the last key; a newer question cancels this one.
    fn request_signature(&mut self, trigger: Option<char>, shown: bool, cx: &mut Context<Self>) {
        cancel(&mut self.signature_asked);
        let (Some((spec, language, path, client)), Some(viewer)) =
            (self.open_file_server(), &self.viewer)
        else {
            return;
        };
        let Some(point) = viewer.completion_point() else {
            return;
        };
        let asked = Arc::new(AtomicBool::new(false));
        self.signature_asked = Some(asked.clone());
        let text = viewer.text();
        let file = viewer.path().to_string();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(30))
                .await;
            if asked.load(Ordering::Relaxed) {
                return;
            }
            let outcome = cx
                .background_executor()
                .spawn({
                    let asked = asked.clone();
                    async move {
                        client.sync(&path, language, &text)?;
                        let (line, character) = (point.line, point.character);
                        client.signature_help(&path, line, character, trigger, shown, &asked)
                    }
                })
                .await;
            this.update(cx, |this, cx| {
                if matches!(outcome, Err(LspError::Closed | LspError::Io(_))) {
                    this.lsp.remove(spec.name);
                }
                if asked.load(Ordering::Relaxed) {
                    return; // a newer question took over
                }
                this.signature_asked = None;
                if let (Ok(hint), Some(viewer)) =
                    (outcome, this.viewer.as_mut().filter(|v| v.path() == file))
                {
                    viewer.show_signature(hint, point.line as usize);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Accepts the selected completion item (the `pick`-th row, for a click). An item the
    /// server had not filled in yet is resolved afterwards, and the edits it brings then (the
    /// import TypeScript adds for an auto-imported name) go in when they arrive.
    fn accept_completion(&mut self, pick: Option<usize>, cx: &mut Context<Self>) -> bool {
        let Some(viewer) = &mut self.viewer else {
            return false;
        };
        if let Some(index) = pick {
            viewer.select_completion(index);
        }
        // one that already brings its edits has them applied now: asking again would double them
        let unresolved = viewer
            .completion_to_resolve()
            .map(|(_, item)| item)
            .filter(|item| item.additional_edits().is_empty());
        if !viewer.accept_completion() {
            return false;
        }
        let at = viewer.cursor_place();
        let file = viewer.path().to_string();
        self.cancel_completion();
        cancel(&mut self.resolve_asked);
        let (Some(item), Some((spec, .., client))) = (unresolved, self.open_file_server()) else {
            return true;
        };
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move { client.resolve_completion(&item, &AtomicBool::new(false)) })
                .await;
            this.update(cx, |this, cx| {
                if matches!(outcome, Err(LspError::Closed | LspError::Io(_))) {
                    this.lsp.remove(spec.name);
                }
                if let (Ok(Some(resolved)), Some(viewer)) =
                    (outcome, this.viewer.as_mut().filter(|v| v.path() == file))
                    && viewer.apply_late_edits(resolved.additional_edits(), at)
                {
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
        true
    }

    /// Asks the server to fill in the selected completion item (its documentation, and the
    /// import TypeScript adds only then), once it stays selected for a moment.
    fn resolve_selected(&mut self, cx: &mut Context<Self>) {
        cancel(&mut self.resolve_asked);
        let (Some((spec, .., client)), Some(viewer)) = (self.open_file_server(), &self.viewer)
        else {
            return;
        };
        let Some((index, item)) = viewer.completion_to_resolve() else {
            return;
        };
        let asked = Arc::new(AtomicBool::new(false));
        self.resolve_asked = Some(asked.clone());
        let file = viewer.path().to_string();
        cx.spawn(async move |this, cx| {
            // moving through the list asks only for the row it stops on
            cx.background_executor()
                .timer(Duration::from_millis(80))
                .await;
            if asked.load(Ordering::Relaxed) {
                return;
            }
            let label = item.label.clone();
            let outcome = cx
                .background_executor()
                .spawn({
                    let asked = asked.clone();
                    async move { client.resolve_completion(&item, &asked) }
                })
                .await;
            this.update(cx, |this, cx| {
                if matches!(outcome, Err(LspError::Closed | LspError::Io(_))) {
                    this.lsp.remove(spec.name);
                }
                if asked.load(Ordering::Relaxed) {
                    return; // the selection moved on, or a newer question took over
                }
                this.resolve_asked = None;
                if let Some(viewer) = this.viewer.as_mut().filter(|v| v.path() == file) {
                    // a failed answer is not asked again: the row shows what it has
                    viewer.resolved_completion(index, outcome.ok().flatten(), &label);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn cancel_completion(&mut self) {
        cancel(&mut self.completion_asked);
    }

    fn switch_tab(&mut self, cx: &mut Context<Self>) {
        if let Some(popup) = &mut self.popup {
            let next = popup.tab.next();
            self.show_tab(next, cx);
        }
    }

    fn show_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
        if tab != Tab::Themes {
            self.end_theme_preview(cx);
        }
        if let Some(popup) = &mut self.popup {
            if tab == Tab::Themes {
                popup.preview.begin(theme::current());
            }
            popup.tab = tab;
            popup.selected = 0;
        }
        self.search_again(cx);
    }

    /// Shows the theme of the selected Themes row, at once.
    fn preview_theme(&mut self, cx: &mut Context<Self>) {
        let Some(popup) = self.popup.as_ref().filter(|p| p.tab == Tab::Themes) else {
            return;
        };
        if let Some(&chosen) = popup.themes.get(popup.selected)
            && !std::ptr::eq(chosen, theme::current())
        {
            apply_theme(chosen, cx);
        }
    }

    /// Goes back to the theme in use before the Themes tab showed others (Esc, or the popup
    /// closing or leaving the tab without Enter).
    fn end_theme_preview(&mut self, cx: &mut Context<Self>) {
        if let Some(before) = self.popup.as_mut().and_then(|p| p.preview.cancel()) {
            apply_theme(before, cx);
        }
    }

    /// Enter on the Themes tab: keeps the theme shown and saves it in the settings.
    fn keep_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.preview_theme(cx);
        if let Some(popup) = &mut self.popup {
            popup.preview.keep();
        }
        self.close_popup(window, cx);
        if let Err(why) = settings::set_theme(&theme::current().name) {
            self.notify(
                Notification::warning(why).title("Could not save the theme"),
                cx,
            );
        }
    }

    /// Flips a text option from the Actions tab: shows the Text tab and clears the query typed
    /// to find the action, which would otherwise become the text pattern.
    fn toggle_text_option(&mut self, toggle: fn(&mut TextOptions), cx: &mut Context<Self>) {
        if let Some(popup) = &mut self.popup {
            popup.tab = Tab::Text;
            popup.selected = 0;
        }
        self.toggle_option(toggle, cx);
    }

    fn open_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.popup.as_ref().is_some_and(|p| p.tab == Tab::Actions) {
            return self.run_selected_action(window, cx);
        }
        if self.popup.as_ref().is_some_and(|p| p.tab == Tab::Themes) {
            return self.keep_theme(window, cx);
        }
        if let Some(popup) = self.popup.as_ref().filter(|p| p.tab == Tab::Projects) {
            if let Some(project) = popup.projects.get(popup.selected).cloned() {
                self.close_popup(window, cx);
                cx.emit(ProjectRequested(project));
            }
            return;
        }
        let (Some(popup), Some(index)) = (&self.popup, &self.index) else {
            return;
        };
        let target = match popup.tab {
            Tab::Files | Tab::Recent => popup
                .files
                .get(popup.selected)
                .map(|hit| (hit.index, FileQuery::parse(&popup.query).line)),
            Tab::Text => popup
                .text
                .get(popup.selected)
                .map(|hit| (hit.file, Some(hit.line as u32))),
            Tab::Symbols => popup.symbols.get(popup.selected).and_then(|hit| {
                let symbol = self.symbols.as_ref()?.symbol(hit.entry);
                Some((symbol.file, Some(symbol.node.line)))
            }),
            Tab::Actions | Tab::Projects | Tab::Themes => None,
        };
        if let Some((file, line)) = target {
            let path = index.paths()[file].clone();
            self.open_file(&path, line, cx);
            self.close_popup(window, cx);
        }
    }

    /// Shows `path`, parking the open file with its cursor and undo history. A parked file
    /// comes back as it was, unless it changed on disk in the meantime.
    fn open_file(&mut self, path: &str, line: Option<u32>, cx: &mut Context<Self>) {
        // opening the file already shown is no jump, unless it goes to a line
        if self
            .viewer
            .as_ref()
            .is_some_and(|viewer| viewer.path() != path || line.is_some())
        {
            self.record_jump();
        }
        self.show_file(path, line, cx);
    }

    /// The place of the cursor in the open file.
    fn current_place(&self) -> Option<nav::Place> {
        let viewer = self.viewer.as_ref()?;
        let (line, column) = viewer.cursor_spot();
        Some(nav::Place {
            path: viewer.path().to_string(),
            line,
            column,
        })
    }

    /// The cursor is about to jump: Back will return to where it is now.
    fn record_jump(&mut self) {
        if let Some(place) = self.current_place() {
            self.nav.record(place);
        }
    }

    /// The mouse's back and forward buttons: moves the cursor to the previous or next place of
    /// the history, opening its file if needed. Places in files that no longer exist are passed.
    fn navigate(&mut self, back: bool, cx: &mut Context<Self>) {
        if self.popup.is_some() {
            return;
        }
        let Some(current) = self.current_place() else {
            return;
        };
        loop {
            let step = if back {
                self.nav.back(current.clone())
            } else {
                self.nav.forward(current.clone())
            };
            let Some(place) = step else {
                return;
            };
            if place.path != current.path && !self.root.join(&place.path).is_file() {
                continue;
            }
            if place.path != current.path {
                self.show_file(&place.path, None, cx);
            }
            if let Some(viewer) = &mut self.viewer {
                viewer.go_to_spot(place.line, place.column);
            }
            cx.notify();
            return;
        }
    }

    /// Shows `path` without touching the navigation history.
    fn show_file(&mut self, path: &str, line: Option<u32>, cx: &mut Context<Self>) {
        self.autosave(cx);
        self.warm_server(path, cx);
        // every way of opening a file (popup, tree) counts as a recent one
        if let Some(file) = self
            .index
            .as_ref()
            .and_then(|index| index.paths().iter().position(|p| p == path))
        {
            self.recent.retain(|&i| i != file);
            self.recent.insert(0, file);
            self.recent.truncate(MAX_RECENT);
            self.sync_chat_files(cx);
        }
        self.remember_view();
        if let Some(old) = self.viewer.take() {
            self.parked.insert(old.path().to_string(), old);
            if self.parked.len() > MAX_RECENT
                && let Some(oldest) = self.parked.keys().find(|k| k.as_str() != path).cloned()
            {
                self.parked.remove(&oldest);
            }
        }
        let (mut viewer, reopened) = match self.parked.remove(path) {
            Some(parked) if !parked.is_stale() => (parked, false),
            _ => (Viewer::open(&self.root, path), true),
        };
        if let Some(line) = line {
            viewer.go_to_line(line);
        }
        viewer.set_font_size(self.font_size);
        viewer.set_minimap(self.minimap);
        // a file read again starts where it was left, unless it was opened at a line
        if line.is_none()
            && reopened
            && let Some(view) = session::view(&self.root, path)
        {
            viewer.restore_view(view);
        }
        let large = reopened && viewer.is_plain();
        self.viewer = Some(viewer);
        if large {
            self.notify(
                Notification::warning(format!(
                    "This file has more than {} lines. Syntax highlighting, folding and the \
                     outline are off to keep editing fast.",
                    viewer::SYNTAX_LINE_LIMIT
                ))
                .title("Large file"),
                cx,
            );
        }
        let keymap_errors = settings::take_keymap_errors();
        if !keymap_errors.is_empty() {
            // the first file opened is the first time the keys matter
            self.notify(
                Notification::warning(format!(
                    "These entries were left out and the default keys kept:\n{}",
                    keymap_errors.join("\n")
                ))
                .title("Keymap in settings.json"),
                cx,
            );
        }
        self.refresh_git(cx);
        session::remember_file(&self.root, path);
        self.tree.reveal(path);
        self.tree_focused = false; // a file was opened: the keys are the editor's
        self.scroll_tree_to_selection();
        if self.find.is_some() {
            self.run_find(cx); // the panel stays open: search the new file
        }
    }

    /// Ctrl+wheel: a notch is a point of font size; a touchpad scrolls by pixels, so it
    /// zooms in proportion.
    fn zoom(&mut self, event: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        let dy = f32::from(event.delta.pixel_delta(window.line_height()).y);
        if dy == 0. {
            return;
        }
        let step = if event.delta.precise() {
            dy / 40.
        } else {
            dy.signum()
        };
        let Some(viewer) = &mut self.viewer else {
            return;
        };
        self.font_size =
            (self.font_size + step).clamp(viewer::MIN_FONT_SIZE, viewer::MAX_FONT_SIZE);
        viewer.set_font_size(self.font_size);
        viewer.set_minimap(self.minimap);
        session::remember_font_size(&self.root, self.font_size);
        cx.notify();
    }

    fn run_selected_action(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(popup) = &mut self.popup else {
            return;
        };
        let Some(hit) = popup.actions.get(popup.selected) else {
            return;
        };
        let (run, closes_popup, is_setting) = {
            let def = &self.registry[hit.index];
            (def.run, def.closes_popup, def.state.is_some())
        };
        if closes_popup {
            self.close_popup(window, cx);
        } else if !is_setting {
            // the query was typed to find the action, not to search with
            popup.query.clear();
            let input = popup.input.clone();
            input.update(cx, |state, cx| state.set_value("", window, cx));
        }
        run(self, window, cx);
    }

    /// Shows or hides the minimap of every file; the project remembers it.
    fn toggle_minimap(&mut self, cx: &mut Context<Self>) {
        self.minimap.toggle();
        session::remember_minimap(&self.root, self.minimap);
        if let Some(viewer) = &mut self.viewer {
            viewer.set_minimap(self.minimap);
        }
        cx.notify();
    }

    /// Lists or hides what git ignores, in the tree and the searches; the project remembers it.
    fn toggle_show_ignored(&mut self, cx: &mut Context<Self>) {
        self.show_ignored.toggle();
        session::remember_show_ignored(&self.root, self.show_ignored);
        self.rescan(cx);
        cx.notify();
    }

    /// Opens the branch switcher (the status bar's branch, or the Switch Branch action).
    fn open_branches(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay.merging() {
            return;
        }
        self.end_theme_preview(cx);
        self.popup = None;
        self.cancel_running_search();
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Search for branches"));
        let subscription = cx.subscribe(&input, |this, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change)
                && let Some(popup) = this.overlay.branches_mut()
            {
                popup.model.set_query(input.read(cx).value().as_ref());
                popup.reveal_selected();
                cx.notify();
            }
        });
        input.update(cx, |state, cx| state.focus(window, cx));
        // what the last run saw is shown at once; the branches are read again behind it
        let cached = session::branches(&self.root).unwrap_or_default();
        let popup = branches::BranchPopup {
            input,
            model: branches::Model::new(cached),
            scroll: UniformListScrollHandle::new(),
            loading: true,
            menu: None,
            _subscription: subscription,
        };
        popup.reveal_selected();
        self.overlay = Overlay::Branches(popup);
        let root = self.root.clone();
        cx.spawn(async move |this, cx| {
            let found = cx
                .background_executor()
                .spawn(async move {
                    let found = zide_git::branches(&root)?;
                    session::remember_branches(&root, &found);
                    Some(found)
                })
                .await;
            this.update(cx, |this, cx| match (found, this.overlay.branches_mut()) {
                (Some(found), Some(popup)) => {
                    popup.model.replace(found);
                    popup.loading = false;
                    popup.reveal_selected();
                    cx.notify();
                }
                (None, Some(_)) => {
                    this.overlay.close_branches();
                    let note = Notification::warning("This project is not a git repository.");
                    this.notify(note.title("Switch branch"), cx);
                }
                // closed before the branches arrived
                (_, None) => {}
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn close_branches(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.overlay.close_branches();
        self.focus.focus(window, cx);
        cx.notify();
    }

    /// Keys of the open branch switcher; the others go to its search box.
    fn branches_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(popup) = self.overlay.branches_mut() else {
            return;
        };
        if let Some(chosen) = popup.menu {
            return self.branch_menu_key(chosen, event.keystroke.key.as_str(), window, cx);
        }
        match event.keystroke.key.as_str() {
            "escape" => return self.close_branches_stopping(window, cx),
            "down" => popup.model.move_by(1),
            "up" => popup.model.move_by(-1),
            "pagedown" => popup.model.move_by(10),
            "pageup" => popup.model.move_by(-10),
            "right" if popup.model.selected_target().is_some() => {
                return self.open_branch_menu(None, cx);
            }
            "right" => popup.model.fold(true),
            "left" => popup.model.fold(false),
            "enter" => {
                let row = popup.model.selected();
                return self.activate_branch_row(row, window, cx);
            }
            _ => return,
        }
        popup.reveal_selected();
        cx.stop_propagation();
        cx.notify();
    }

    fn close_branches_stopping(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_branches(window, cx);
        cx.stop_propagation();
    }

    /// A click or Enter on `row` of the switcher: opens a folder, or checks out a branch.
    fn activate_branch_row(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(popup) = self.overlay.branches_mut() else {
            return;
        };
        popup.menu = None;
        popup.model.select(row);
        match popup.model.activate() {
            Some(target) => {
                self.close_branches(window, cx);
                self.switch_branch(target, cx);
            }
            None => {
                popup.reveal_selected();
                cx.notify();
            }
        }
        cx.stop_propagation();
    }

    /// Checks `target` out in the background, then reads the project and the branch again.
    fn switch_branch(&mut self, target: zide_git::Switch, cx: &mut Context<Self>) {
        self.git_task(
            "Could not switch branch",
            None,
            move |root| zide_git::switch(&root, &target),
            cx,
        );
    }

    /// Find Action → *Fetch*: brings every remote's branches and tags, and keeps which tags the
    /// remote of the current branch has, for the menus of the git log.
    fn fetch(&mut self, cx: &mut Context<Self>) {
        let branch = self.git.branch_name();
        self.git_task(
            "Could not fetch",
            Some("Fetched every remote".into()),
            move |root| {
                zide_git::fetch(&root)?;
                let remote = zide_git::push_remote(&root, &branch)?;
                let tags = zide_git::remote_tags(&root, &remote)?;
                session::remember_remote_tags(&root, &remote, &tags);
                Ok(())
            },
            cx,
        );
    }

    /// Runs `operation` on the repository in the background. When it works, the project and the
    /// branch are read again (the files may have changed under the editor) and `done` is
    /// announced; when it does not, git's reason is shown under `failure`.
    fn git_task(
        &mut self,
        failure: &'static str,
        done: Option<String>,
        operation: impl FnOnce(PathBuf) -> Result<(), String> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        self.autosave(cx); // the edits are in the files git may be about to change
        let root = self.root.clone();
        self.begin_busy("Running git...", cx);
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let result = operation(root.clone());
                    if result.is_ok()
                        && let Some(found) = zide_git::branches(&root)
                    {
                        session::remember_branches(&root, &found);
                    }
                    // a merge, rebase, cherry-pick... that clashes leaves files to resolve
                    let left = result
                        .is_err()
                        .then(|| zide_git::conflicts(&root))
                        .flatten();
                    (result, left, zide_git::branch_status(&root))
                })
                .await;
            let (result, left, status) = outcome;
            let window = this.update(cx, |this, cx| {
                this.end_busy("Running git...", cx);
                match result {
                    Ok(()) => {
                        this.after_git(true, status, true, cx);
                        if let Some(done) = done {
                            this.notify(Notification::success(done), cx);
                        }
                        cx.notify();
                    }
                    Err(why) => {
                        // a cherry-pick that clashes leaves the repository half way, and the
                        // files hold conflict markers
                        this.after_git(false, status, left.is_some(), cx);
                        if left.is_some() {
                            this.notify(
                                Notification::info("Resolve the conflicts to continue")
                                    .title(failure),
                                cx,
                            );
                        } else {
                            this.notify(Notification::error(why).title(failure), cx);
                        }
                    }
                }
                this.window
            });
            // the dialog takes the keyboard, which needs the window
            if let (Ok(window), Some(found)) = (window, left) {
                cx.update_window(window, |_, window, cx| {
                    this.update(cx, |this, cx| this.show_conflicts(found, window, cx))
                })
                .ok();
            }
        })
        .detach();
    }

    /// Reads back what a git operation changed: the commit panel (`ok`: the operation went
    /// through), the gutter (it compares with the new HEAD), the branch, the history and, when
    /// `files`, the project's files.
    pub(crate) fn after_git(
        &mut self,
        ok: bool,
        status: Option<zide_git::BranchStatus>,
        files: bool,
        cx: &mut Context<Self>,
    ) {
        self.commit_finished(ok, cx);
        self.refresh_git(cx);
        self.git.set_branch(status);
        if files {
            self.rescan(cx);
        }
        self.reload_log(cx);
    }

    /// Opens the menu of the selected branch (of `row` when given: a right click selects it).
    fn open_branch_menu(&mut self, row: Option<usize>, cx: &mut Context<Self>) {
        let Some(popup) = self.overlay.branches_mut() else {
            return;
        };
        if let Some(row) = row {
            popup.model.select(row);
        }
        if popup.model.selected_target().is_some() {
            popup.menu = Some(0);
            cx.stop_propagation();
            cx.notify();
        }
    }

    /// The keys while a branch's menu is open: they are the menu's, not the switcher's.
    fn branch_menu_key(
        &mut self,
        chosen: usize,
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(popup) = self.overlay.branches_mut() else {
            return;
        };
        let entries = popup
            .model
            .selected_target()
            .map(|target| branches::menu_entries(&target))
            .unwrap_or_default();
        match key {
            "down" => popup.menu = Some((chosen + 1).min(entries.len().saturating_sub(1))),
            "up" => popup.menu = Some(chosen.saturating_sub(1)),
            "left" | "escape" => popup.menu = None,
            "enter" => {
                if let Some((_, action)) = entries.into_iter().nth(chosen) {
                    self.branch_action(action, window, cx);
                }
            }
            _ => {}
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// An entry of a branch's context menu.
    fn branch_action(
        &mut self,
        action: branches::BranchAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use branches::BranchAction as A;
        let existing = self
            .overlay
            .branches()
            .map(|popup| popup.model.local_names())
            .unwrap_or_default();
        self.close_branches(window, cx);
        match action {
            A::NewFrom(start) => {
                let from = start.clone();
                self.ask_name(
                    branches::NameKind::Branch,
                    "New Branch",
                    "Create",
                    String::new(),
                    existing,
                    move |this, name, cx| {
                        let done = format!("Created '{name}' from '{from}'");
                        this.git_task(
                            "Could not create the branch",
                            Some(done),
                            {
                                let from = from.clone();
                                move |root| zide_git::create_branch(&root, &name, &from)
                            },
                            cx,
                        );
                    },
                    window,
                    cx,
                );
            }
            A::Rename(old) => {
                let initial = old.clone();
                self.ask_name(
                    branches::NameKind::Branch,
                    "Rename Branch",
                    "Rename",
                    initial,
                    existing,
                    move |this, name, cx| {
                        let done = format!("Renamed '{old}' to '{name}'");
                        let old = old.clone();
                        this.git_task(
                            "Could not rename the branch",
                            Some(done),
                            move |root| zide_git::rename_branch(&root, &old, &name),
                            cx,
                        );
                    },
                    window,
                    cx,
                );
            }
            A::Update(name) => self.update_branch(name, cx),
            A::Push(name) => self.confirm_push(name, window, cx),
        }
    }

    /// Brings the local branch `name` up to date with its upstream, forward only.
    fn update_branch(&mut self, name: String, cx: &mut Context<Self>) {
        let checked_out = self.git.is_checked_out(&name);
        let done = format!("Updated '{name}'");
        self.git_task(
            "Could not update the branch",
            Some(done),
            move |root| zide_git::update_branch(&root, &name, checked_out),
            cx,
        );
    }

    /// Asks for a branch or tag name in a dialog, and runs `then` with it when it is a good one.
    #[allow(clippy::too_many_arguments)]
    fn ask_name(
        &mut self,
        kind: branches::NameKind,
        title: &'static str,
        ok_text: &'static str,
        initial: String,
        existing: Vec<String>,
        then: impl Fn(&mut Self, String, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let root = self.root.clone();
        let view =
            cx.new(|cx| branches::NameDialog::new(kind, root, existing, &initial, window, cx));
        let workspace = cx.entity();
        let then = std::rc::Rc::new(then);
        let first = std::cell::Cell::new(true);
        window.open_alert_dialog(cx, move |alert, window, cx| {
            if first.replace(false) {
                view.update(cx, |dialog, cx| dialog.focus(window, cx));
            }
            let (view, workspace, then) = (view.clone(), workspace.clone(), then.clone());
            alert
                .title(title)
                .child(view.clone())
                .ok_text(ok_text)
                .show_cancel(true)
                .on_ok(move |_, _, cx| {
                    // a name that is not good keeps the dialog open, with the reason in it
                    let Some(name) = view.update(cx, |dialog, cx| dialog.submit(cx)) else {
                        return false;
                    };
                    workspace.update(cx, |this, cx| then(this, name, cx));
                    true
                })
        });
    }

    /// Pushing publishes commits: it is confirmed, and says where they go.
    fn confirm_push(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        let remote = match zide_git::push_remote(&self.root, &name) {
            Ok(remote) => remote,
            Err(why) => {
                let note = Notification::error(why).title("Could not push the branch");
                return self.notify(note, cx);
            }
        };
        let workspace = cx.entity();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (workspace, name, remote) = (workspace.clone(), name.clone(), remote.clone());
            alert
                .title("Push Branch")
                .description(format!("Push '{name}' to '{remote}'?"))
                .ok_text("Push")
                .show_cancel(true)
                .on_ok(move |_, _, cx| {
                    let (name, remote) = (name.clone(), remote.clone());
                    workspace.update(cx, |this, cx| {
                        let done = format!("Pushed '{name}' to '{remote}'");
                        this.git_task(
                            "Could not push the branch",
                            Some(done),
                            move |root| zide_git::push_branch(&root, &name, &remote),
                            cx,
                        );
                    });
                    true
                })
        });
    }

    fn close_popup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.end_theme_preview(cx);
        self.cancel_running_search();
        self.popup = None;
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn cancel_running_search(&mut self) {
        if let Some(cancel) = self.cancel_search.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.search_generation += 1;
    }

    /// Searches again for the popup's current query and tab, on background threads.
    /// Typing again cancels the running search and drops its results, so the UI thread
    /// never waits and never shows stale hits.
    fn search_again(&mut self, cx: &mut Context<Self>) {
        self.cancel_running_search();
        if let Some(popup) = self.popup.as_mut().filter(|p| p.tab == Tab::Projects) {
            // a short list read from disk: matched here, and it does not wait for the index
            popup.projects = Arc::new(matching_projects(&self.root, &popup.query));
            popup.select(0);
            return cx.notify();
        }
        if let Some(popup) = self.popup.as_mut().filter(|p| p.tab == Tab::Themes) {
            // the theme shown stays selected while it matches what is typed
            popup.themes = Arc::new(matching_themes(theme::all(), &popup.query));
            popup.select(theme_row(&popup.themes, theme::current()));
            self.preview_theme(cx);
            return cx.notify();
        }
        let (Some(popup), Some(index)) = (&mut self.popup, self.index.clone()) else {
            cx.notify();
            return;
        };
        let query = popup.query.clone();
        let generation = self.search_generation;
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel_search = Some(cancel.clone());

        match popup.tab {
            Tab::Files if query.trim().is_empty() => {
                // nothing typed yet: recent files first, then the first files
                popup.files = Arc::new(
                    self.recent
                        .iter()
                        .copied()
                        .chain((0..index.len()).filter(|i| !self.recent.contains(i)))
                        .take(MAX_FILE_RESULTS)
                        .map(|index| FileHit {
                            index,
                            score: 0,
                            fragments: Vec::new(),
                        })
                        .collect(),
                );
                popup.select(0);
                cx.notify();
            }
            Tab::Recent => {
                // at most MAX_RECENT files: matched here, synchronously, in a small index of their own
                let paths = self
                    .recent
                    .iter()
                    .map(|&i| index.paths()[i].clone())
                    .collect();
                let recent_index = FileIndex::new(paths);
                let hits = if query.trim().is_empty() {
                    (0..recent_index.len())
                        .map(|index| FileHit {
                            index,
                            score: 0,
                            fragments: Vec::new(),
                        })
                        .collect()
                } else {
                    search_files(&recent_index, &FileQuery::parse(&query), MAX_RECENT)
                };
                popup.files = Arc::new(
                    hits.into_iter()
                        .map(|hit| FileHit {
                            index: self.recent[hit.index],
                            ..hit
                        })
                        .collect(),
                );
                // like IntelliJ: the first row is the open file, so Enter goes back to the one
                // before. Decided here, not in `show_tab`, because background work (indexing)
                // searches again later and would reset the selection to the first row.
                let keep = if query.trim().is_empty() { 1 } else { 0 };
                popup.select(keep.min(popup.len().saturating_sub(1)));
                cx.notify();
            }
            Tab::Files => {
                let recent = self.recent.clone();
                self.search_files(query, recent, index, generation, cancel, cx)
            }
            Tab::Symbols => {
                popup.symbols = Arc::default();
                popup.select(0);
                cx.notify();
                if let (false, Some(symbols)) = (query.trim().is_empty(), self.symbols.clone()) {
                    self.search_symbols(query, symbols, generation, cancel, cx);
                }
            }
            Tab::Projects | Tab::Themes => {}
            Tab::Actions => {
                let conflicted = self.git.has_conflicts();
                let hits = search_actions(&self.action_texts, &query, usize::MAX);
                popup.actions = Arc::new(
                    hits.into_iter()
                        .filter(|hit| conflicted || !self.registry[hit.index].only_when_conflicted)
                        .collect(),
                );
                popup.select(0);
                cx.notify();
            }
            Tab::Text => {
                popup.text = Arc::default();
                popup.text_status = String::new();
                popup.select(0);
                cx.notify();
                if !query.is_empty() {
                    let non_empty = |input: &Entity<InputState>| {
                        let value = input.read(cx).value().trim().to_string();
                        (!value.is_empty()).then_some(value)
                    };
                    let text_query = TextQuery {
                        pattern: query,
                        regex: popup.options.regex,
                        case_sensitive: popup.options.case_sensitive,
                        whole_word: popup.options.whole_word,
                        file_mask: non_empty(&popup.mask_input),
                        directory: non_empty(&popup.dir_input),
                    };
                    self.search_text(text_query, index, generation, cancel, cx);
                }
            }
        }
    }

    fn search_symbols(
        &mut self,
        query: String,
        symbols: Arc<StubStore>,
        generation: u64,
        cancel: Arc<AtomicBool>,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let started = Instant::now();
            let label = query.clone();
            let hits = cx
                .background_executor()
                .spawn(async move { search_symbols(&symbols, &query, MAX_SYMBOL_RESULTS, &cancel) })
                .await;
            let Some(hits) = hits else {
                return; // cancelled by a newer search
            };
            this.update(cx, |this, cx| {
                if this.search_generation != generation {
                    return;
                }
                eprintln!(
                    "symbols {label:?}: {} hits in {:?}",
                    hits.len(),
                    started.elapsed()
                );
                if let Some(popup) = &mut this.popup {
                    popup.symbols = Arc::new(hits);
                    popup.select(0);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn search_files(
        &mut self,
        query: String,
        recent: Vec<usize>,
        index: Arc<FileIndex>,
        generation: u64,
        cancel: Arc<AtomicBool>,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let started = Instant::now();
            let label = query.clone();
            let hits = cx
                .background_executor()
                .spawn(async move {
                    let query = FileQuery::parse(&query);
                    search_files_with_recent(&index, &query, MAX_FILE_RESULTS, &cancel, &recent)
                })
                .await;
            let Some(hits) = hits else {
                return; // cancelled by a newer search
            };
            this.update(cx, |this, cx| {
                if this.search_generation != generation {
                    return;
                }
                eprintln!(
                    "files {label:?}: {} hits in {:?}",
                    hits.len(),
                    started.elapsed()
                );
                if let Some(popup) = &mut this.popup {
                    popup.files = Arc::new(hits);
                    popup.select(0);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Streams hits: the background thread sends them in batches and the UI appends them
    /// as they arrive.
    fn search_text(
        &mut self,
        query: TextQuery,
        index: Arc<FileIndex>,
        generation: u64,
        cancel: Arc<AtomicBool>,
        cx: &mut Context<Self>,
    ) {
        let (tx, rx) = async_channel::unbounded::<TextMessage>();
        let root = self.root.clone();
        let label = query.pattern.clone();
        cx.background_executor()
            .spawn(async move {
                let result =
                    search_text(&index, &root, &query, MAX_TEXT_RESULTS, &cancel, |hits| {
                        let _ = tx.send_blocking(TextMessage::Hits(hits));
                    });
                let _ = tx.send_blocking(TextMessage::Done(result));
            })
            .detach();

        cx.spawn(async move |this, cx| {
            let started = Instant::now();
            let mut first_batch = true;
            while let Ok(message) = rx.recv().await {
                let keep_going = this
                    .update(cx, |this, cx| {
                        if this.search_generation != generation {
                            return false;
                        }
                        let Some(popup) = &mut this.popup else {
                            return false;
                        };
                        match message {
                            TextMessage::Hits(hits) => {
                                if first_batch {
                                    eprintln!(
                                        "text {label:?}: first batch after {:?}",
                                        started.elapsed()
                                    );
                                    first_batch = false;
                                }
                                Arc::make_mut(&mut popup.text).extend(hits);
                                popup.text_status =
                                    format!("{} hits · searching…", popup.text.len());
                            }
                            TextMessage::Done(Ok(total)) => {
                                eprintln!(
                                    "text {label:?}: {total} hits in {:?}",
                                    started.elapsed()
                                );
                                popup.text_status = format!("{total} hits");
                            }
                            TextMessage::Done(Err(e)) => popup.text_status = e.to_string(),
                        }
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    fn status(&self, popup: &Popup) -> String {
        match (&self.index, popup.tab) {
            (_, Tab::Actions) => format!("{} actions", popup.actions.len()),
            (_, Tab::Recent) => format!("{} recent files", popup.files.len()),
            (_, Tab::Projects) => format!("{} recent projects", popup.projects.len()),
            (_, Tab::Themes) => format!("{} themes", popup.themes.len()),
            (None, _) => format!("Indexing {}…", self.root.display()),
            (Some(_), Tab::Symbols) => match &self.symbols {
                None => "Indexing symbols…".into(),
                Some(symbols) => format!("{} symbols", symbols.len()),
            },
            (Some(index), Tab::Files) => format!("{} files · {}", index.len(), self.root.display()),
            (Some(_), Tab::Text) if popup.query.is_empty() => "Type text to search in files".into(),
            (Some(_), Tab::Text) if popup.note.is_empty() => popup.text_status.clone(),
            (Some(_), Tab::Text) => format!("{} · {}", popup.text_status, popup.note),
        }
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let started = Instant::now();
        self.remember_layout_if_changed(cx);
        let root = self.view(window, cx);
        let Some(meter) = &mut self.meter else {
            return root;
        };
        meter.frame(started, started.elapsed());
        root.child(
            div()
                .absolute()
                .top_1()
                .right_3()
                .px_2()
                .rounded_sm()
                .bg(rgba(0x000000b0))
                .text_xs()
                .text_color(rgb(theme::current().strong))
                .child(meter.label()),
        )
    }
}

impl Workspace {
    fn view(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Stateful<Div> {
        if let Some(viewer) = &mut self.viewer {
            viewer.tick(window);
        }
        self.request_highlights(cx);
        self.request_diagnostics(cx);

        let preview = self.markdown_preview(cx);
        let mut root = div()
            .id("workspace")
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(theme::current().background))
            .key_context("Workspace")
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &ToggleRegex, _, cx| {
                this.toggle_option(|o| o.regex = !o.regex, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleCase, _, cx| {
                this.toggle_option(|o| o.case_sensitive = !o.case_sensitive, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleWord, _, cx| {
                this.toggle_option(|o| o.whole_word = !o.whole_word, cx)
            }))
            .on_action(
                cx.listener(|this, _: &FindInFile, window, cx| this.open_find(false, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ReplaceInFile, window, cx| this.open_find(true, window, cx)),
            )
            .on_action(cx.listener(|this, _: &ReplaceAll, _, cx| this.replace_everywhere(cx)))
            .on_action(cx.listener(|this, _: &FindNext, window, cx| {
                this.step_or_open_find(true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &FindPrevious, window, cx| {
                this.step_or_open_find(false, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &GoToFile, window, cx| this.open_tab(Tab::Files, window, cx)),
            )
            .on_action(cx.listener(|this, _: &GoToSymbol, window, cx| {
                this.open_tab(Tab::Symbols, window, cx)
            }))
            .on_action(cx.listener(|this, _: &FindAction, window, cx| {
                this.open_tab(Tab::Actions, window, cx)
            }))
            .on_action(cx.listener(|this, _: &RecentFiles, window, cx| {
                this.open_tab(Tab::Recent, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &FindInFiles, window, cx| {
                    this.open_tab(Tab::Text, window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &ToggleProjectTree, window, cx| this.toggle_tree(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ToggleCommitPanel, window, cx| {
                    this.toggle_commit(window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &RevealOpenFile, _, cx| this.reveal_open_file(cx)))
            .on_action(cx.listener(|this, _: &AddToGit, _, cx| this.add_to_git(cx)))
            .on_action(
                cx.listener(|this, _: &ToggleGitLog, window, cx| this.open_git_log(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ToggleClaudeChat, window, cx| this.open_claude(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ToggleMarkdownPreview, _, cx| this.toggle_md_preview(cx)),
            )
            .on_action(cx.listener(|this, _: &NavigateBack, _, cx| this.navigate(true, cx)))
            .on_action(cx.listener(|this, _: &NavigateForward, _, cx| this.navigate(false, cx)))
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Back),
                cx.listener(|this, _: &MouseDownEvent, _, cx| this.navigate(true, cx)),
            )
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Forward),
                cx.listener(|this, _: &MouseDownEvent, _, cx| this.navigate(false, cx)),
            )
            .on_action(cx.listener(|this, _: &FindUsages, window, cx| this.find_usages(window, cx)))
            .on_action(cx.listener(|this, _: &GoToDefinition, _, cx| this.go_to_definition(cx)))
            .on_action(
                cx.listener(|this, _: &SwitchBranch, window, cx| this.open_branches(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &PushCommits, window, cx| this.toggle_push(window, cx)),
            )
            .on_action(cx.listener(|this, _: &PullBranch, window, cx| {
                this.toggle_git_op(zide_git::Op::Pull, window, cx)
            }))
            .on_action(cx.listener(|this, _: &MergeBranch, window, cx| {
                this.toggle_git_op(zide_git::Op::Merge, window, cx)
            }))
            .on_action(cx.listener(|this, _: &RebaseBranch, window, cx| {
                this.toggle_git_op(zide_git::Op::Rebase, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ReformatCode, _, cx| this.reformat(cx)))
            .on_action(
                cx.listener(|this, _: &FocusTree, window, cx| this.focus_tree(true, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &FocusEditor, window, cx| this.focus_tree(false, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ExtendSelection, _, cx| this.change_selection(true, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ShrinkSelection, _, cx| this.change_selection(false, cx)),
            )
            .on_action(cx.listener(|this, _: &CollapseRegion, _, cx| this.fold('c', cx)))
            .on_action(cx.listener(|this, _: &ExpandRegion, _, cx| this.fold('o', cx)))
            .on_action(cx.listener(|this, _: &CollapseAll, _, cx| this.fold('M', cx)))
            .on_action(cx.listener(|this, _: &ExpandAll, _, cx| this.fold('R', cx)))
            .on_action(cx.listener(|this, _: &NextMethod, _, cx| this.jump_to_method(true, cx)))
            .on_action(
                cx.listener(|this, _: &PreviousMethod, _, cx| this.jump_to_method(false, cx)),
            )
            .on_action(cx.listener(|this, _: &SwitchTab, window, cx| {
                if this.overlay.git_op().is_some() {
                    this.git_op_tab(window, cx);
                } else if this.overlay.push().is_some() {
                    this.push_switch_pane(cx);
                } else if this.center == Center::Log && this.popup.is_none() {
                    this.log_tab(window, cx);
                } else if this.popup.is_some() {
                    this.switch_tab(cx);
                } else if this.center == Center::Editor
                    && !this.tree_focused
                    && this.accept_ghost(cx)
                {
                    // the model's suggestion took it: this action runs before the key
                    // listeners, so they never see Tab
                } else {
                    this.commit_tab(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &CommitNow, window, cx| this.commit_now(window, cx)))
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if window.has_active_dialog(cx) {
                    // typing in a dialog is not for the editor or the tree; only the diff gives
                    // way to the search popup
                    let plain = event.keystroke.modifiers == Modifiers::default();
                    if this.diff_open
                        && event.keystroke.key == "space"
                        && plain
                        && this.space_twice()
                    {
                        window.close_all_dialogs(cx);
                        this.diff_open = false;
                        this.open_popup(window, cx);
                        cx.stop_propagation();
                    }
                    return;
                }
                this.diff_open = false;
                // an open git dialog takes the keys; the merge editor before the conflicts under it
                match &this.overlay {
                    Overlay::Conflicts(_, Some(_)) => return this.merge_key(event, window, cx),
                    Overlay::Conflicts(_, None) => return this.conflicts_key(event, window, cx),
                    Overlay::GitOp(_) => return this.git_op_key(event, window, cx),
                    Overlay::Push(_) => return this.push_key(event, window, cx),
                    Overlay::Branches(_) => return this.branches_key(event, window, cx),
                    Overlay::None => {}
                }
                let Some(popup) = &mut this.popup else {
                    // the chat's keys are seen earlier, by the interceptor
                    if this.commit_open && this.commit_focused(window, cx) {
                        if event.keystroke.key == "escape" {
                            this.focus_commit_list(window, cx); // out of the message, onto the files
                            cx.stop_propagation();
                        }
                    } else if this.center == Center::Log {
                        this.log_key(event, window, cx);
                    } else if this.center != Center::Chat {
                        this.editor_key(event, window, cx);
                    }
                    return;
                };
                match event.keystroke.key.as_str() {
                    "escape" => this.close_popup(window, cx),
                    "down" => popup.move_selection(1),
                    "up" => popup.move_selection(-1),
                    "pagedown" => popup.move_selection(10),
                    "pageup" => popup.move_selection(-10),
                    "enter" => this.open_selected(window, cx),
                    _ => return,
                }
                this.preview_theme(cx);
                cx.stop_propagation();
                cx.notify();
            }))
            .child(
                if self.center == Center::Log
                    && let Some(log) = &self.log
                {
                    log.clone().into_any_element()
                } else if self.center == Center::Chat
                    && let Some(chats) = &self.claude
                {
                    chats.clone().into_any_element()
                } else {
                    div()
                        .flex()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .children(self.tree_visible.then(|| self.project_tree(cx)))
                        .children(
                            (self.commit_open && self.commit.is_some()).then(|| self.commit_view(cx)),
                        )
                        .child(match &self.viewer {
                            Some(viewer) => div()
                                .relative()
                                .flex()
                                .flex_col()
                                .flex_1()
                                .min_w_0()
                                .h_full()
                                .text_color(rgb(theme::current().text))
                                .children(self.find_panel(cx))
                                .child(viewer.render(
                                    std::rc::Rc::new({
                                        let workspace = cx.entity();
                                        move |line, cx| {
                                            workspace.update(cx, |this, cx| {
                                                if let Some(viewer) = &mut this.viewer {
                                                    viewer.toggle_fold(line);
                                                    cx.notify();
                                                }
                                            });
                                        }
                                    }),
                                    std::rc::Rc::new({
                                        let workspace = cx.entity();
                                        move |over, cx| {
                                            workspace.update(cx, |this, cx| {
                                                if let Some(viewer) = &mut this.viewer
                                                    && viewer.set_hover(over)
                                                {
                                                    cx.notify();
                                                }
                                            });
                                        }
                                    }),
                                    std::rc::Rc::new({
                                        let workspace = cx.entity();
                                        move |row, at, cx| {
                                            workspace.update(cx, |this, cx| {
                                                if let Some(viewer) = &mut this.viewer
                                                    && viewer.click(row, at)
                                                {
                                                    this.tree_focused = false; // keys are the editor's
                                                    this.leave_commit_list();
                                                    cx.notify();
                                                }
                                            });
                                        }
                                    }),
                                    std::rc::Rc::new({
                                        let workspace = cx.entity();
                                        move |index, cx| {
                                            workspace.update(cx, |this, cx| {
                                                if this.accept_completion(Some(index), cx) {
                                                    cx.notify();
                                                }
                                            });
                                        }
                                    }),
                                ))
                                .children(self.which_key_panel())
                                .on_scroll(cx.listener(|this, event: &ScrollEvent, window, cx| {
                                    if event.modifiers.control {
                                        this.zoom(event, window, cx);
                                    }
                                })),
                            None => div().flex_1().p_4().text_color(rgb(theme::current().dim)).child(
                                "Press Space twice to open the popup. Alt+1 shows the project tree.",
                            ),
                        })
                        .children(preview.map(|view| {
                            div()
                                .flex_1()
                                .min_w_0()
                                .h_full()
                                .p_4()
                                .border_l_1()
                                .border_color(rgb(theme::current().border))
                                .child(view)
                        }))
                        .into_any_element()
                },
            )
            .child(statusbar::render(
                self.viewer.as_ref().map(Viewer::status),
                self.busy_label(),
                self.server_indicator(),
                self.git.branch(),
                cx.listener(|this, _, window, cx| this.open_branches(window, cx)),
                self.claude_installed.then(|| self.claude_overall(cx)),
                cx.listener(|this, _, window, cx| this.toggle_claude(window, cx)),
                &self.ai,
                cx.listener(|this, _, _, cx| this.toggle_ai(cx)),
            ));
        match &self.overlay {
            Overlay::None => {}
            Overlay::Branches(branches) => root = root.child(branches::render(branches, cx)),
            Overlay::Push(_) => root = root.child(self.push_view(cx)),
            Overlay::GitOp(_) => root = root.child(self.git_op_view(cx)),
            Overlay::Conflicts(_, merge) => {
                root = root.child(self.conflicts_view(cx));
                if merge.is_some() {
                    root = root.child(self.merge_view(cx));
                }
            }
        }

        let Some(popup) = &self.popup else {
            return root;
        };
        let options = (popup.tab == Tab::Text).then(|| {
            let o = popup.options;
            div()
                .flex()
                .gap_1()
                .ml_auto()
                .child(chip(
                    "Cc",
                    "Match case (Alt+C)",
                    o.case_sensitive,
                    "case",
                    cx,
                    |o| o.case_sensitive = !o.case_sensitive,
                ))
                .child(chip(
                    "W",
                    "Whole word (Alt+W)",
                    o.whole_word,
                    "word",
                    cx,
                    |o| o.whole_word = !o.whole_word,
                ))
                .child(chip(".*", "Regex (Alt+R)", o.regex, "regex", cx, |o| {
                    o.regex = !o.regex
                }))
        });
        let filters = (popup.tab == Tab::Text).then(|| {
            div()
                .flex()
                .gap_2()
                .child(div().flex_1().child(Input::new(&popup.mask_input)))
                .child(div().flex_1().child(Input::new(&popup.dir_input)))
        });
        let mut frame = popup_frame(
            popup.tab,
            &popup.input,
            self.status(popup),
            options,
            filters,
        );
        let selected = popup.selected;
        let rows = match (popup.tab, &self.index) {
            (Tab::Projects, _) => Some(project_items(&popup.projects)),
            (Tab::Themes, _) => Some(theme_items(&popup.themes)),
            (Tab::Actions, _) => Some(action_items(&popup.actions, &self.registry, self)),
            (Tab::Files | Tab::Recent, Some(index)) => Some(file_items(index, &popup.files)),
            (Tab::Text, Some(index)) => Some(text_items(index, &popup.text)),
            (Tab::Symbols, Some(index)) => self
                .symbols
                .as_ref()
                .map(|symbols| symbol_items(index, symbols, &popup.symbols)),
            _ => None,
        };
        if let Some(rows) = rows {
            let list = command_list(
                &popup.commands,
                rows,
                selected,
                popup.tab,
                &cx.entity(),
                window,
                cx,
            );
            frame = frame.child(div().w_full().h(px(320.)).child(list));
        }
        root = root.child(frame);
        root
    }
}

impl Workspace {
    fn find_panel(&self, cx: &mut Context<Self>) -> Option<Div> {
        let panel = self.find.as_ref()?;
        let status = self.viewer.as_ref().and_then(Viewer::find_status);
        let options = panel.options;
        let pattern_empty = panel.find.read(cx).value().is_empty();
        let summary = match &status {
            Some(FindStatus { error: Some(e), .. }) => e.clone(),
            Some(_) if pattern_empty => String::new(),
            Some(FindStatus { total: 0, .. }) => "No matches".to_string(),
            Some(FindStatus {
                total,
                current: Some(i),
                ..
            }) => format!("{i}/{total}"),
            Some(FindStatus { total, .. }) => format!("{total} matches"),
            None => String::new(),
        };
        let failed = status
            .as_ref()
            .is_some_and(|s| s.error.is_some() || (s.total == 0 && !pattern_empty));
        let mut column =
            div()
                .flex()
                .flex_col()
                .gap_1()
                .px_3()
                .py_1()
                .border_b_1()
                .border_color(rgb(theme::current().control_border))
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .items_center()
                        .child(div().flex_1().child(Input::new(&panel.find)))
                        .child(
                            div()
                                .min_w(px(90.))
                                .text_color(rgb(if failed {
                                    theme::current().error
                                } else {
                                    theme::current().muted
                                }))
                                .child(summary),
                        )
                        .child(
                            small_button("find-case", "Cc", options.case_sensitive).on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.toggle_find_option(
                                        |o| o.case_sensitive = !o.case_sensitive,
                                        cx,
                                    )
                                }),
                            ),
                        )
                        .child(small_button("find-word", "W", options.whole_word).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.toggle_find_option(|o| o.whole_word = !o.whole_word, cx)
                            }),
                        ))
                        .child(small_button("find-regex", ".*", options.regex).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.toggle_find_option(|o| o.regex = !o.regex, cx)
                            }),
                        ))
                        .child(
                            small_button("find-prev", "↑", false)
                                .on_click(cx.listener(|this, _, _, cx| this.find_step(false, cx))),
                        )
                        .child(
                            small_button("find-next", "↓", false)
                                .on_click(cx.listener(|this, _, _, cx| this.find_step(true, cx))),
                        )
                        .child(small_button("find-close", "✕", false).on_click(
                            cx.listener(|this, _, window, cx| this.close_find(window, cx)),
                        )),
                );
        if panel.show_replace {
            column = column.child(
                div()
                    .flex()
                    .gap_2()
                    .items_center()
                    .child(div().flex_1().child(Input::new(&panel.replace)))
                    .child(
                        small_button("replace-one", "Replace", false)
                            .on_click(cx.listener(|this, _, _, cx| this.replace_one(cx))),
                    )
                    .child(
                        small_button("replace-all", "Replace all", false)
                            .on_click(cx.listener(|this, _, _, cx| this.replace_everywhere(cx))),
                    ),
            );
        }
        Some(column)
    }
}

fn small_button(id: &'static str, label: &'static str, on: bool) -> Stateful<Div> {
    let button = div()
        .id(id)
        .px_2()
        .rounded_sm()
        .border_1()
        .border_color(rgb(theme::current().control_border))
        .cursor_pointer()
        .child(label);
    if on {
        button
            .bg(rgb(theme::current().active_bg))
            .border_color(rgb(theme::current().active_border))
    } else {
        button
    }
}

/// The editor key for a key press, `None` for chords the editor does not handle.
fn vim_key(event: &KeyDownEvent) -> Option<zide_vim::Key> {
    use zide_vim::Key;
    let keystroke = &event.keystroke;
    let modifiers = keystroke.modifiers;
    if modifiers.alt || modifiers.platform {
        return None;
    }
    if modifiers.control {
        // Ctrl+R is Replace here (IntelliJ), so redo moves to Ctrl+Y and Ctrl+Shift+Z
        if keystroke.key == "y" || (keystroke.key == "z" && modifiers.shift) {
            return Some(Key::Ctrl('r'));
        }
        let mut chars = keystroke.key.chars();
        return match (chars.next(), chars.next()) {
            (Some(c), None) => Some(Key::Ctrl(c)),
            _ => None,
        };
    }
    match keystroke.key.as_str() {
        "escape" => Some(Key::Esc),
        "enter" => Some(Key::Enter),
        "backspace" => Some(Key::Backspace),
        "space" => Some(Key::Char(' ')),
        "tab" => Some(Key::Char('\t')),
        _ => keystroke
            .key_char
            .as_ref()
            .and_then(|text| text.chars().next())
            .map(Key::Char),
    }
}

/// Gives up on the question in flight that `asked` holds, if any.
fn cancel(asked: &mut Option<Arc<AtomicBool>>) {
    if let Some(asked) = asked.take() {
        asked.store(true, Ordering::Relaxed);
    }
}

/// Why a language server is not available and what to do about it.
fn setup_hint(spec: &zide_lsp::ServerSpec, error: &LspError) -> String {
    let dir = zide_lsp::servers_dir().map_or_else(String::new, |d| d.display().to_string());
    let install = spec.install.replace("{dir}", &dir);
    format!("{error}. Setup: {install} (docs/language-servers.md)")
}

fn kind_label(kind: StubKind) -> &'static str {
    match kind {
        StubKind::Function => "fn",
        StubKind::Method => "method",
        StubKind::Struct => "struct",
        StubKind::Class => "class",
        StubKind::Interface => "interface",
        StubKind::Enum => "enum",
        StubKind::Variant => "variant",
        StubKind::Field => "field",
        StubKind::Trait => "trait",
        StubKind::Impl => "impl",
        StubKind::Module => "mod",
        StubKind::TypeAlias => "alias",
        StubKind::Const => "const",
        StubKind::Macro => "macro",
        StubKind::Import => "use",
    }
}

fn ranges_in_chars(hit: &FileHit) -> Vec<Range<usize>> {
    hit.fragments.iter().map(|f| f.start..f.end).collect()
}

/// The rows of the Actions, Files, Recent and Symbols tabs, drawn by gpui-kit's command list.
/// Zide still matches and orders the hits and owns the query and the selection; the list only
/// shows them, and its hover and click go back to the workspace.
fn command_list(
    commands: &Entity<CommandState>,
    rows: Vec<CommandItem>,
    selected: usize,
    tab: Tab,
    workspace: &Entity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) -> Command {
    // Follows Zide's selection. Deferred so the list has taken this frame's items first,
    // and it scrolls the row into view.
    let state = commands.clone();
    window.defer(cx, move |window, cx| {
        state.update(cx, |state, cx| {
            state.set_selected_index(Some(IndexPath::new(selected)), window, cx)
        });
    });
    let (hovered, confirmed) = (workspace.clone(), workspace.clone());
    Command::new(commands)
        .items(rows)
        .searchable(false)
        .bordered(false)
        .max_h(px(320.))
        .empty(|_, _, _| {
            div()
                .p_3()
                .text_color(rgb(theme::current().dim))
                .child("No results")
        })
        .on_select(move |path, _, cx| {
            hovered.update(cx, |this, cx| {
                if let Some(popup) = this.popup.as_mut().filter(|p| p.tab == tab)
                    && popup.selected != path.row
                {
                    popup.selected = path.row;
                    this.preview_theme(cx);
                    cx.notify();
                }
            });
        })
        .on_confirm(move |path, window, cx| {
            confirmed.update(cx, |this, cx| {
                if let Some(popup) = &mut this.popup {
                    popup.selected = path.row;
                }
                this.open_selected(window, cx);
            });
        })
}

fn action_items(
    hits: &[ActionHit],
    registry: &std::rc::Rc<Vec<ActionDef>>,
    workspace: &Workspace,
) -> Vec<CommandItem> {
    hits.iter()
        .map(|hit| {
            let registry = registry.clone();
            let (index, fragments) = (hit.index, hit.fragments.clone());
            let on = registry[index].state.map(|state| state(workspace));
            CommandItem::new().child(move |_, cx| {
                let def = &registry[index];
                let shortcut = def
                    .action
                    .as_ref()
                    .map(|a| shortcut_text(a.as_ref(), cx))
                    .unwrap_or_default();
                div()
                    .flex()
                    .flex_1()
                    .gap_2()
                    .child(highlighted(def.name.to_string(), fragments.clone()))
                    .child(
                        div()
                            .ml_auto()
                            .text_color(rgb(theme::current().muted))
                            .child(shortcut),
                    )
                    .children(on.map(|on| {
                        if on {
                            Tag::success().child("ON")
                        } else {
                            Tag::secondary().child("OFF")
                        }
                    }))
            })
        })
        .collect()
}

/// The projects opened before that match every word of `query` (in the name or the location),
/// leaving out the one open.
fn matching_projects(open: &Path, query: &str) -> Vec<PathBuf> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    projects::recent()
        .into_iter()
        .filter(|project| project != open)
        .filter(|project| {
            let text = format!(
                "{} {}",
                projects::title(project),
                projects::location(project)
            );
            let text = text.to_lowercase();
            words.iter().all(|word| text.contains(word))
        })
        .collect()
}

fn project_items(projects: &[PathBuf]) -> Vec<CommandItem> {
    projects
        .iter()
        .map(|project| {
            let (title, location) = (projects::title(project), projects::location(project));
            CommandItem::new().child(move |_, _| {
                div().flex().flex_1().gap_2().child(title.clone()).child(
                    div()
                        .ml_auto()
                        .text_color(rgb(theme::current().muted))
                        .child(location.clone()),
                )
            })
        })
        .collect()
}

/// The themes whose name holds every word of `query`, in the order `all` gives them.
fn matching_themes(all: &[&'static theme::Theme], query: &str) -> Vec<&'static theme::Theme> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    all.iter()
        .copied()
        .filter(|theme| {
            let name = theme.name.to_lowercase();
            words.iter().all(|word| name.contains(word))
        })
        .collect()
}

/// The row of `shown` among `themes`; the first when it is not there.
fn theme_row(themes: &[&'static theme::Theme], shown: &theme::Theme) -> usize {
    themes
        .iter()
        .position(|theme| std::ptr::eq(*theme, shown) || theme.name == shown.name)
        .unwrap_or(0)
}

fn theme_items(themes: &[&'static theme::Theme]) -> Vec<CommandItem> {
    themes
        .iter()
        .map(|theme| {
            let name = theme.name.clone();
            let kind = if theme.light { "Light" } else { "Dark" };
            CommandItem::new().child(move |_, _| {
                div().flex().flex_1().gap_2().child(name.clone()).child(
                    div()
                        .ml_auto()
                        .text_color(rgb(theme::current().muted))
                        .child(kind),
                )
            })
        })
        .collect()
}

/// The theme to go back to while the Themes tab previews others. Escape (or the popup closing)
/// takes it back; Enter forgets it, keeping the theme shown.
#[derive(Default)]
struct ThemePreview {
    before: Option<&'static theme::Theme>,
}

impl ThemePreview {
    /// The Themes tab opens with `current` in use; showing it again keeps the first one.
    fn begin(&mut self, current: &'static theme::Theme) {
        self.before.get_or_insert(current);
    }

    /// The theme to restore, once; none after `keep` or without a preview.
    fn cancel(&mut self) -> Option<&'static theme::Theme> {
        self.before.take()
    }

    fn keep(&mut self) {
        self.before = None;
    }
}

fn file_items(index: &FileIndex, hits: &[FileHit]) -> Vec<CommandItem> {
    hits.iter()
        .map(|hit| {
            let path = index.paths()[hit.index].clone();
            let ranges = ranges_in_chars(hit);
            CommandItem::new().child(move |_, _| highlighted(path.clone(), ranges.clone()))
        })
        .collect()
}

fn symbol_items(index: &FileIndex, symbols: &StubStore, hits: &[SymbolHit]) -> Vec<CommandItem> {
    hits.iter()
        .map(|hit| {
            let symbol = symbols.symbol(hit.entry);
            let kind = kind_label(symbol.node.kind);
            let name = symbol.node.name.as_deref().unwrap_or_default().to_string();
            let ranges: Vec<_> = hit.fragments.iter().map(|f| f.start..f.end).collect();
            let place = format!(
                "{}{}:{}",
                symbol
                    .container
                    .map_or(String::new(), |c| format!("{c} · ")),
                index.paths()[symbol.file],
                symbol.node.line
            );
            CommandItem::new().child(move |_, _| {
                div()
                    .flex()
                    .flex_1()
                    .gap_2()
                    .child(
                        div()
                            .flex_shrink_0()
                            .w(px(64.))
                            .text_color(rgb(theme::current().muted))
                            .child(kind),
                    )
                    .child(highlighted(name.clone(), ranges.clone()))
                    .child(
                        div()
                            .ml_auto()
                            .text_color(rgb(theme::current().muted))
                            .child(place.clone()),
                    )
            })
        })
        .collect()
}

/// The shortcut of `action` from the real keymap, empty when it has none. Unlike
/// `Window::keystroke_text_for` it does not depend on the key context being rendered: the
/// command list builds its rows outside the workspace's, where that lookup finds nothing and
/// falls back to the action's type name.
fn shortcut_text(action: &dyn Action, cx: &App) -> String {
    cx.key_bindings()
        .borrow()
        .bindings_for_action(action)
        .next_back()
        .map(|binding| {
            binding
                .keystrokes()
                .iter()
                .map(|keystroke| keystroke.display(cx.platform_info().os).to_string())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default()
}

fn text_items(index: &FileIndex, hits: &[TextHit]) -> Vec<CommandItem> {
    hits.iter()
        .map(|hit| {
            // show the line without its indentation, moving the match ranges with it
            let text = hit.text.trim_start();
            let shift = hit.text.len() - text.len();
            let ranges: Vec<_> = hit
                .ranges
                .iter()
                .filter(|r| r.end > shift)
                .map(|r| r.start.saturating_sub(shift)..r.end - shift)
                .collect();
            let place = format!("{}:{}", index.paths()[hit.file], hit.line);
            let text = text.to_string();
            CommandItem::new().child(move |_, _| {
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(rgb(theme::current().muted))
                            .child(place.clone()),
                    )
                    .child(highlighted_bytes(text.clone(), ranges.clone()))
            })
        })
        .collect()
}

const HIGHLIGHT: fn() -> HighlightStyle = || HighlightStyle {
    color: Some(rgb(theme::current().active_border).into()),
    font_weight: Some(FontWeight::BOLD),
    ..Default::default()
};

/// `text` with the given `char` ranges in bold blue.
fn highlighted(text: String, char_ranges: Vec<Range<usize>>) -> StyledText {
    let byte_at: Vec<usize> = text
        .char_indices()
        .map(|(b, _)| b)
        .chain(std::iter::once(text.len()))
        .collect();
    let bytes = char_ranges
        .into_iter()
        .map(|r| byte_at[r.start]..byte_at[r.end])
        .collect();
    highlighted_bytes(text, bytes)
}

/// `text` with the given byte ranges in bold blue.
fn highlighted_bytes(text: String, byte_ranges: Vec<Range<usize>>) -> StyledText {
    let highlights: Vec<_> = byte_ranges.into_iter().map(|r| (r, HIGHLIGHT())).collect();
    StyledText::new(text).with_highlights(highlights)
}

/// A clickable toggle; `title` is informational only.
fn chip(
    label: &'static str,
    _title: &'static str,
    on: bool,
    id: &'static str,
    cx: &mut Context<Workspace>,
    toggle: fn(&mut TextOptions),
) -> Stateful<Div> {
    let chip = div()
        .id(id)
        .px_1()
        .rounded_sm()
        .border_1()
        .border_color(rgb(theme::current().control_border))
        .cursor_pointer()
        .child(label);
    let chip = if on {
        chip.bg(rgb(theme::current().active_bg))
            .border_color(rgb(theme::current().active_border))
    } else {
        chip
    };
    chip.on_click(cx.listener(move |this, _, _, cx| this.toggle_option(toggle, cx)))
}

fn popup_frame(
    tab: Tab,
    input: &Entity<InputState>,
    status: String,
    options: Option<Div>,
    filters: Option<Div>,
) -> Div {
    let tab_label = |label: &'static str, this: Tab| {
        let item = div().px_2().rounded_sm().child(label);
        if tab == this {
            item.bg(rgb(theme::current().active_bg))
                .font_weight(FontWeight::BOLD)
        } else {
            item
        }
    };
    div()
        .absolute()
        .top_16()
        .left_1_4()
        .w_1_2()
        .h(px(480.))
        .p_2()
        .gap_2()
        .flex()
        .flex_col()
        .bg(rgb(theme::current().popup))
        .border_1()
        .border_color(rgb(theme::current().control_border))
        .rounded_md()
        .child(
            div()
                .flex()
                .gap_1()
                .children((tab == Tab::Recent).then(|| tab_label("Recent files", Tab::Recent)))
                .children(
                    (tab == Tab::Projects).then(|| tab_label("Recent projects", Tab::Projects)),
                )
                .children((tab == Tab::Themes).then(|| tab_label("Themes", Tab::Themes)))
                .child(tab_label("Files", Tab::Files))
                .child(tab_label("Symbols", Tab::Symbols))
                .child(tab_label("Text", Tab::Text))
                .child(tab_label("Actions", Tab::Actions))
                .children(options),
        )
        .child(Input::new(input))
        .children(filters)
        .child(
            div()
                .text_xs()
                .text_color(rgb(theme::current().muted))
                .child(status),
        )
}

/// The window's content: the welcome screen until a project is opened, then its workspace.
/// It also owns the updates and their notifications, so they work on both screens.
struct Shell {
    content: Content,
    _opened: Subscription,
    _activation: Option<Subscription>,
    _workspace_requests: Vec<Subscription>,
    /// Where notifications are shown.
    window: AnyWindowHandle,
    /// A newer release found by a check and announced, waiting to be installed.
    update: Option<zide_update::Update>,
    updating: bool,
    /// The release installed by this run: it starts after a restart, so it is not news again.
    installed: Option<zide_update::Version>,
    /// Checks at startup and then every [`UPDATE_INTERVAL`].
    _updates: Task<()>,
}

enum Content {
    Welcome(Entity<Welcome>),
    Workspace(Entity<Workspace>),
}

impl Shell {
    /// The welcome screen, and what listens to it.
    fn welcome(window: &mut Window, cx: &mut Context<Self>) -> (Entity<Welcome>, Subscription) {
        let welcome = cx.new(|cx| Welcome::new(window, cx));
        let opened = cx.subscribe_in(
            &welcome,
            window,
            |this, _, event: &OpenProject, window, cx| {
                this.show_workspace(event.0.clone(), window, cx)
            },
        );
        (welcome, opened)
    }

    /// Closes the project (saving it first) and goes back to the welcome screen.
    fn close_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.autosave(cx);
        let (welcome, opened) = Self::welcome(window, cx);
        self._opened = opened;
        self._activation = None;
        self._workspace_requests = Vec::new();
        self.content = Content::Welcome(welcome);
        cx.notify();
    }

    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (welcome, opened) = Self::welcome(window, cx);
        let updates = cx.spawn(async move |this, cx| {
            loop {
                if this
                    .update(cx, |this, cx| this.check_for_update(false, cx))
                    .is_err()
                {
                    break;
                }
                cx.background_executor().timer(UPDATE_INTERVAL).await;
            }
        });
        Self {
            content: Content::Welcome(welcome),
            _opened: opened,
            _activation: None,
            _workspace_requests: Vec::new(),
            window: window.window_handle(),
            update: None,
            updating: false,
            installed: None,
            _updates: updates,
        }
    }

    /// Tells the user something about updates: a notification, and the editor's status line
    /// (when a project is open).
    fn update_notice(&mut self, text: String, cx: &mut Context<Self>) {
        self.notify(Notification::info(text.clone()), cx);
        self.status_notice(text, cx);
    }

    /// Shows (or stops showing) `label` in the status bar of the open project.
    fn set_busy(&mut self, label: &'static str, on: bool, cx: &mut Context<Self>) {
        if let Content::Workspace(workspace) = &self.content {
            workspace.update(cx, |this, cx| {
                if on {
                    this.begin_busy(label, cx)
                } else {
                    this.end_busy(label, cx)
                }
            });
        }
    }

    /// The status line and the log, without a toast.
    fn status_notice(&mut self, text: String, cx: &mut Context<Self>) {
        eprintln!("update: {text}");
        if let Content::Workspace(workspace) = &self.content {
            workspace.update(cx, |this, cx| this.set_notice(text, cx));
        }
    }

    /// The update is installed: the toast stays until the user restarts into it.
    fn announce_restart(
        &self,
        version: &zide_update::Version,
        exe: PathBuf,
        cx: &mut Context<Self>,
    ) {
        let shell = cx.weak_entity();
        let notification = Notification::info(format!("Zide {version} is installed"))
            .title("Restart to update")
            .action(move |_, _, cx| {
                let shell = shell.clone();
                let exe = exe.clone();
                let handle = cx.entity();
                Button::new("restart")
                    .primary()
                    .label("Restart")
                    .on_click(move |_, window, cx| {
                        handle.update(cx, |n, cx| n.dismiss(window, cx));
                        shell.update(cx, |this, cx| this.restart(&exe, cx)).ok();
                    })
            });
        self.notify(notification, cx);
    }

    /// Starts the installed Zide on the open project (or on the welcome screen) and quits this
    /// one. `exe` is the path the update was installed to: after the replacement the running
    /// executable's own path reads as deleted.
    fn restart(&mut self, exe: &Path, cx: &mut Context<Self>) {
        self.autosave(cx);
        let args: Vec<std::ffi::OsString> = match &self.content {
            Content::Workspace(workspace) => vec![workspace.read(cx).root.clone().into()],
            Content::Welcome(_) => Vec::new(),
        };
        match std::process::Command::new(exe).args(args).spawn() {
            Ok(_) => cx.quit(),
            Err(e) => self.update_notice(format!("restart failed: {e}"), cx),
        }
    }

    fn notify(&self, notification: Notification, cx: &mut Context<Self>) {
        self.window
            .update(cx, |_, window, cx| {
                window.push_notification(notification.placement(Anchor::BottomRight), cx)
            })
            .ok();
    }

    /// A newer release exists and the button installs it.
    fn announce_update(&self, version: &zide_update::Version, cx: &mut Context<Self>) {
        let shell = cx.weak_entity();
        let notification = Notification::info(format!("Zide {version} is available"))
            .title("Update available")
            .action(move |_, _, cx| {
                let shell = shell.clone();
                let handle = cx.entity();
                Button::new("install-update")
                    .primary()
                    .label("Update")
                    .on_click(move |_, window, cx| {
                        shell.update(cx, |this, cx| this.update_zide(cx)).ok();
                        handle.update(cx, |n, cx| n.dismiss(window, cx));
                    })
            });
        self.notify(notification, cx);
    }

    /// Looks for a newer release in the background. On its own (`explicit == false`) it only
    /// speaks about a release it has not announced yet; asked for, it also says when there is
    /// none or it failed. Nothing is installed here.
    fn check_for_update(&mut self, explicit: bool, cx: &mut Context<Self>) {
        if self.updating {
            return;
        }
        // debug: ZIDE_FAKE_VERSION=0.0.1 makes the running version look old, to see the update notification
        let version =
            std::env::var("ZIDE_FAKE_VERSION").unwrap_or_else(|_| env!("CARGO_PKG_VERSION").into());
        let Ok(current) = zide_update::Version::parse(&version) else {
            return;
        };
        self.set_busy("Checking for updates...", true, cx);
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(
                    async move { zide_update::check(&zide_update::Online, UPDATE_REPO, &current) },
                )
                .await;
            this.update(cx, |this, cx| {
                this.set_busy("Checking for updates...", false, cx);
                match outcome {
                    Ok(Some(update)) => {
                        let announced = this.update.as_ref().map(|known| &known.version);
                        if zide_update::should_announce(
                            &update.version,
                            announced,
                            this.installed.as_ref(),
                            explicit,
                        ) {
                            this.announce_update(&update.version, cx);
                            this.update = Some(update);
                        } else if explicit {
                            this.update_notice(
                                format!("Zide {} is installed: restart to use it", update.version),
                                cx,
                            );
                        }
                    }
                    Ok(None) if explicit => this.update_notice("Zide is up to date".into(), cx),
                    Err(e) if explicit => {
                        this.update_notice(format!("update check failed: {e}"), cx)
                    }
                    _ => {}
                }
            })
            .ok();
        })
        .detach();
    }

    /// Installs the release found earlier (or looks for one first). The new version runs the
    /// next time Zide starts.
    fn update_zide(&mut self, cx: &mut Context<Self>) {
        if self.updating {
            return;
        }
        let Some(update) = self.update.clone() else {
            return self.check_for_update(true, cx);
        };
        let Ok(exe) = std::env::current_exe() else {
            return self.update_notice("update failed: unknown executable path".into(), cx);
        };
        self.updating = true;
        self.set_busy("Updating Zide...", true, cx);
        self.update_notice(format!("downloading Zide {}...", update.version), cx);
        let installed_at = exe.clone();
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move { zide_update::apply(&zide_update::Online, &update, &exe) })
                .await;
            this.update(cx, |this, cx| {
                this.updating = false;
                this.set_busy("Updating Zide...", false, cx);
                match outcome {
                    Ok(version) => {
                        this.update = None;
                        this.installed = Some(version.clone());
                        this.status_notice(
                            format!("Zide {version} installed: restart to use it"),
                            cx,
                        );
                        this.announce_restart(&version, installed_at, cx);
                    }
                    Err(e) => this.update_notice(format!("update failed: {e}"), cx),
                }
            })
            .ok();
        })
        .detach();
    }

    /// Opens `root` in this window and remembers it for the welcome screen.
    fn show_workspace(&mut self, root: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let root = root.canonicalize().unwrap_or(root);
        projects::record(&root);
        let workspace = cx.new(|cx| Workspace::new(root, window, cx));
        workspace.update(cx, |workspace, cx| workspace.restore_layout(window, cx));
        let saver = workspace.downgrade();
        self._activation = Some(cx.observe_window_activation(window, move |_, window, cx| {
            let active = window.is_window_active();
            saver
                .update(cx, |this, cx| {
                    if active {
                        this.refresh_on_focus(cx);
                    } else {
                        this.autosave(cx);
                        cx.notify();
                    }
                })
                .ok();
        }));
        self._workspace_requests = vec![
            cx.subscribe(&workspace, |this, _, _: &UpdateRequested, cx| {
                this.update_zide(cx)
            }),
            cx.subscribe_in(
                &workspace,
                window,
                |this, _, _: &OpenRequested, window, cx| this.open_folder(window, cx),
            ),
            cx.subscribe_in(
                &workspace,
                window,
                |this, _, _: &CloseRequested, window, cx| this.close_project(window, cx),
            ),
            cx.subscribe_in(
                &workspace,
                window,
                |this, _, event: &ProjectRequested, window, cx| {
                    this.autosave(cx);
                    this.show_workspace(event.0.clone(), window, cx)
                },
            ),
        ];
        workspace.read(cx).focus.clone().focus(window, cx);
        self.content = Content::Workspace(workspace);
        cx.notify();
    }

    /// Asks for a folder with the system's picker and opens it in this window.
    fn open_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = welcome::choose_folder(cx);
        cx.spawn_in(window, async move |this, cx| {
            if let Some(folder) = picked.await {
                this.update_in(cx, |this, window, cx| {
                    this.autosave(cx);
                    this.show_workspace(folder, window, cx)
                })
                .ok();
            }
        })
        .detach();
    }

    fn autosave(&self, cx: &mut Context<Self>) {
        if let Content::Workspace(workspace) = &self.content {
            workspace.update(cx, |this, cx| this.autosave(cx));
        }
    }
}

impl Render for Shell {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(match &self.content {
            Content::Welcome(welcome) => welcome.clone().into_any_element(),
            Content::Workspace(workspace) => workspace.clone().into_any_element(),
        })
    }
}

/// Zide's palette on the colors gpui-kit's components read, so the command list, the
/// notifications and the rest look like the popup they sit in instead of the library's own dark.
/// These colors are only read by the components, never by Zide's own elements.
/// The bar at the bottom of the window: one `text_xs` line, its padding and its border.
const STATUS_BAR_HEIGHT: Pixels = px(26.);

/// Makes `theme` the one in use, in Zide's views and in gpui-kit's components, and repaints.
fn apply_theme(theme: &'static theme::Theme, cx: &mut App) {
    theme::set(theme);
    apply_palette(cx);
}

fn apply_palette(cx: &mut App) {
    use gpui_kit::component::{Theme as Kit, ThemeMode};
    let mode = if theme::current().light {
        ThemeMode::Light
    } else {
        ThemeMode::Dark
    };
    // `change` reloads the kit's own colors for the mode, and with them its fonts: the UI font
    // Zide picked (fonts::apply) is put back over them
    let font_family = cx
        .has_global::<Kit>()
        .then(|| cx.global::<Kit>().font_family.clone());
    Kit::change(mode, None, cx);
    // `update` (not `global_mut`) keeps the theme's tokens in step: the dialogs paint their
    // surface from them
    Kit::update(cx, |theme| {
        if let Some(font_family) = font_family {
            theme.font_family = font_family;
        }
        // toasts stack from the bottom right: keep them above the status bar
        theme.notification.margins.bottom = STATUS_BAR_HEIGHT + px(16.);
        let colors = &mut theme.colors;
        // background and text
        colors.popover = rgb(theme::current().popup).into();
        colors.popover_foreground = rgb(theme::current().text).into();
        // the selected row, like the active tab chip
        colors.accent = rgb(theme::current().active_bg).into();
        colors.accent_foreground = rgb(theme::current().strong).into();
        // the diff dialog: the editor's background, with Zide's green and red for what changed
        colors.background = rgb(theme::current().background).into();
        colors.success = rgb(theme::current().ok).into();
        colors.danger = rgb(theme::current().error).into();
        // shortcuts, paths, hints
        colors.muted_foreground = rgb(theme::current().muted).into();
        // text and lines of the dialogs, the selects and the notifications, over the surfaces
        // above: the kit's own would not match a theme's background
        colors.foreground = rgb(theme::current().text).into();
        colors.border = rgb(theme::current().border).into();
        colors.input = rgb(theme::current().control_border).into();
        colors.caret = rgb(theme::current().caret_bar).into();
        // the diff dialog's code: the editor's syntax colors
        let mut highlight = (*theme.highlight_theme).clone();
        highlight.style.syntax = syntax_colors(theme::current());
        theme.highlight_theme = std::sync::Arc::new(highlight);
    });
}

/// Zide's syntax palette as the kit's highlight classes, mapped like the editor's `viewer::style`.
/// `ThemeStyle` has no constructor, so it is built the way the kit reads its theme files.
fn syntax_colors(theme: &theme::Theme) -> gpui_kit::component::highlighter::SyntaxColors {
    let json = syntax_classes(theme)
        .into_iter()
        .map(|(class, color)| {
            (
                class.to_string(),
                serde_json::json!({ "color": format!("#{color:06x}") }),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    serde_json::from_value(json.into()).expect("syntax classes are the kit's own")
}

/// The kit's highlight classes (their names in its theme files) and the Zide color of each.
fn syntax_classes(theme: &theme::Theme) -> [(&'static str, u32); 28] {
    [
        ("keyword", theme.syntax_keyword),
        ("preproc", theme.syntax_keyword),
        ("string", theme.syntax_string),
        ("string.escape", theme.syntax_string),
        ("string.regex", theme.syntax_string),
        ("string.special", theme.syntax_string),
        ("number", theme.syntax_number),
        ("boolean", theme.syntax_number),
        ("constant", theme.syntax_number),
        ("comment", theme.syntax_comment),
        ("comment_doc", theme.syntax_comment),
        ("function", theme.syntax_function),
        ("constructor", theme.syntax_function),
        ("type", theme.syntax_type),
        ("enum", theme.syntax_type),
        ("tag", theme.syntax_type),
        ("property", theme.syntax_property),
        ("attribute", theme.syntax_property),
        ("variable", theme.syntax_variable),
        ("variable.special", theme.syntax_variable),
        ("title", theme.syntax_variable),
        ("operator", theme.syntax_operator),
        ("punctuation", theme.syntax_operator),
        ("punctuation.bracket", theme.syntax_operator),
        ("punctuation.delimiter", theme.syntax_operator),
        ("emphasis", theme.syntax_emphasis),
        ("link_text", theme.syntax_link),
        ("link_uri", theme.syntax_link),
    ]
}

/// Makes the theme saved as `saved` the one in use. Returns what to tell the user: a saved name
/// no theme has (the default is kept) and what was wrong in the theme files.
fn use_saved_theme(saved: Option<&str>) -> Vec<String> {
    let mut problems = theme::problems();
    if let Some(name) = saved {
        match theme::find(name) {
            Some(chosen) => theme::set(chosen),
            None => problems.push(format!(
                "No theme is called \"{name}\" (settings.json); the default is used."
            )),
        }
    }
    problems
}

fn main() {
    let first = std::env::args_os().nth(1);
    if matches!(
        first.as_deref().and_then(|a| a.to_str()),
        Some("--version" | "-V")
    ) {
        println!("zide {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    // without a folder, the welcome screen lists the projects opened before
    let root = first.map(PathBuf::from);

    let app = gpui_kit::application().with_assets(file_icon::AppAssets);
    app.run(move |cx| {
        gpui_kit::init(cx);
        settings::apply();
        let theme_problems = use_saved_theme(settings::theme().as_deref());
        apply_palette(cx);
        fonts::apply(cx);
        // Root binds Tab to focus-next; a deeper context wins over it.
        cx.bind_keys([
            KeyBinding::new("tab", SwitchTab, Some("Workspace")),
            // IntelliJ's keymap
            KeyBinding::new("ctrl-f", FindInFile, Some("Workspace")),
            KeyBinding::new("ctrl-r", ReplaceInFile, Some("Workspace")),
            KeyBinding::new("ctrl-alt-enter", ReplaceAll, Some("Workspace")),
            KeyBinding::new("f3", FindNext, Some("Workspace")),
            KeyBinding::new("shift-f3", FindPrevious, Some("Workspace")),
            KeyBinding::new("ctrl-shift-f", FindInFiles, Some("Workspace")),
            KeyBinding::new("ctrl-shift-`", SwitchBranch, Some("Workspace")),
            KeyBinding::new("ctrl-shift-k", PushCommits, Some("Workspace")),
            KeyBinding::new("ctrl-shift-u", PullBranch, Some("Workspace")),
            // some layouts report Shift+` as the shifted character
            KeyBinding::new("ctrl-~", SwitchBranch, Some("Workspace")),
            KeyBinding::new("ctrl-shift-~", SwitchBranch, Some("Workspace")),
            KeyBinding::new("ctrl-e", RecentFiles, Some("Workspace")),
            KeyBinding::new("alt-1", ToggleProjectTree, Some("Workspace")),
            KeyBinding::new("alt-shift-`", RevealOpenFile, Some("Workspace")),
            // some layouts report Shift+` as the shifted character
            KeyBinding::new("alt-~", RevealOpenFile, Some("Workspace")),
            KeyBinding::new("alt-shift-~", RevealOpenFile, Some("Workspace")),
            KeyBinding::new("ctrl-alt-a", AddToGit, Some("Workspace")),
            KeyBinding::new("ctrl-k", ToggleCommitPanel, Some("Workspace")),
            KeyBinding::new("alt-enter", CommitNow, Some("Workspace")),
            KeyBinding::new("alt-2", ToggleClaudeChat, Some("Workspace")),
            KeyBinding::new("alt-3", ToggleGitLog, Some("Workspace")),
            KeyBinding::new("ctrl-shift-m", ToggleMarkdownPreview, Some("Workspace")),
            KeyBinding::new("ctrl-alt-left", NavigateBack, Some("Workspace")),
            KeyBinding::new("ctrl-alt-right", NavigateForward, Some("Workspace")),
            KeyBinding::new("alt-f7", FindUsages, Some("Workspace")),
            KeyBinding::new("ctrl-b", GoToDefinition, Some("Workspace")),
            KeyBinding::new("ctrl-alt-l", ReformatCode, Some("Workspace")),
            KeyBinding::new("ctrl-h", FocusTree, Some("Workspace")),
            KeyBinding::new("ctrl-l", FocusEditor, Some("Workspace")),
            KeyBinding::new("ctrl-w", ExtendSelection, Some("Workspace")),
            KeyBinding::new("ctrl-shift-w", ShrinkSelection, Some("Workspace")),
            KeyBinding::new("ctrl--", CollapseRegion, Some("Workspace")),
            KeyBinding::new("ctrl-=", ExpandRegion, Some("Workspace")),
            KeyBinding::new("ctrl-shift--", CollapseAll, Some("Workspace")),
            KeyBinding::new("ctrl-shift-=", ExpandAll, Some("Workspace")),
            KeyBinding::new("alt-down", NextMethod, Some("Workspace")),
            KeyBinding::new("alt-up", PreviousMethod, Some("Workspace")),
            KeyBinding::new("ctrl-shift-n", GoToFile, Some("Workspace")),
            KeyBinding::new("ctrl-alt-shift-n", GoToSymbol, Some("Workspace")),
            KeyBinding::new("ctrl-shift-a", FindAction, Some("Workspace")),
            KeyBinding::new("ctrl-shift-a", FindAction, Some("Welcome")),
            KeyBinding::new("alt-x", ToggleRegex, Some("Workspace")),
            KeyBinding::new("alt-r", ToggleRegex, Some("Workspace")),
            KeyBinding::new("alt-c", ToggleCase, Some("Workspace")),
            KeyBinding::new("alt-w", ToggleWord, Some("Workspace")),
        ]);
        let opened = gpui_kit::open_window(
            WindowOptions {
                app_id: Some("zide".into()),
                ..Default::default()
            },
            cx,
            move |window, cx| {
                let shell = cx.new(|cx| Shell::new(window, cx));
                if !theme_problems.is_empty() {
                    // once the window's root is there to show it
                    window.defer(cx, move |window, cx| {
                        let note = Notification::warning(theme_problems.join("\n"))
                            .title("Themes")
                            .placement(Anchor::BottomRight);
                        window.push_notification(note, cx);
                    });
                }
                if let Some(root) = root {
                    shell.update(cx, |this, cx| this.show_workspace(root, window, cx));
                }
                let saver = shell.downgrade();
                window.on_window_should_close(cx, move |_, cx| {
                    saver.update(cx, |this, cx| this.autosave(cx)).ok();
                    true
                });
                shell
            },
        );
        cx.spawn(async move |_| {
            opened.await.expect("failed to open window");
        })
        .detach();
        cx.activate(true);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[::core::prelude::v1::test]
    fn the_diff_highlights_code_with_the_editor_syntax_colors() {
        let theme = theme::dark();
        let colors = syntax_colors(&theme);
        // a class name the kit does not know would be dropped without an error
        let set = serde_json::to_value(&colors).unwrap();
        let set = set
            .as_object()
            .unwrap()
            .values()
            .filter(|v| !v.is_null())
            .count();
        assert_eq!(set, syntax_classes(&theme).len());
        let keyword = colors
            .keyword
            .map(HighlightStyle::from)
            .and_then(|s| s.color);
        assert_eq!(keyword, Some(rgb(theme.syntax_keyword).into()));
        let comment = colors
            .comment_doc
            .map(HighlightStyle::from)
            .and_then(|s| s.color);
        assert_eq!(comment, Some(rgb(theme.syntax_comment).into()));
    }

    fn named(name: &str, light: bool) -> &'static theme::Theme {
        Box::leak(Box::new(theme::Theme {
            name: name.into(),
            light,
            ..theme::dark()
        }))
    }

    fn found(query: &str) -> Vec<&'static str> {
        let registry = action_registry();
        search_actions(&action_texts(&registry), query, usize::MAX)
            .into_iter()
            .map(|hit| registry[hit.index].name)
            .collect()
    }

    #[::core::prelude::v1::test]
    fn the_theme_command_is_found_by_its_name_and_synonyms() {
        for query in [
            "theme",
            "color scheme",
            "colors",
            "dark",
            "light",
            "appearance",
        ] {
            assert!(found(query).contains(&"Theme"), "{query}");
        }
        let registry = action_registry();
        let def = registry.iter().find(|def| def.name == "Theme").unwrap();
        assert!(!def.closes_popup, "it opens a tab of the popup");
        assert!(def.state.is_none());
    }

    #[::core::prelude::v1::test]
    fn find_action_still_finds_the_other_commands() {
        assert_eq!(found("recent projects").first(), Some(&"Recent Projects"));
        assert_eq!(found("minimap").first(), Some(&"Show Minimap"));
        assert_eq!(found("quit").first(), Some(&"Quit"));
        let registry = action_registry();
        let mut names: Vec<_> = registry.iter().map(|def| def.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), registry.len(), "names are unique");
    }

    #[::core::prelude::v1::test]
    fn the_popup_only_tabs_go_back_to_files() {
        assert!(Tab::Projects.next() == Tab::Files);
        assert!(Tab::Themes.next() == Tab::Files);
        assert!(Tab::Actions.next() == Tab::Files);
        assert!(Tab::Files.next() == Tab::Symbols);
    }

    #[::core::prelude::v1::test]
    fn themes_are_filtered_by_name_and_the_one_shown_is_selected() {
        let (dark, light, solar) = (
            named("Zide Dark", false),
            named("Zide Light", true),
            named("Solarized Light", true),
        );
        let all = [dark, light, solar];
        assert_eq!(matching_themes(&all, "").len(), 3);
        assert_eq!(matching_themes(&all, "LIGHT"), vec![light, solar]);
        assert_eq!(matching_themes(&all, "light sol"), vec![solar]);
        assert!(matching_themes(&all, "nord").is_empty());
        assert_eq!(theme_row(&all, solar), 2);
        assert_eq!(theme_row(&[light, solar], dark), 0, "not listed: the first");
    }

    #[::core::prelude::v1::test]
    fn escape_after_a_preview_restores_the_theme_in_use_when_the_list_opened() {
        let (before, other) = (named("Before", false), named("Other", true));
        let mut preview = ThemePreview::default();
        preview.begin(before);
        // moving through the list, or opening the tab again, does not forget the first theme
        preview.begin(other);
        assert!(std::ptr::eq(preview.cancel().unwrap(), before));
        assert!(preview.cancel().is_none(), "restored once");
    }

    #[::core::prelude::v1::test]
    fn enter_keeps_the_theme_shown() {
        let mut preview = ThemePreview::default();
        preview.begin(named("Before", false));
        preview.keep();
        assert!(
            preview.cancel().is_none(),
            "closing after Enter restores nothing"
        );
        assert!(
            ThemePreview::default().cancel().is_none(),
            "nothing previewed"
        );
    }
}
