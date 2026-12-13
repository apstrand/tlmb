//! What the browser is served.
//!
//! §3 says the web interface is compiled into every build, so these are
//! compiled in rather than read from a directory beside the binary: a mail
//! client that stops working when a file moves is not self-contained, and a
//! path read at runtime is a path someone can substitute.
//!
//! Three files and no build step. That is a consequence of §16's decision to
//! build the graphical interface from DOM: there is no bundler, no wasm
//! module, and no toolchain to install before `cargo build` produces something
//! that works. `mailbox gui` shows the same three files in a webview.

use crate::http::Response;

const INDEX: &str = include_str!("../web/index.html");
pub(crate) const STYLE: &str = include_str!("../web/style.css");
pub(crate) const SCRIPT: &str = include_str!("../web/mailbox.js");

pub const UNAUTHORIZED: &str = include_str!("../web/unauthorized.html");

pub(crate) fn index(token: &str, setup_allowed: bool, backend: &str) -> String {
    let build = mailbox_core::build::INFO;
    INDEX
        .replace("{{TOKEN}}", token)
        .replace("{{SETUP}}", if setup_allowed { "1" } else { "" })
        .replace("{{BACKEND}}", backend)
        // Which build served this page (§4). Escaped like anything else put
        // into an attribute: these come from `Cargo.toml` and from git, so
        // they are not a visitor's doing, but "it cannot contain a quote" is
        // exactly the assumption that stops being true later.
        .replace("{{VERSION}}", &attr(&build.short()))
        .replace("{{BUILD}}", &attr(&format!("mailbox {}", build.long())))
}

/// Text made safe for a double-quoted HTML attribute.
fn attr(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

pub fn serve(path: &str, token: Option<&str>, setup_allowed: bool) -> Response {
    match path {
        "/" | "/index.html" => {
            // The token is written into the page rather than left in the URL or
            // read from the cookie: the cookie is `HttpOnly` by design, and the
            // API wants the token in a header (see `server`).
            //
            // Whether the setup form is offered is decided here too, rather
            // than by the page trying a write to find out: a form that appears
            // and then refuses on submit is worse than one that was never
            // shown, and the answer depends on how this server was bound.
            let page = index(token.unwrap_or(""), setup_allowed, "http");
            Response::new(200, "text/html; charset=utf-8", page.into_bytes())
                // The page loads nothing from anywhere else, and says so. A
                // sender's HTML renders in a sandboxed frame under its own,
                // stricter policy (§9).
                .with(
                    "Content-Security-Policy",
                    // `style-src` allows inline because a `srcdoc` frame
                    // inherits this policy, and the frame that renders a
                    // message carries its own stylesheet inline — it has a
                    // unique origin and cannot fetch one. The frame then
                    // narrows the policy again for the sender's markup.
                    "default-src 'none'; script-src 'self'; \
                     style-src 'self' 'unsafe-inline'; connect-src 'self'; \
                     img-src 'self' data:; frame-src 'self'; \
                     base-uri 'none'; form-action 'none'",
                )
        }
        "/style.css" => Response::new(200, "text/css; charset=utf-8", STYLE.as_bytes().to_vec()),
        "/mailbox.js" => Response::new(
            200,
            "text/javascript; charset=utf-8",
            SCRIPT.as_bytes().to_vec(),
        ),
        _ => Response::text(404, "not found"),
    }
}

#[cfg(test)]
mod tests {
    /// The DOM client *is* the GUI. These are the keys §7 shares with the
    /// terminal, plus `g` for sync. A missing one here is a missing one in
    /// the window.
    #[test]
    fn the_client_has_the_terminals_keys() {
        let js = super::SCRIPT;
        for needle in [
            "j:", "k:", "u:", "f:", "s:", "d:", "z:", r#""/":"#, "m:", "r:", "R:", "F:", "g:",
        ] {
            assert!(
                js.contains(needle),
                "mailbox.js is missing the {needle} binding"
            );
        }
        assert!(
            js.contains("__MAILBOX_SHELL__"),
            "the desktop shell has no way to introduce itself"
        );
        assert!(
            js.contains("multi-account"),
            "§7's per-account colour has nowhere to land"
        );
    }

    /// A screenshot of the window should say which build it is, so the page
    /// carries the stamp rather than making someone ask the binary.
    #[test]
    fn the_page_says_which_build_served_it() {
        let page = super::index("t", true, "http");
        let build = mailbox_core::build::INFO;
        assert!(!page.contains("{{VERSION}}"), "version left unsubstituted");
        assert!(!page.contains("{{BUILD}}"), "build left unsubstituted");
        assert!(
            page.contains(&format!(r#"data-version="{}""#, build.short())),
            "no version in the page config"
        );
        assert!(
            page.contains(build.version),
            "the page does not name the version"
        );
        // The bar is where it is shown, and the script is what puts it there.
        assert!(super::INDEX.contains(r#"id="version""#));
        assert!(super::SCRIPT.contains("dataset.version"));
    }

    /// Nothing in the stamp may close the attribute it is written into. The
    /// values come from `Cargo.toml` and git today; the escaping is what
    /// keeps that from being load-bearing.
    #[test]
    fn the_build_stamp_is_escaped_into_its_attribute() {
        assert_eq!(
            super::attr(r#"a "b" <c> & d"#),
            "a &quot;b&quot; &lt;c&gt; &amp; d"
        );
    }

    /// The packaged desktop app updates itself (mailbox-ui's `update.rs`), and
    /// the only place it can say so is this page. The names are the shell's
    /// side of the contract: the event it dispatches and the commands it
    /// grants.
    #[test]
    fn the_page_can_show_a_desktop_update() {
        assert!(super::INDEX.contains(r#"id="update-action""#));
        for needle in [
            "mailbox-update",
            "update_status",
            "update_check",
            "update_install",
            "update_restart",
        ] {
            assert!(
                super::SCRIPT.contains(needle),
                "mailbox.js is missing {needle}"
            );
        }
    }

    /// A progress poll that outlives its sync pass never stops, and every
    /// later pass leaves another one behind it — which is how a window left
    /// open for days ends up spending its time asking what a finished sync is
    /// doing. `clearTimeout` cannot catch a chain waiting on a reply, so the
    /// chain checks whether it is still wanted after the await as well as
    /// before.
    #[test]
    fn the_progress_poll_stops_when_its_sync_does() {
        let js = super::SCRIPT;
        assert!(
            js.contains("async function pollProgress(run)"),
            "the poll chain has no generation to be stopped by"
        );
        assert_eq!(
            js.matches("if (run !== progressRun) return;").count(),
            2,
            "the poll must check it is still wanted after the await, not only before"
        );
        assert!(
            js.contains("progressRun += 1;"),
            "stopping has to invalidate a chain, not just cancel a timer"
        );
    }

    /// `w` marks a message read without reloading, and the default listing is
    /// sorted unread first — so the next listing files that message below the
    /// mail still unread and the rows after it move up one. A cursor restored
    /// by its old index then lands a row too far, and the message that moved
    /// into that row is never seen: one skipped for every `w` followed by a
    /// triage key. The place has to be the next message by name.
    /// `mailbox-tui` holds the same rule in
    /// `reading_one_message_and_filing_the_next_skips_nothing`.
    #[test]
    fn the_cursor_lands_on_a_message_rather_than_an_index() {
        let js = super::SCRIPT;
        assert!(
            js.contains("function landingSpot(messages, previous, below, previousAt)"),
            "the listing has no place to put the cursor back"
        );
        assert!(
            js.contains("const next = below.map(at).find((i) => i >= 0);"),
            "the restore does not look for the message that was below the cursor"
        );
    }

    /// A reload of the same list keeps the rows where they are on screen, so
    /// `w` and `d` do not re-sort the list under the cursor. Driven end to
    /// end by `tests/e2e/guest/tests/web_triage.py`.
    #[test]
    fn a_reload_keeps_the_rows_in_their_order() {
        let js = super::SCRIPT;
        assert!(
            js.contains("function keepOrder(shown, fresh)"),
            "the listing has nothing that keeps the rows in place"
        );
        assert!(
            js.contains("state.messages = same ? keepOrder(state.messages, fresh) : fresh;"),
            "a reload takes the store's order over the one on screen"
        );
    }

    /// A filter narrows what is on screen. An empty search box is showing the
    /// inbox — the core's answer to the empty query — so appending `is:unread`
    /// to nothing searched the whole store instead, and a mailbox whose unread
    /// mail has all been deleted answered with the trash. The scope the page
    /// writes out is held against the server in `serving.rs`
    /// (`the_unread_filter_stays_in_the_inbox`).
    #[test]
    fn a_filter_pressed_on_an_empty_search_box_keeps_the_inbox() {
        let js = super::SCRIPT;
        assert!(
            js.contains(r#"const DEFAULT_SCOPE = ["in:inbox", "NOT", "is:snoozed"];"#),
            "the page has no scope to fall back on"
        );
        assert!(
            js.contains("if (!terms.length) terms.push(...DEFAULT_SCOPE);"),
            "a filter on an empty box is a search of the whole store"
        );
    }

    /// Mail that arrived while the window was shut is the mail it was opened
    /// for, so the page syncs on open and then on a timer rather than waiting
    /// to be asked — and says where the pass has got to while it runs, which
    /// a served mailbox can only learn by asking on another connection.
    #[test]
    fn the_page_syncs_by_itself_and_says_what_the_pass_is_doing() {
        for needle in [
            "syncNow({}, { auto: true })",
            "BACKGROUND_SYNC_MS",
            "visibilitychange",
            "/api/sync/progress",
        ] {
            assert!(
                super::SCRIPT.contains(needle),
                "mailbox.js is missing {needle}"
            );
        }
    }

    /// Adding a further account is an accounts thing, not a header thing: the
    /// header is for what someone does with their mail. The button lives in
    /// the dialog that lists the accounts, and the first-launch form it opens
    /// is the same one.
    #[test]
    fn a_further_account_is_added_from_the_accounts_dialog() {
        assert!(
            super::INDEX.contains(r#"id="account-add""#),
            "the accounts dialog has no add button"
        );
        assert!(
            !super::INDEX.contains(r#"id="add-account""#),
            "the header still carries the old add button"
        );
        // It opens the setup form, and offers the way back that the
        // first-launch form has no use for.
        assert!(super::SCRIPT.contains("beginAddAccount"));
        assert!(super::SCRIPT.contains(r#"el("setup-cancel").hidden = false"#));
    }

    /// `serve` and `gui` start whether or not an account exists (§9), and this
    /// is the only page either of them has — so the way to add one is carried
    /// here or nowhere. A browser tab and the desktop window are exactly the
    /// two places where there may be no terminal.
    #[test]
    fn the_page_carries_the_first_launch_setup() {
        assert!(
            super::INDEX.contains(r#"id="setup-form""#),
            "the page has no way to add an account"
        );
        for field in ["setup-address", "setup-password", "setup-imap-host"] {
            assert!(super::INDEX.contains(field), "the form has no {field}");
        }
        assert!(
            super::INDEX.contains("mailbox accounts add"),
            "the off-loopback fallback does not say what to type instead"
        );
        assert!(
            super::SCRIPT.contains("/api/accounts"),
            "the client never asks whether an account exists, so it cannot \
             tell an empty mailbox from an unconfigured one"
        );
        assert!(
            super::INDEX.contains(r#"id="setup-test""#),
            "the form has no way to try the settings before committing to them"
        );
        for route in ["/api/providers", "/api/discover", "/api/accounts/test"] {
            assert!(
                super::SCRIPT.contains(route),
                "the form never asks {route}, so it cannot fill itself in"
            );
        }
    }

    /// The form is offered or withheld here, once, rather than by the page
    /// trying a write to find out.
    #[test]
    fn the_page_is_told_whether_it_may_add_an_account() {
        let allowed = super::serve("/", Some("t"), true);
        let refused = super::serve("/", Some("t"), false);

        let text = |r: &crate::http::Response| String::from_utf8_lossy(&r.body).into_owned();
        assert!(text(&allowed).contains(r#"data-setup="1""#));
        assert!(
            text(&refused).contains(r#"data-setup="""#),
            "a server that would refuse the write still offered the form"
        );
    }
}
