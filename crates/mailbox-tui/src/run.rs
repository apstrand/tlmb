//! The event loop: terminal setup, input, workers, and teardown.
//!
//! The one rule the loop enforces is §7's: nothing that could block runs on it.
//! A sync happens on a worker thread and arrives back as an [`Update`]; an
//! editor or a pipe gets the terminal handed to it and takes it back. What is
//! left on the loop is reading a key, changing state, and drawing — which is
//! what makes §10's 16 ms repaint budget a property of the structure.

use std::io::{self, Write};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyModifiers};
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use crossterm::ExecutableCommand;
use mailbox_core::clock::Clock;
use mailbox_core::error::{Error, Result};
use mailbox_core::imap::sync::SyncOptions;
use mailbox_core::render::RenderOptions;
use mailbox_core::session::{IdRef, Session, SessionOptions};
use mailbox_core::store::write::Written;
use mailbox_core::{Tracer, Workspace};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;

use crate::app::{App, Effect, SuspendedTask, UndoEntry, Update, View};
use crate::keys::{describe_key, Action, Keymap};

/// How long to wait for a key before looping anyway.
///
/// Short enough that a worker's result appears promptly, long enough that an
/// idle interface costs no measurable CPU — §10 budgets idle at about zero.
const TICK: Duration = Duration::from_millis(100);

/// How often to ask whether anything else changed the mailbox.
///
/// A second is under what anyone notices for someone else's change, and it
/// keeps the idle cost to one indexed query per account per second — which is
/// what §10's "idle CPU ~0%" allows.
const EXTERNAL_CHECK: Duration = Duration::from_secs(1);

/// How often to sync by itself: the same five minutes as the window and the
/// iOS app. Counted from the end of the last pass, whoever started it.
const AUTO_SYNC: Duration = Duration::from_secs(5 * 60);

/// Whether to sync without being asked. `MAILBOX_AUTO_SYNC=off` leaves it to
/// `@`: for a store seeded with mail no server has, which a sync would
/// rightly empty — the end-to-end suite's benchmark mailbox.
fn auto_sync_enabled() -> bool {
    !matches!(
        std::env::var("MAILBOX_AUTO_SYNC").as_deref(),
        Ok("off") | Ok("0") | Ok("false")
    )
}

/// Runs the interface until the user quits.
pub fn run(opts: SessionOptions, tracer: Tracer, clock: Clock) -> Result<()> {
    // Empty is a valid mailbox: §9's setup is one line, and an interface that
    // refused to start until it had been run is an interface the line cannot
    // be read from. The index draws the guide instead (see `ui::draw_setup`).
    let mut workspace = Workspace::open_or_empty(&opts, tracer.clone(), clock.clone())?;
    let config = workspace.config().clone();
    let (keymap, unknown) = Keymap::from_config(&config);

    let mut app = App::new();
    app.reload(&workspace)?;
    // The folder pane's contents, read once here and again on every reload.
    // It stays shut until `Left` asks for it: §7 opens on the mail, not on a
    // list of places mail could be.
    let _ = app.load_folders(&workspace);
    if !unknown.is_empty() {
        // Said rather than swallowed: a typo in `[keys]` that silently does
        // nothing is a rebinding the user believes is live.
        app.status = format!("unknown key bindings ignored: {}", unknown.join(", "));
    }

    let mut terminal = enter()?;
    let (tx, rx) = mpsc::channel();
    let result = event_loop(
        &mut terminal,
        &mut app,
        &mut workspace,
        &keymap,
        &opts,
        &tracer,
        &clock,
        &tx,
        &rx,
    );
    leave(&mut terminal)?;
    result
}

type Term = Terminal<CrosstermBackend<io::Stdout>>;

fn enter() -> Result<Term> {
    enable_raw_mode().map_err(|e| Error::usage(format!("this is not a terminal: {e}")))?;
    let mut stdout = io::stdout();
    stdout.execute(EnterAlternateScreen)?;
    let terminal = Terminal::new(CrosstermBackend::new(stdout))?;
    Ok(terminal)
}

fn leave(terminal: &mut Term) -> Result<()> {
    // Best-effort throughout: a failure here must not stop the others, or a
    // panic partway through leaves the user with a broken terminal.
    let _ = disable_raw_mode();
    let _ = terminal.backend_mut().execute(LeaveAlternateScreen);
    let _ = terminal.show_cursor();
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn event_loop(
    terminal: &mut Term,
    app: &mut App,
    workspace: &mut Workspace,
    keymap: &Keymap,
    opts: &SessionOptions,
    tracer: &Tracer,
    clock: &Clock,
    tx: &Sender<Update>,
    rx: &Receiver<Update>,
) -> Result<()> {
    // §10 budgets idle CPU at about zero, so the loop draws when something
    // changed rather than on every tick. Without this an idle interface
    // repaints ten times a second forever.
    let mut needs_redraw = true;

    // Where this interface has read the change feed to (§6.4). Anything that
    // moves it — the web interface, a `sync --watch` in another terminal, a
    // `mailbox flag` in a script — is something this listing has to notice,
    // and until it did the TUI would sit showing mail that had been moved or
    // deleted somewhere else.
    let mut seen = latest_change(workspace);
    let mut last_checked = Instant::now();
    // Mail that arrived while the interface was shut is what it was opened
    // for, so the first pass starts straight away.
    let mut next_sync = Instant::now();
    let auto_sync = auto_sync_enabled();

    loop {
        if needs_redraw {
            if app.repaint {
                terminal.clear()?;
                app.repaint = false;
            }
            let mut links = Vec::new();
            terminal.draw(|frame| links = crate::ui::draw(frame, app, keymap))?;
            // After the frame, never during it: see [`crate::markdown::LinkSpan`].
            mark_hyperlinks(&links)?;
            needs_redraw = false;
        }

        // Anything a worker finished. Drained without blocking, so a busy
        // worker never holds up a keystroke.
        while let Ok(update) = rx.try_recv() {
            needs_redraw = true;
            match update {
                Update::SyncQuiet => {
                    app.syncing = false;
                    app.body_failed.clear();
                    app.dirty = true;
                    next_sync = Instant::now() + AUTO_SYNC;
                }
                Update::SyncFinished(outcome) => {
                    app.syncing = false;
                    app.body_failed.clear();
                    next_sync = Instant::now() + AUTO_SYNC;
                    app.status = match outcome {
                        Ok(summary) => summary,
                        Err(e) => format!("sync failed: {e}"),
                    };
                    app.dirty = true;
                }
                Update::Status(text) => app.status = text,
                Update::BodyFetched { id, outcome } => {
                    app.fetching_body = None;
                    match outcome {
                        // Only if it is still the message on screen; the
                        // cursor may have moved on while this was fetching.
                        Ok(true) => {
                            let showing = app.open.as_ref().is_some_and(|m| m.summary.id == id);
                            if showing && app.current_id().as_deref() == Some(id.as_str()) {
                                let scroll = app.body_scroll;
                                if load_open_message(app, workspace).is_ok() {
                                    app.body_scroll = scroll;
                                }
                            }
                        }
                        Ok(false) => {
                            app.body_failed
                                .insert(id, "the server has no copy of it".to_string());
                        }
                        Err(e) => {
                            app.body_failed.insert(id, e);
                        }
                    }
                }
            }
        }

        // §5.1 fetches bodies lazily, so opening mail older than the prefetch
        // window is when its body is wanted. The message paints from the store
        // at once; the body follows from a worker.
        if let Some(id) = body_to_fetch(app) {
            app.fetching_body = Some(id.clone());
            needs_redraw = true;
            start_body_fetch(opts.clone(), tracer.clone(), clock.clone(), tx.clone(), id);
        }

        // Cheap enough to do on a timer: one indexed `MAX(seq)` per account,
        // and only when a second has passed since the last look.
        if last_checked.elapsed() >= EXTERNAL_CHECK {
            last_checked = Instant::now();

            // With nothing configured, what this is waiting for is the account
            // itself — added by `mailbox accounts add` in another terminal.
            // The change feed cannot report that, because there is no store
            // for it to be reported in; the config is what has to be re-read.
            if workspace.is_empty() && reopen_if_configured(workspace, opts, tracer, clock) {
                seen = latest_change(workspace);
                app.status = "account added".to_string();
                app.dirty = true;
                needs_redraw = true;
            }

            let now = latest_change(workspace);
            if now != seen {
                seen = now;
                app.dirty = true;
                // Not a status message: a listing quietly staying correct is
                // not news, and the alternative is a line that appears every
                // time anything anywhere touches the mailbox.
            }
        }

        if auto_sync && Instant::now() >= next_sync && !app.syncing {
            // Pushed on whether or not a pass starts, so an interface with no
            // account yet does not try again ten times a second.
            next_sync = Instant::now() + AUTO_SYNC;
            if !app.no_accounts && !workspace.is_empty() {
                app.syncing = true;
                needs_redraw = true;
                start_sync(
                    opts.clone(),
                    tracer.clone(),
                    clock.clone(),
                    tx.clone(),
                    true,
                );
            }
        }

        if app.dirty {
            // A failed reload is a status line, not the end of the session:
            // the store can be locked for a moment by another process, and
            // dropping someone out of their mail for it would be absurd.
            if let Err(e) = app.reload(workspace) {
                app.status = format!("could not reload the list: {e}");
                app.dirty = false;
            }
            // The counts beside the folders are unread counts, and a reload
            // is usually a reload because one of them changed.
            let _ = app.load_folders(workspace);
            needs_redraw = true;
        }

        if !event::poll(TICK)? {
            continue;
        }
        match event::read()? {
            Event::Key(key) => {
                let started = Instant::now();
                // Whatever goes wrong in handling one key, the answer is
                // almost never "close the mail client". Before this, any error
                // from any handler propagated out of the loop and the
                // interface vanished — taking the session, the search, and
                // whatever was half-typed with it. The error belongs on the
                // status line, where it can be read.
                match handle_key(app, workspace, keymap, opts, tracer, clock, tx, key) {
                    Ok(true) => return Ok(()),
                    Ok(false) => {}
                    Err(e) => {
                        tracer.emit1("tui.key_failed", "error", e.to_string());
                        app.status = e.to_string();
                        // The list is the most likely thing to be out of date
                        // when a key fails, so put it right on the way out.
                        app.dirty = true;
                    }
                }
                needs_redraw = true;
                // §10 budgets a keystroke at 16 ms. Recorded rather than
                // enforced: the trace is where a slow key shows up, and failing
                // the user's keystroke would be a worse answer than being slow.
                let elapsed = started.elapsed();
                if elapsed > Duration::from_millis(16) {
                    tracer.emit(
                        "tui.slow_key",
                        serde_json::json!({
                            "key": describe_key(&key),
                            "ms": elapsed.as_millis()
                        }),
                    );
                }
            }
            // A resize changes the layout, so it has to repaint.
            Event::Resize(_, _) => needs_redraw = true,
            _ => {}
        }
    }
}

/// Returns true when the interface should exit.
#[allow(clippy::too_many_arguments)]
fn handle_key(
    app: &mut App,
    workspace: &mut Workspace,
    keymap: &Keymap,
    opts: &SessionOptions,
    tracer: &Tracer,
    clock: &Clock,
    tx: &Sender<Update>,
    key: crossterm::event::KeyEvent,
) -> Result<bool> {
    // A prompt eats printable keys, so `/` then `d` searches for "d" rather
    // than deleting something. Getting this backwards is how a search box
    // destroys mail.
    if app.prompt.is_some() {
        match key.code {
            KeyCode::Esc => {
                app.cancel_prompt();
                app.dirty = true;
                return Ok(false);
            }
            KeyCode::Enter => {
                let effect = app.submit_prompt();
                return apply_effect(app, workspace, opts, tracer, clock, tx, effect);
            }
            KeyCode::Backspace => {
                app.backspace_prompt();
                refresh_live_search(app);
                return Ok(false);
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                app.type_into_prompt(c);
                refresh_live_search(app);
                return Ok(false);
            }
            _ => return Ok(false),
        }
    }

    // The help view closes on anything, so it never becomes a place to be stuck.
    if app.view == View::Help {
        app.view = View::List;
        return Ok(false);
    }

    let Some(action) = keymap.action(&describe_key(&key)) else {
        return Ok(false);
    };

    // The store writes are performed here, where the session lives.
    let performed = match action {
        Action::ToggleRead => Some(toggle_flag(app, opts, tracer, clock, "seen")?),
        Action::ToggleFlagged => Some(toggle_flag(app, opts, tracer, clock, "flagged")?),
        Action::Archive => Some(move_to(app, opts, tracer, clock, "archive")?),
        Action::Delete => {
            let entry = app.current().map(|message| UndoEntry {
                id: message.id.clone(),
                account: message.account.clone(),
                folder: message.folder.clone(),
            });
            let status = move_to(app, opts, tracer, clock, "trash")?;
            if let Some(entry) = entry {
                app.undo.push(entry);
            }
            Some(status)
        }
        Action::Spam => Some(move_to(app, opts, tracer, clock, "junk")?),
        Action::Undo => Some(undo_last(app, opts, tracer, clock)?),
        _ => None,
    };
    if let Some(status) = performed {
        app.status = status;
        app.dirty = true;
        // Moving a message out of the current list should leave the cursor
        // where it was, pointing at whatever moved up into that row.
        follow_with_preview(app, workspace)?;
        return Ok(false);
    }

    // The attachments come with the message, so the list has to load the one
    // under the cursor before there is anything to list.
    if action == Action::Attachments && app.view == View::List {
        load_open_message(app, workspace)?;
    }
    let effect = app.handle(action);
    // The preview follows the cursor: the point of it is to arrow down a list
    // and see each message, so a move with it open reloads it too.
    let moved_with_preview = app.side == crate::app::Side::Preview
        && matches!(
            action,
            Action::Down
                | Action::Up
                | Action::PageDown
                | Action::PageUp
                | Action::Top
                | Action::Bottom
        );
    if action == Action::Open
        || action == Action::Thread
        || action == Action::PaneRight
        || moved_with_preview
    {
        // A row can name a message that is no longer there: something else
        // moved or expunged it between the last reload and this keystroke.
        // That is a stale listing, not a failure — say so, put the listing
        // right, and stay in the interface.
        if let Err(e) = load_open_message(app, workspace) {
            if matches!(e, Error::NotFound { .. }) {
                // Named, because "that message is gone" is untraceable: the id
                // is what makes it possible to check with `mailbox show`
                // whether the store really lost it or something else is wrong.
                let id = app.current_id().unwrap_or_default();
                app.back_to_list();
                app.status = format!(
                    "{} is not in the store any more — the list was out of date",
                    &id[..id.len().min(7)]
                );
                app.dirty = true;
                return Ok(false);
            }
            return Err(e);
        }
    }
    let quit = apply_effect(app, workspace, opts, tracer, clock, tx, effect)?;
    if action == Action::MarkRead {
        follow_with_preview(app, workspace)?;
    }
    Ok(quit)
}

/// Keeps the preview on the message the cursor lands on after a triage key.
///
/// The list is reloaded first rather than on the next tick: the message just
/// moved or read may have left it, and the preview would otherwise go on
/// showing it — or show it again — in place of the one that moved up.
fn follow_with_preview(app: &mut App, workspace: &Workspace) -> Result<()> {
    if app.side != crate::app::Side::Preview {
        return Ok(());
    }
    app.reload(workspace)?;
    load_open_message(app, workspace)
}

/// Filtering as you type (§7).
///
/// The query is only adopted when it parses: a half-typed `from:` is not an
/// error to show someone mid-word, it is a query that is not finished yet.
fn refresh_live_search(app: &mut App) {
    let Some(text) = app.live_search().map(str::to_string) else {
        return;
    };
    if text.trim().is_empty() {
        app.query.clear();
        app.dirty = true;
        return;
    }
    // A half-typed word should match what it is the start of: `postm` finds
    // `postmortem`. Only a trailing bare word gets this — a structured term
    // like `from:ali` already substring-matches, and a quoted phrase means
    // exactly itself.
    let query = as_prefix_search(&text);
    if mailbox_core::query::parse(&query, &Clock::from_env()).is_ok() {
        app.query = query;
        app.dirty = true;
    }
}

/// Turns the last bare word of a query into a prefix term.
fn as_prefix_search(text: &str) -> String {
    let trimmed = text.trim_end();
    let Some(last) = trimmed.rsplit(' ').next() else {
        return text.to_string();
    };
    // Leave anything that is already a term, a phrase, or an operator alone.
    let plain = !last.is_empty()
        && !last.contains(':')
        && !last.contains('"')
        && !last.ends_with('*')
        && !last.starts_with('-')
        && !matches!(last, "AND" | "OR" | "NOT")
        && last.chars().all(|c| c.is_alphanumeric());
    if plain {
        format!("{trimmed}*")
    } else {
        text.to_string()
    }
}

/// Reopens the workspace once an account exists, and says whether one did.
///
/// Only ever called from the empty state, so this costs a config read a second
/// on the first-launch screen and nothing at all afterwards.
fn reopen_if_configured(
    workspace: &mut Workspace,
    opts: &SessionOptions,
    tracer: &Tracer,
    clock: &Clock,
) -> bool {
    match Workspace::open_or_empty(opts, tracer.clone(), clock.clone()) {
        Ok(reopened) if !reopened.is_empty() => {
            *workspace = reopened;
            true
        }
        // Still nothing, or a config half-written by whatever is editing it.
        // Either way the guide stays up and this looks again in a second,
        // which is a better answer than tearing the interface down over a
        // file that is about to be valid.
        _ => false,
    }
}

/// Where every account's change feed stands, as one comparable value.
///
/// Errors collapse to zero rather than propagating: this is a "has anything
/// happened" check, and failing the whole interface because one store was
/// briefly locked would be a poor trade.
fn latest_change(workspace: &Workspace) -> Vec<i64> {
    workspace
        .sessions()
        .iter()
        .map(|s| s.store().latest_change().unwrap_or(0))
        .collect()
}

fn load_open_message(app: &mut App, workspace: &Workspace) -> Result<()> {
    let Some(id) = app.current_id() else {
        return Ok(());
    };
    // Read-only and from the store: opening a message must paint now, and the
    // body fetch that §5.1 might want is not worth blocking a keystroke on.
    let detail = workspace.show(
        &IdRef::Id(id),
        &RenderOptions {
            strip_quotes: false,
            // Markdown, not flat text: most mail is HTML, and Markdown is what
            // the core makes of it while keeping the structure — headings,
            // lists, emphasis, links — that the flat form throws away. The
            // renderer turns the markers into styles (§7), so nobody sees a
            // `**`.
            format: mailbox_api::BodyFormat::Md,
            ..Default::default()
        },
        false,
    )?;
    app.open = detail.message;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn apply_effect(
    app: &mut App,
    workspace: &mut Workspace,
    opts: &SessionOptions,
    tracer: &Tracer,
    clock: &Clock,
    tx: &Sender<Update>,
    effect: Effect,
) -> Result<bool> {
    match effect {
        Effect::None => Ok(false),
        Effect::Quit => Ok(true),
        Effect::StartSync => {
            // There is nothing to sync with, and the worker would come back a
            // second later with the same news in less useful words.
            if app.no_accounts {
                app.status =
                    "no account yet — run `mailbox accounts add you@example.com`".to_string();
                return Ok(false);
            }
            if app.syncing {
                return Ok(false);
            }
            app.syncing = true;
            app.status = String::new();
            start_sync(
                opts.clone(),
                tracer.clone(),
                clock.clone(),
                tx.clone(),
                false,
            );
            Ok(false)
        }
        // Not suspended: the opener detaches and its output is discarded, so
        // the interface never loses the terminal for it.
        Effect::OpenUrl(url) => {
            app.status = match mailbox_core::open::open_url(&url) {
                Ok(()) => format!("opened {url}"),
                Err(e) => format!("{e}"),
            };
            Ok(false)
        }
        Effect::Copy(text) => {
            // Straight at the terminal: it owns the clipboard, and under tmux
            // or ssh it is the only thing that can reach the right one.
            // "sent to", not "copied": OSC 52 has no reply, and a terminal
            // may be configured to refuse it. Claiming success we cannot
            // observe is how someone loses a URL they thought they had.
            app.status = match mailbox_core::clipboard::copy(&mut io::stdout(), &text) {
                Ok(()) => format!("sent to the clipboard: {text}"),
                Err(e) => format!("could not copy: {e}"),
            };
            Ok(false)
        }
        Effect::Save(request) => {
            app.status = "saving…".to_string();
            start_save(
                opts.clone(),
                tracer.clone(),
                clock.clone(),
                tx.clone(),
                request,
            );
            Ok(false)
        }
        Effect::Write(write) => {
            app.status = perform_write(opts, tracer, clock, &write)?;
            app.dirty = true;
            Ok(false)
        }
        Effect::Suspend(task) => {
            run_suspended(app, opts, tracer, clock, task)?;
            app.dirty = true;
            let _ = workspace;
            Ok(false)
        }
    }
}

/// Syncs on a worker thread.
///
/// §7 forbids modal "please wait" states, so the sync gets its own thread and
/// its own store handle; the interface keeps painting from the store it
/// already has, and picks up the result when it arrives.
///
/// `auto` is a pass the timer started. It reports only what is news — new
/// mail, an account that failed — and says nothing when another process holds
/// the sync (a `sync --watch` elsewhere), which is the normal case for it.
fn start_sync(opts: SessionOptions, tracer: Tracer, clock: Clock, tx: Sender<Update>, auto: bool) {
    std::thread::spawn(move || {
        let mut writable = opts;
        writable.read_only = false;
        let outcome = Workspace::open(&writable, tracer, clock).and_then(|mut w| {
            // §4.1: one sync engine per account. Held for the pass only,
            // so this conflicts with something actually syncing — a
            // `sync --watch` in another terminal — rather than with
            // anything merely running. The refusal explains that the
            // user's own flags and moves are queued and will be pushed by
            // whatever holds it.
            let _owners: Vec<_> = w
                .sessions()
                .iter()
                .map(|s| mailbox_core::owner::Owner::acquire(s.store().dir(), &s.account_id))
                .collect::<mailbox_core::error::Result<_>>()?;
            w.sync(&SyncOptions::default())
        });
        let update = match outcome {
            Err(mailbox_core::error::Error::Conflict(_)) if auto => Update::SyncQuiet,
            Err(e) => Update::SyncFinished(Err(e.to_string())),
            Ok(result) => {
                let added: u32 = result.synced.iter().map(|r| r.messages_added).sum();
                let removed: u32 = result.synced.iter().map(|r| r.messages_removed).sum();
                if auto && added == 0 && result.errors.is_empty() {
                    Update::SyncQuiet
                } else {
                    Update::SyncFinished(Ok(sync_summary(&result, added, removed)))
                }
            }
        };
        let _ = tx.send(update);
    });
}

/// What a pass did, in the status line's few words.
fn sync_summary(result: &mailbox_api::SyncResult, added: u32, removed: u32) -> String {
    let summary = match (added, removed) {
        (0, 0) => "up to date".to_string(),
        (a, 0) => format!("{a} new"),
        (a, r) => format!("{a} new, {r} gone"),
    };
    // An account that could not sync would otherwise read as "up to date"
    // for as long as it keeps failing.
    match result.errors.as_slice() {
        [] => summary,
        errors => format!(
            "{summary}; not synced: {}",
            errors
                .iter()
                .map(|e| format!("{} ({})", e.account, e.message))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// The open message, if its body is missing and nothing has tried for it yet.
fn body_to_fetch(app: &App) -> Option<String> {
    if app.no_accounts || app.fetching_body.is_some() {
        return None;
    }
    let open = app.open.as_ref()?;
    if open.body.is_some() || app.body_failed.contains_key(&open.summary.id) {
        return None;
    }
    Some(open.summary.id.clone())
}

/// Fetches one message's body on a worker thread, into the store.
fn start_body_fetch(
    opts: SessionOptions,
    tracer: Tracer,
    clock: Clock,
    tx: Sender<Update>,
    id: String,
) {
    std::thread::spawn(move || {
        let outcome = (|| -> Result<bool> {
            let mut writable = opts;
            writable.read_only = false;
            let mut workspace = Workspace::open(&writable, tracer, clock)?;
            workspace.ensure_body(&IdRef::Id(id.clone()))
        })()
        .map_err(|e| match e {
            Error::Conflict(_) => "another mailbox is syncing; trying again after it".to_string(),
            e => e.to_string(),
        });
        let _ = tx.send(Update::BodyFetched { id, outcome });
    });
}

/// Saves a message or an attachment on a worker thread.
///
/// A worker for the same reason a sync gets one: the body may not be here
/// yet, and fetching it is a network round trip the keys must not wait on.
fn start_save(
    opts: SessionOptions,
    tracer: Tracer,
    clock: Clock,
    tx: Sender<Update>,
    request: crate::app::SaveRequest,
) {
    std::thread::spawn(move || {
        let outcome = (|| -> Result<String> {
            let target = mailbox_core::attach::save_target(&request.path, &request.filename)?;
            let mut writable = opts;
            writable.read_only = false;
            let mut workspace = Workspace::open(&writable, tracer, clock)?;
            let id = IdRef::Id(request.id.clone());
            let file = match &request.part {
                Some(part) => workspace.attachment_file(&id, part)?,
                None => workspace.message_file(&id)?,
            };
            mailbox_core::attach::write(&target, &file.bytes)?;
            Ok(format!("saved to {}", target.display()))
        })();
        let _ = tx.send(Update::Status(match outcome {
            Ok(status) => status,
            Err(e) => format!("could not save: {e}"),
        }));
    });
}

/// Hands the terminal to an editor or a command, and takes it back.
fn run_suspended(
    app: &mut App,
    opts: &SessionOptions,
    tracer: &Tracer,
    clock: &Clock,
    task: SuspendedTask,
) -> Result<()> {
    let _ = disable_raw_mode();
    let _ = io::stdout().execute(LeaveAlternateScreen);

    let outcome = suspended_task(opts, tracer, clock, &task);

    // The terminal comes back whatever happened, so a failing editor cannot
    // strand the user in raw mode.
    let _ = enable_raw_mode();
    let _ = io::stdout().execute(EnterAlternateScreen);
    app.repaint = true;

    app.status = match outcome {
        Ok(status) => status,
        Err(e) => format!("failed: {e}"),
    };
    Ok(())
}

fn suspended_task(
    opts: &SessionOptions,
    tracer: &Tracer,
    clock: &Clock,
    task: &SuspendedTask,
) -> Result<String> {
    // The CLI already knows how to compose, reply, and forward — including the
    // editor handling and the outbox — so the TUI runs it rather than growing a
    // second copy of that logic (§4: if a frontend needs logic the core lacks,
    // it belongs in the core; here it is already in the binary).
    let exe = std::env::current_exe()
        .map_err(|e| Error::usage(format!("cannot find my own binary: {e}")))?;

    match task {
        SuspendedTask::Pipe { id, command } => {
            let mut writable = opts.clone();
            writable.read_only = false;
            let session = Session::open(&writable, tracer.clone(), clock.clone())?;
            let raw = session.raw(&IdRef::Id(id.clone()))?;

            let mut child = std::process::Command::new("sh")
                .arg("-c")
                .arg(command)
                .stdin(std::process::Stdio::piped())
                .spawn()
                .map_err(|e| Error::usage(format!("could not run `{command}`: {e}")))?;
            if let Some(stdin) = child.stdin.as_mut() {
                let _ = stdin.write_all(&raw);
            }
            let status = child.wait()?;
            Ok(format!("piped to `{command}` ({status})"))
        }
        SuspendedTask::Compose => {
            let status = std::process::Command::new(&exe).arg("compose").status()?;
            Ok(editor_outcome(status, "composed", "compose"))
        }
        SuspendedTask::Reply { id, all } => {
            let mut command = std::process::Command::new(&exe);
            command.arg("reply").arg(id);
            if *all {
                command.arg("--all");
            }
            let status = command.status()?;
            Ok(editor_outcome(status, "reply queued", "reply"))
        }
        SuspendedTask::Forward { id } => {
            let status = std::process::Command::new(&exe)
                .arg("reply")
                .arg(id)
                .arg("--forward")
                .status()?;
            Ok(editor_outcome(status, "forward queued", "forward"))
        }
    }
}

/// What a `compose` or `reply` child's exit status means for the status line.
/// It exits 1 when the person backed out, so nothing was queued.
fn editor_outcome(status: std::process::ExitStatus, done: &str, what: &str) -> String {
    match status.code() {
        Some(0) => done.to_string(),
        Some(1) => "nothing sent".to_string(),
        _ => format!("{what} failed ({status})"),
    }
}

/// Marks up the links the frame just drew, if the terminal wants them.
fn mark_hyperlinks(links: &[crate::markdown::LinkSpan]) -> Result<()> {
    if links.is_empty() || !crate::markdown::hyperlinks_wanted() {
        return Ok(());
    }
    crate::markdown::write_hyperlinks(&mut io::stdout(), links)?;
    Ok(())
}

/// Performs a write the state machine asked for.
///
/// The session is opened here rather than held, for the same reason the flag
/// and move keys open one: the interface's own handle is read-only (§4.1), and
/// a write that borrowed it would make every repaint contend with a sync.
fn perform_write(
    opts: &SessionOptions,
    tracer: &Tracer,
    clock: &Clock,
    write: &crate::app::Write,
) -> Result<String> {
    use crate::app::Write;

    let mut writable = opts.clone();
    writable.read_only = false;
    let mut session = Session::open(&writable, tracer.clone(), clock.clone())?;
    let target = [IdRef::Id(match write {
        Write::Tag { id, .. } | Write::Snooze { id, .. } | Write::MarkRead { id } => id.clone(),
    })];

    match write {
        Write::Tag { tag, .. } => {
            let spec = mailbox_core::session::FlagSpec {
                add_tags: vec![tag.to_ascii_lowercase()],
                ..Default::default()
            };
            session.flag(&target, &spec)?;
            Ok(format!("tagged {tag}"))
        }
        Write::MarkRead { .. } => {
            let spec = mailbox_core::session::FlagSpec {
                add_flags: vec![mailbox_core::flags::SEEN.to_string()],
                ..Default::default()
            };
            session.flag(&target, &spec)?;
            // Nothing to say: the row stops being bold, which is the whole
            // report anyone wants.
            Ok(String::new())
        }
        Write::Snooze { until, .. } => {
            // The time is parsed here because the grammar lives in the core and
            // its answer depends on the injected clock. A time that does not
            // parse is the user's typo, not a failure: it goes to the status
            // line and the message stays where it is.
            match mailbox_core::store::snooze::parse_until(until, clock) {
                Ok(when) => {
                    session.snooze(&target, when)?;
                    Ok(format!(
                        "snoozed until {} — on {}",
                        mailbox_core::clock::format_rfc3339(when),
                        mailbox_core::paths::device_name()
                    ))
                }
                Err(e) => Ok(format!("{e}")),
            }
        }
    }
}

fn toggle_flag(
    app: &App,
    opts: &SessionOptions,
    tracer: &Tracer,
    clock: &Clock,
    flag: &str,
) -> Result<String> {
    let Some(target) = app.target() else {
        return Ok(String::new());
    };
    let has = app
        .current()
        .map(|m| m.flags.iter().any(|f| f == flag))
        .unwrap_or(false);

    let mut writable = opts.clone();
    writable.account = app.current().map(|message| message.account.clone());
    writable.read_only = false;
    let mut session = Session::open(&writable, tracer.clone(), clock.clone())?;

    let spec = if has {
        mailbox_core::session::FlagSpec {
            remove_flags: vec![flag.to_string()],
            ..Default::default()
        }
    } else {
        mailbox_core::session::FlagSpec {
            add_flags: vec![flag.to_string()],
            ..Default::default()
        }
    };
    let written: Vec<Written> = session.flag(std::slice::from_ref(&target), &spec)?;
    Ok(if written.iter().any(|w| w.changed) {
        format!("{}{flag}", if has { "-" } else { "+" })
    } else {
        String::new()
    })
}

fn move_to(
    app: &App,
    opts: &SessionOptions,
    tracer: &Tracer,
    clock: &Clock,
    special_use: &str,
) -> Result<String> {
    let Some(target) = app.target() else {
        return Ok(String::new());
    };
    let mut writable = opts.clone();
    // The unified TUI can display messages from every account. Route the
    // write through the account that owns the selected message; otherwise a
    // special-folder lookup happens on the default account and may report
    // that `trash` does not exist there.
    writable.account = app.current().map(|message| message.account.clone());
    writable.read_only = false;
    let mut session = Session::open(&writable, tracer.clone(), clock.clone())?;
    let folder = session.special_folder(special_use)?;
    session.move_to(std::slice::from_ref(&target), &folder)?;
    Ok(format!("moved to {folder}"))
}

fn undo_last(
    app: &mut App,
    opts: &SessionOptions,
    tracer: &Tracer,
    clock: &Clock,
) -> Result<String> {
    let Some(entry) = app.undo.pop() else {
        return Ok("nothing to undo".to_string());
    };
    let mut writable = opts.clone();
    writable.account = Some(entry.account.clone());
    writable.read_only = false;
    let mut session = Session::open(&writable, tracer.clone(), clock.clone())?;
    session.move_to(&[IdRef::Id(entry.id)], &entry.folder)?;
    Ok(format!("restored to {}", entry.folder))
}
