//! Updating the desktop app from inside it.
//!
//! The Linux package is a Flatpak, and a Flatpak cannot replace its own files:
//! `/app` is read-only, and it should be. What it can do is ask the Flatpak
//! portal (`org.freedesktop.portal.Flatpak`) to watch the remote it was
//! installed from, to install what it finds there, and to start the new
//! version once it is on disk. That is the whole of "self update" here — the
//! same transaction `flatpak update` runs, started from the window, which is
//! why an update that asks for more sandbox permissions than the installed
//! version had is refused by the portal rather than granted by a button.
//!
//! [`Tracker`] is what the portal's reports mean, without a bus, so it can be
//! tested the way the rest of this crate is. [`portal`] is the D-Bus client
//! that feeds it. Outside a Flatpak the status is [`Status::Unsupported`] and
//! the page shows nothing: updating a `cargo install` or a distribution
//! package is that package manager's business, not this window's.

use serde::Serialize;

/// What the window says about updates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Status {
    /// Not running as a Flatpak, or the portal is not there to ask.
    Unsupported,
    /// Watching, and nothing newer has been seen.
    Current,
    /// The remote has a newer build than this machine has installed.
    Available,
    /// The portal is downloading and deploying it.
    Installing { percent: u32 },
    /// A newer build is installed and this process is still the old one.
    Ready,
    /// The last attempt failed. Installing again is allowed.
    Failed { message: String },
    /// This is a local build, and the published release can replace it.
    ///
    /// Not an update: the release may well be older than what is running,
    /// and the portal will not install it, since it only ever updates from
    /// the remote this build came from. `subject` is the release's commit
    /// subject ("tlmb 0.1.25 (a54d9db)"), when the repository said.
    Release { subject: Option<String> },
}

/// One `Progress` signal from the portal's update monitor.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Progress {
    pub op: u32,
    pub n_ops: u32,
    /// Of the current operation, 0–100. The portal holds it at 99 until done.
    pub progress: u32,
    pub status: u32,
    pub error_message: Option<String>,
}

// The portal's `status` values (flatpak-portal.c, `PROGRESS_STATUS_*`).
const PROGRESS_RUNNING: u32 = 0;
const PROGRESS_EMPTY: u32 = 1;
const PROGRESS_DONE: u32 = 2;
const PROGRESS_ERROR: u32 = 3;

/// The commits the portal last reported that a later signal needs.
///
/// `running` is the build this process was started from and `remote` the
/// build the remote offers; whether they differ is what an empty install
/// transaction means.
#[derive(Debug, Clone, Default)]
struct Commits {
    running: String,
    remote: String,
}

/// What the portal has said so far, and what that adds up to.
#[derive(Debug, Clone)]
pub struct Tracker {
    status: Status,
    commits: Option<Commits>,
    /// The last thing offered was the release, so "Try again" after a failed
    /// switch switches again rather than asking the portal.
    release: bool,
}

impl Tracker {
    pub fn unsupported() -> Tracker {
        Tracker {
            status: Status::Unsupported,
            commits: None,
            release: false,
        }
    }

    /// Watching, with nothing reported yet.
    pub fn watching() -> Tracker {
        Tracker {
            status: Status::Current,
            commits: None,
            release: false,
        }
    }

    pub fn status(&self) -> &Status {
        &self.status
    }

    /// An `UpdateAvailable` signal.
    ///
    /// The portal emits it whenever the installed or the remote commit moved
    /// since it last said — which includes a remote that went back to what is
    /// installed, or an install that caught up with it. So the signal's name
    /// is not the answer; the commits are.
    pub fn available(&mut self, running: &str, local: &str, remote: &str) {
        self.commits = Some(Commits {
            running: running.to_string(),
            remote: remote.to_string(),
        });
        // A check that lands mid-install says nothing the install will not.
        if matches!(self.status, Status::Installing { .. }) {
            return;
        }
        self.status = if remote != local {
            Status::Available
        } else if local != running {
            // Installed by someone else — `flatpak update`, a software centre —
            // while this window was open. Nothing to download; restart.
            Status::Ready
        } else {
            Status::Current
        };
    }

    /// The portal accepted an `Update` call.
    pub fn installing(&mut self) {
        self.status = Status::Installing { percent: 0 };
    }

    /// The call itself failed, before any progress was reported.
    pub fn failed(&mut self, message: impl Into<String>) {
        self.status = Status::Failed {
            message: message.into(),
        };
    }

    /// A `Progress` signal.
    pub fn progress(&mut self, p: &Progress) {
        self.status = match p.status {
            PROGRESS_RUNNING => {
                let percent = (p.op.min(p.n_ops) * 100 + p.progress.min(100))
                    .checked_div(p.n_ops)
                    .unwrap_or(0);
                Status::Installing {
                    percent: percent.min(99),
                }
            }
            PROGRESS_DONE => Status::Ready,
            // Nothing to install: the newest build is already on disk. Whether
            // that means "restart" depends on whether this process is it.
            PROGRESS_EMPTY => match &self.commits {
                Some(c) if c.running == c.remote => Status::Current,
                _ => Status::Ready,
            },
            PROGRESS_ERROR => Status::Failed {
                message: p
                    .error_message
                    .clone()
                    .filter(|m| !m.is_empty())
                    .unwrap_or_else(|| "the update failed".into()),
            },
            _ => return,
        };
    }
}

/// Whether this process is inside a Flatpak sandbox.
///
/// `/.flatpak-info` is the documented marker: every sandbox has it and nothing
/// else does.
pub fn in_flatpak() -> bool {
    cfg!(target_os = "linux") && std::path::Path::new("/.flatpak-info").exists()
}

impl Tracker {
    /// What a signed manifest said: a version newer than this one, or not.
    ///
    /// The manifest is the whole answer, unlike the portal's commits — the
    /// updater has already compared versions by the time it reports.
    pub fn found(&mut self, newer: bool) {
        if matches!(self.status, Status::Installing { .. } | Status::Ready) {
            return;
        }
        self.status = if newer {
            Status::Available
        } else {
            Status::Current
        };
    }

    /// How far the download has got, held below 100 for the same reason the
    /// portal holds at 99: written is not the same as finished.
    pub fn downloading(&mut self, percent: u32) {
        self.status = Status::Installing {
            percent: percent.min(99),
        };
    }

    /// The download finished and was written; this process is still the old
    /// one, so the only thing left is to restart into it.
    pub fn installed(&mut self) {
        self.status = Status::Ready;
    }

    /// A local build was checked against the published release.
    ///
    /// `None` when the release is the very build running, which is "current"
    /// like any other up-to-date build.
    pub fn release_offered(&mut self, subject: Option<Option<String>>) {
        if matches!(self.status, Status::Installing { .. } | Status::Ready) {
            return;
        }
        self.release = subject.is_some();
        self.status = match subject {
            Some(subject) => Status::Release { subject },
            None => Status::Current,
        };
    }

    /// Whether installing now means switching to the release, not updating.
    pub fn wants_release(&self) -> bool {
        self.release
            && matches!(self.status, Status::Release { .. } | Status::Failed { .. })
    }

    /// What the Flatpak repository's summary said its build is, against the
    /// build this process runs.
    ///
    /// Only an answer to "is there something to install": it does not
    /// overrule an install under way, or one already waiting for a restart.
    pub fn checked(&mut self, running: &str, remote: &str) {
        if matches!(self.status, Status::Installing { .. } | Status::Ready) {
            return;
        }
        self.release = false;
        self.status = if remote != running {
            Status::Available
        } else {
            Status::Current
        };
    }
}

/// Asking the Flatpak repository directly, for "Check for updates".
///
/// The portal's update monitor cannot be asked: it looks on its own timer and
/// only speaks when something moved since it last looked, so for the first
/// stretch after the window opens — and for good, when nothing is newer — it
/// says nothing at all. Without this, the about box's button had nothing to
/// go on but that silence, and called it "the newest version".
///
/// The repository's `summary` names the commit each ref points at, and
/// `/.flatpak-info` names the commit this process runs; different means
/// newer, since the repository only moves forward. This only reads. The
/// install still goes through the portal, which checks the signatures.
#[cfg(target_os = "linux")]
pub mod repo {
    use glib::{Variant, VariantTy};

    /// The repository the release build publishes to, compiled in by
    /// `packaging/flatpak/build.sh`. A local build has none the sandbox can
    /// read (it is a `file://` path on the host), so it gets no manual check.
    pub fn url() -> Option<&'static str> {
        https(option_env!("MAILBOX_FLATPAK_REPO"))
    }

    /// The repository releases are published to, compiled into every build
    /// `build.sh` makes — local ones too, which is how a local build knows
    /// what it would be switching to.
    pub fn release_url() -> Option<&'static str> {
        https(option_env!("MAILBOX_FLATPAK_RELEASE_REPO"))
    }

    fn https(url: Option<&'static str>) -> Option<&'static str> {
        url.map(|u| u.trim_end_matches('/'))
            .filter(|u| u.starts_with("https://"))
    }

    /// The build this process runs: its ref and its commit.
    #[derive(Debug, PartialEq, Eq)]
    pub struct Running {
        pub ref_: String,
        pub commit: String,
    }

    /// Reads `/.flatpak-info`.
    pub fn running() -> Option<Running> {
        parse_info(&std::fs::read_to_string("/.flatpak-info").ok()?)
    }

    fn parse_info(text: &str) -> Option<Running> {
        let info = glib::KeyFile::new();
        info.load_from_data(text, glib::KeyFileFlags::NONE).ok()?;
        let get = |group: &str, key: &str| info.string(group, key).ok().map(String::from);
        Some(Running {
            ref_: format!(
                "app/{}/{}/{}",
                get("Application", "name")?,
                get("Instance", "arch")?,
                get("Instance", "branch")?
            ),
            commit: get("Instance", "app-commit")?,
        })
    }

    /// The commit `ref_` points at in an OSTree summary file.
    ///
    /// The summary is `(a(s(taya{sv}))a{sv})`: a list of refs, each with the
    /// commit's size, its checksum and metadata, then the repository's own.
    pub fn summary_commit(summary: &[u8], ref_: &str) -> Option<String> {
        let ty = VariantTy::new("(a(s(taya{sv}))a{sv})").ok()?;
        let summary = Variant::from_data_with_type(summary, ty);
        if !summary.is_normal_form() {
            // Untrusted bytes off the network: read nothing from a summary
            // GVariant had to repair.
            return None;
        }
        let refs = summary.child_value(0);
        (0..refs.n_children()).find_map(|i| {
            let entry = refs.child_value(i);
            if entry.child_value(0).str()? != ref_ {
                return None;
            }
            let checksum = entry.child_value(1).child_value(1);
            let bytes = checksum.fixed_array::<u8>().ok()?;
            (bytes.len() == 32).then(|| bytes.iter().map(|b| format!("{b:02x}")).collect())
        })
    }

    /// The subject line of an OSTree commit object.
    ///
    /// A commit is `(a{sv}aya(say)sstayay)`: metadata, parent, related
    /// commits, then the subject.
    pub fn commit_subject(commit: &[u8]) -> Option<String> {
        let ty = VariantTy::new("(a{sv}aya(say)sstayay)").ok()?;
        let commit = Variant::from_data_with_type(commit, ty);
        if !commit.is_normal_form() {
            return None;
        }
        let subject = commit.child_value(3).str()?.trim().to_string();
        (!subject.is_empty()).then_some(subject)
    }

    /// One GET, as bytes. Blocking: run it off the main loop. A session of
    /// its own, made and used on this thread, which is how libsoup allows a
    /// sync request.
    fn get(url: &str) -> Result<glib::Bytes, String> {
        use soup::prelude::*;
        let session = soup::Session::new();
        session.set_timeout(20);
        session.set_user_agent(concat!("mailbox/", env!("CARGO_PKG_VERSION")));
        let message = soup::Message::new("GET", url).map_err(|e| e.to_string())?;
        let body = session
            .send_and_read(&message, gio::Cancellable::NONE)
            .map_err(|e| e.message().to_string())?;
        if message.status() != soup::Status::Ok {
            use glib::translate::IntoGlib;
            return Err(format!(
                "the update server answered {}",
                message.status().into_glib()
            ));
        }
        Ok(body)
    }

    /// Fetches the summary and says which commit the repository offers.
    pub fn fetch(url: &str, ref_: &str) -> Result<String, String> {
        let body = get(&format!("{url}/summary"))?;
        summary_commit(&body, ref_)
            .ok_or_else(|| "the update server does not list this app".to_string())
    }

    /// What the repository calls `commit` — "tlmb 0.1.25 (a54d9db)". Only
    /// ever a label, so any failure is simply no label.
    pub fn fetch_subject(url: &str, commit: &str) -> Option<String> {
        if commit.len() != 64 || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let body = get(&format!("{url}/objects/{}/{}.commit", &commit[..2], &commit[2..])).ok()?;
        commit_subject(&body)
    }

    /// The remote releases are installed from, as the `.flatpakref` names it.
    const RELEASE_REMOTE: &str = "tlmb";

    /// The commands that replace this installation with the published one.
    ///
    /// First the release repository as a remote, from its `.flatpakrepo`,
    /// which carries the signing key, so the release is verified as any
    /// install from it would be; `--if-not-exists` leaves one already added
    /// alone. Then the app from it, by remote name: `--reinstall` takes this
    /// build out and puts the release in, and the data under `~/.var/app`
    /// stays. Not from the `.flatpakref` — flatpak ignores `--reinstall` for
    /// those, and refuses with "is already installed".
    ///
    /// `ref_` is the running build's, `app/<id>/<arch>/<branch>`.
    pub fn switch_commands(release_url: &str, ref_: &str) -> Vec<Vec<String>> {
        let site = release_url.strip_suffix("/repo").unwrap_or(release_url);
        let mut parts = ref_.split('/').skip(1);
        let (id, branch) = (parts.next().unwrap_or(""), parts.nth(1).unwrap_or("stable"));
        let words = |w: &[&str]| w.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        vec![
            words(&[
                "flatpak", "remote-add", "--user", "--if-not-exists", RELEASE_REMOTE,
                &format!("{site}/tlmb.flatpakrepo"),
            ]),
            words(&[
                "flatpak", "install", "--user", "--reinstall", "--noninteractive",
                RELEASE_REMOTE, &format!("{id}//{branch}"),
            ]),
        ]
    }

    /// Runs [`switch_commands`] on the host, in order, stopping at a failure.
    ///
    /// The sandbox cannot install anything itself, and the portal only
    /// updates from the remote this build came from. Running `flatpak` on the
    /// host needs `--talk-name=org.freedesktop.Flatpak`, which only a local
    /// build is given (`build.sh --install`); without it this fails, and says
    /// what to run instead.
    pub fn switch_to_release(release_url: &str, ref_: &str) -> Result<(), String> {
        let commands = switch_commands(release_url, ref_);
        let by_hand = commands
            .iter()
            .map(|c| c.join(" "))
            .collect::<Vec<_>>()
            .join(" && ");
        for command in &commands {
            let output = std::process::Command::new("flatpak-spawn")
                .arg("--host")
                .args(command)
                .output()
                .map_err(|e| format!("could not run flatpak-spawn: {e}"))?;
            if !output.status.success() {
                let said = String::from_utf8_lossy(&output.stderr);
                let said = said.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
                return Err(format!(
                    "{}{}to switch by hand, run: {by_hand}",
                    said,
                    if said.is_empty() { "" } else { " — " },
                ));
            }
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use glib::ToVariant;

        fn summary(refs: &[(&str, [u8; 32])]) -> Vec<u8> {
            let empty = glib::VariantDict::new(None).end();
            let refs = refs.iter().map(|(name, checksum)| {
                Variant::tuple_from_iter([
                    name.to_variant(),
                    Variant::tuple_from_iter([
                        0u64.to_variant(),
                        Variant::array_from_fixed_array(checksum),
                        empty.clone(),
                    ]),
                ])
            });
            let refs =
                Variant::array_from_iter_with_type(VariantTy::new("(s(taya{sv}))").unwrap(), refs);
            Variant::tuple_from_iter([refs, empty.clone()])
                .data()
                .to_vec()
        }

        #[test]
        fn the_summary_names_the_commit_of_the_ref_asked_for() {
            let bytes = summary(&[
                ("appstream/x86_64", [1; 32]),
                ("app/com.example/x86_64/stable", [0xab; 32]),
            ]);
            assert_eq!(
                summary_commit(&bytes, "app/com.example/x86_64/stable").as_deref(),
                Some("ab".repeat(32).as_str())
            );
            assert_eq!(
                summary_commit(&bytes, "app/com.example/aarch64/stable"),
                None
            );
        }

        #[test]
        fn a_summary_that_is_not_one_says_nothing() {
            assert_eq!(
                summary_commit(b"<html>not found</html>", "app/x/x86_64/stable"),
                None
            );
            assert_eq!(summary_commit(b"", "app/x/x86_64/stable"), None);
        }

        #[test]
        fn a_commit_object_names_its_subject() {
            let empty = glib::VariantDict::new(None).end();
            let bytes = Variant::tuple_from_iter([
                empty,
                Variant::array_from_fixed_array(&[0u8; 0]),
                Variant::array_from_iter_with_type(VariantTy::new("(say)").unwrap(), std::iter::empty::<Variant>()),
                "tlmb 0.1.25 (a54d9db)".to_variant(),
                "".to_variant(),
                0u64.to_variant(),
                Variant::array_from_fixed_array(&[0u8; 32]),
                Variant::array_from_fixed_array(&[0u8; 32]),
            ])
            .data()
            .to_vec();
            assert_eq!(commit_subject(&bytes).as_deref(), Some("tlmb 0.1.25 (a54d9db)"));
            assert_eq!(commit_subject(b"not a commit"), None);
        }

        #[test]
        fn switching_reinstalls_from_the_release_remote_by_name() {
            let commands: Vec<String> = switch_commands(
                "https://example.org/repo",
                "app/com.example.App/x86_64/stable",
            )
            .iter()
            .map(|c| c.join(" "))
            .collect();
            assert_eq!(
                commands,
                [
                    "flatpak remote-add --user --if-not-exists tlmb https://example.org/tlmb.flatpakrepo",
                    "flatpak install --user --reinstall --noninteractive tlmb com.example.App//stable",
                ]
            );
        }

        #[test]
        fn the_running_build_comes_from_flatpak_info() {
            let info =
                "[Application]\nname=com.example\nruntime=runtime/org.gnome.Platform/x86_64/50\n\n\
                        [Instance]\napp-commit=4e66\nbranch=stable\narch=x86_64\n";
            assert_eq!(
                parse_info(info),
                Some(Running {
                    ref_: "app/com.example/x86_64/stable".into(),
                    commit: "4e66".into()
                })
            );
            assert_eq!(parse_info("[Application]\nname=com.example\n"), None);
        }
    }
}

/// Updating where there is no portal: macOS and Windows.
///
/// The app asks a manifest published beside the release whether there is a
/// newer version, and Tauri's updater checks the signature before it will
/// unpack anything — which is what makes downloading a replacement for
/// yourself over the network a reasonable thing to do at all.
///
/// Nothing here is automatic. The check runs when the window opens and when
/// the about box asks, and the download runs when someone presses the button;
/// §2's posture is that the program does not talk to anyone the user did not
/// ask it to talk to.
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub mod store {
    use super::Tracker;
    use std::sync::{Arc, Mutex};
    use tauri::AppHandle;
    use tauri_plugin_updater::UpdaterExt;

    /// Asks the manifest whether anything newer is published.
    pub async fn check(app: AppHandle, tracker: Arc<Mutex<Tracker>>, changed: impl Fn()) {
        let found = match app.updater() {
            Ok(updater) => updater.check().await,
            Err(e) => {
                set(&tracker, |t| t.failed(e.to_string()));
                changed();
                return;
            }
        };
        match found {
            Ok(update) => set(&tracker, |t| t.found(update.is_some())),
            // Being offline is not a failure worth colouring red: the answer
            // is simply not known yet, and the next check will ask again.
            Err(e) => set(&tracker, |t| t.failed(e.to_string())),
        }
        changed();
    }

    /// Downloads and writes the newer build, reporting progress as it goes.
    pub async fn install(app: AppHandle, tracker: Arc<Mutex<Tracker>>, changed: impl Fn() + Clone) {
        set(&tracker, |t| t.installing());
        changed();

        let update = match app.updater() {
            Ok(updater) => updater.check().await,
            Err(e) => return fail(&tracker, e.to_string(), changed),
        };
        let update = match update {
            Ok(Some(update)) => update,
            Ok(None) => {
                set(&tracker, |t| t.found(false));
                changed();
                return;
            }
            Err(e) => return fail(&tracker, e.to_string(), changed),
        };

        // The progress callback outlives this scope, so it gets its own
        // handles rather than borrowing the ones the rest of this uses.
        let seen = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let on_chunk = {
            let tracker = tracker.clone();
            let changed = changed.clone();
            move |chunk: usize, length: Option<u64>| {
                // The manifest carries the length; without one there is no
                // percentage to report and the bar stays where it is.
                let done = seen.fetch_add(chunk as u64, std::sync::atomic::Ordering::SeqCst)
                    + chunk as u64;
                if let Some(length) = length.filter(|l| *l > 0) {
                    set(&tracker, |t| t.downloading((done * 100 / length) as u32));
                    changed();
                }
            }
        };

        match update.download_and_install(on_chunk, || {}).await {
            Ok(()) => {
                set(&tracker, |t| t.installed());
                changed();
            }
            Err(e) => fail(&tracker, e.to_string(), changed),
        }
    }

    fn fail(tracker: &Arc<Mutex<Tracker>>, message: String, changed: impl Fn()) {
        set(tracker, |t| t.failed(message));
        changed();
    }

    fn set(tracker: &Arc<Mutex<Tracker>>, edit: impl FnOnce(&mut Tracker)) {
        edit(&mut tracker.lock().unwrap_or_else(|e| e.into_inner()));
    }
}

#[cfg(target_os = "linux")]
pub mod portal {
    //! The D-Bus side: `CreateUpdateMonitor`, its two signals, `Update`, and
    //! `Spawn` for the restart.
    //!
    //! Everything here runs on GLib's default main context, which on Linux is
    //! the GTK loop Tauri is already turning, so no thread is started for it.

    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use gio::{DBusCallFlags, DBusConnection, DBusSignalFlags};
    use glib::{ToVariant, Variant, VariantTy};

    use super::{Progress, Tracker};

    const BUS_NAME: &str = "org.freedesktop.portal.Flatpak";
    const PATH: &str = "/org/freedesktop/portal/Flatpak";
    const INTERFACE: &str = "org.freedesktop.portal.Flatpak";
    const MONITOR_INTERFACE: &str = "org.freedesktop.portal.Flatpak.UpdateMonitor";

    /// `FLATPAK_SPAWN_FLAGS_LATEST_VERSION`: run what is installed now, not
    /// the commit the caller was started from.
    const SPAWN_LATEST_VERSION: u32 = 1 << 1;

    /// A live update monitor.
    #[derive(Clone)]
    pub struct Portal {
        connection: DBusConnection,
        monitor: Arc<Mutex<Option<String>>>,
        tracker: Arc<Mutex<Tracker>>,
    }

    impl Portal {
        /// Asks the portal for an update monitor and starts listening to it.
        ///
        /// `changed` is called on the main loop whenever the status moves.
        /// Returns `None` when there is no session bus; a portal that turns
        /// out to be missing is reported through the tracker instead, since
        /// that answer only arrives asynchronously.
        pub fn start(
            tracker: Arc<Mutex<Tracker>>,
            changed: impl Fn() + Clone + 'static,
        ) -> Option<Portal> {
            let connection =
                gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE).ok()?;
            let portal = Portal {
                connection,
                monitor: Arc::new(Mutex::new(None)),
                tracker,
            };

            // Subscribed before the monitor exists and filtered on the path
            // in the handler: the path is only known once the call returns,
            // and the portal does not check for thirty minutes anyway.
            let this = portal.clone();
            let notify = changed.clone();
            portal.connection.signal_subscribe(
                None,
                Some(MONITOR_INTERFACE),
                Some("UpdateAvailable"),
                None,
                None,
                DBusSignalFlags::NONE,
                move |_, _, path, _, _, params| {
                    if !this.is_ours(path) {
                        return;
                    }
                    let info = vardict(params);
                    let get = |key: &str| info.get(key).cloned().unwrap_or_default();
                    this.lock().available(
                        &get("running-commit"),
                        &get("local-commit"),
                        &get("remote-commit"),
                    );
                    notify();
                },
            );

            let this = portal.clone();
            let notify = changed.clone();
            portal.connection.signal_subscribe(
                None,
                Some(MONITOR_INTERFACE),
                Some("Progress"),
                None,
                None,
                DBusSignalFlags::NONE,
                move |_, _, path, _, _, params| {
                    if !this.is_ours(path) {
                        return;
                    }
                    this.lock().progress(&progress(params));
                    notify();
                },
            );

            let this = portal.clone();
            portal.connection.call(
                Some(BUS_NAME),
                PATH,
                INTERFACE,
                "CreateUpdateMonitor",
                Some(&Variant::tuple_from_iter([empty_vardict()])),
                Some(VariantTy::new("(o)").expect("a valid type string")),
                DBusCallFlags::NONE,
                -1,
                gio::Cancellable::NONE,
                move |result| match result {
                    Ok(reply) => {
                        let path = reply.child_value(0).str().map(str::to_string);
                        *this.monitor.lock().unwrap_or_else(|e| e.into_inner()) = path;
                    }
                    Err(_) => {
                        // No portal, or one too old for update monitors. The
                        // page hides the control rather than offer a button
                        // that cannot work.
                        *this.lock() = Tracker::unsupported();
                        changed();
                    }
                },
            );

            Some(portal)
        }

        fn lock(&self) -> std::sync::MutexGuard<'_, Tracker> {
            self.tracker.lock().unwrap_or_else(|e| e.into_inner())
        }

        fn is_ours(&self, path: &str) -> bool {
            self.monitor
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_deref()
                == Some(path)
        }

        /// Asks the portal to install the update. Progress arrives as signals.
        pub fn install(&self, changed: impl Fn() + 'static) {
            let Some(monitor) = self
                .monitor
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
            else {
                self.lock().failed("the update monitor is not ready yet");
                changed();
                return;
            };
            self.lock().installing();
            changed();

            let this = self.clone();
            self.connection.call(
                Some(BUS_NAME),
                &monitor,
                MONITOR_INTERFACE,
                "Update",
                // No parent window handle: the portal only uses it to parent
                // a polkit dialog, which a per-user installation never shows.
                Some(&Variant::tuple_from_iter([
                    "".to_variant(),
                    empty_vardict(),
                ])),
                None,
                DBusCallFlags::NONE,
                -1,
                gio::Cancellable::NONE,
                move |result| {
                    if let Err(e) = result {
                        this.lock().failed(dbus_message(&e));
                        changed();
                    }
                },
            );
        }

        /// Starts the newest installed build of this app with `argv`.
        ///
        /// Blocking, and short: the portal replies once `flatpak run` has been
        /// forked, which is the moment it is safe for the caller to exit.
        pub fn spawn_latest(&self, argv: &[&str]) -> Result<(), String> {
            let cwd = std::env::current_dir()
                .map(|d| d.into_os_string().into_encoded_bytes())
                .unwrap_or_else(|_| b"/".to_vec());
            let params = spawn_params(&cwd, argv);
            self.connection
                .call_sync(
                    Some(BUS_NAME),
                    PATH,
                    INTERFACE,
                    "Spawn",
                    Some(&params),
                    Some(VariantTy::new("(u)").expect("a valid type string")),
                    DBusCallFlags::NONE,
                    10_000,
                    gio::Cancellable::NONE,
                )
                .map(|_| ())
                .map_err(|e| dbus_message(&e))
        }
    }

    /// `Spawn(ay cwd, aay argv, a{uh} fds, a{ss} envs, u flags, a{sv} options)`.
    fn spawn_params(cwd: &[u8], argv: &[&str]) -> Variant {
        // Not `array_from_iter_with_type(VariantTy::BYTE_STRING, …)`: glib-sys
        // 0.18 spells an array of byte strings "ayy", and the call quietly
        // builds an `ay` that the portal rejects. The test below holds this.
        let argv: Vec<Vec<u8>> = argv
            .iter()
            .map(|a| a.bytes().chain([0]).collect())
            .collect();
        let argv = argv.to_variant();
        let fds = Variant::array_from_iter_with_type(
            VariantTy::new("{uh}").expect("a valid type string"),
            std::iter::empty::<Variant>(),
        );
        let envs: HashMap<String, String> = HashMap::new();
        Variant::tuple_from_iter([
            byte_string(cwd),
            argv,
            fds,
            envs.to_variant(),
            SPAWN_LATEST_VERSION.to_variant(),
            empty_vardict(),
        ])
    }

    /// A NUL-terminated `ay`, which is how D-Bus carries paths and argv.
    fn byte_string(bytes: &[u8]) -> Variant {
        let mut owned = bytes.to_vec();
        owned.push(0);
        Variant::array_from_fixed_array(&owned)
    }

    fn empty_vardict() -> Variant {
        glib::VariantDict::new(None).end()
    }

    /// The string values of an `(a{sv})` signal body.
    fn vardict(params: &Variant) -> HashMap<String, String> {
        let dict = glib::VariantDict::new(Some(&params.child_value(0)));
        let mut out = HashMap::new();
        for key in ["running-commit", "local-commit", "remote-commit"] {
            if let Some(value) = dict
                .lookup_value(key, Some(VariantTy::STRING))
                .and_then(|v| v.get::<String>())
            {
                out.insert(key.to_string(), value);
            }
        }
        out
    }

    fn progress(params: &Variant) -> Progress {
        let dict = glib::VariantDict::new(Some(&params.child_value(0)));
        let uint = |key: &str| {
            dict.lookup_value(key, Some(VariantTy::UINT32))
                .and_then(|v| v.get::<u32>())
                .unwrap_or(0)
        };
        Progress {
            op: uint("op"),
            n_ops: uint("n_ops"),
            progress: uint("progress"),
            status: uint("status"),
            error_message: dict
                .lookup_value("error_message", Some(VariantTy::STRING))
                .and_then(|v| v.get::<String>()),
        }
    }

    /// A D-Bus error without GDBus's `GDBus.Error:org.foo.Bar:` prefix, which
    /// is for logs rather than for a status line.
    fn dbus_message(error: &glib::Error) -> String {
        strip_remote_error(error.message()).to_string()
    }

    fn strip_remote_error(message: &str) -> &str {
        message
            .strip_prefix("GDBus.Error:")
            .and_then(|rest| rest.split_once(": "))
            .map_or(message, |(_, text)| text)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_progress_signal_body_reads_back() {
            let dict = glib::VariantDict::new(None);
            dict.insert_value("op", &1u32.to_variant());
            dict.insert_value("n_ops", &2u32.to_variant());
            dict.insert_value("progress", &40u32.to_variant());
            dict.insert_value("status", &0u32.to_variant());
            let body = Variant::tuple_from_iter([dict.end()]);
            let p = progress(&body);
            assert_eq!((p.op, p.n_ops, p.progress, p.status), (1, 2, 40, 0));
            assert_eq!(p.error_message, None);
        }

        #[test]
        fn an_update_available_body_reads_back() {
            let dict = glib::VariantDict::new(None);
            dict.insert_value("running-commit", &"aaa".to_variant());
            dict.insert_value("local-commit", &"aaa".to_variant());
            dict.insert_value("remote-commit", &"bbb".to_variant());
            let info = vardict(&Variant::tuple_from_iter([dict.end()]));
            assert_eq!(info["remote-commit"], "bbb");
            assert_eq!(info["running-commit"], "aaa");
        }

        #[test]
        fn a_remote_error_is_said_without_its_dbus_name() {
            assert_eq!(
                strip_remote_error(
                    "GDBus.Error:org.freedesktop.DBus.Error.NotSupported: requires new permissions"
                ),
                "requires new permissions"
            );
            assert_eq!(strip_remote_error("timed out"), "timed out");
        }

        #[test]
        fn spawn_is_called_with_the_portals_signature() {
            let params = spawn_params(b"/", &[""]);
            assert_eq!(params.type_().as_str(), "(ayaaya{uh}a{ss}ua{sv})");
        }

        #[test]
        fn argv_goes_over_the_bus_nul_terminated() {
            let v = byte_string(b"mailbox");
            assert_eq!(v.type_().as_str(), "ay");
            assert_eq!(v.fixed_array::<u8>().unwrap(), b"mailbox\0");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_report_that_everything_matches_is_not_an_update() {
        let mut t = Tracker::watching();
        t.available("aaa", "aaa", "aaa");
        assert_eq!(t.status(), &Status::Current);
    }

    #[test]
    fn a_newer_remote_is_available() {
        let mut t = Tracker::watching();
        t.available("aaa", "aaa", "bbb");
        assert_eq!(t.status(), &Status::Available);
    }

    #[test]
    fn an_update_installed_elsewhere_only_wants_a_restart() {
        let mut t = Tracker::watching();
        t.available("aaa", "bbb", "bbb");
        assert_eq!(t.status(), &Status::Ready);
    }

    #[test]
    fn a_newer_remote_beats_a_pending_restart() {
        let mut t = Tracker::watching();
        t.available("aaa", "bbb", "ccc");
        assert_eq!(t.status(), &Status::Available);
    }

    #[test]
    fn progress_counts_across_operations_and_stops_short_of_done() {
        let mut t = Tracker::watching();
        t.installing();
        let running = |op, n_ops, progress| Progress {
            op,
            n_ops,
            progress,
            status: PROGRESS_RUNNING,
            error_message: None,
        };
        t.progress(&running(0, 2, 50));
        assert_eq!(t.status(), &Status::Installing { percent: 25 });
        t.progress(&running(1, 2, 99));
        assert_eq!(t.status(), &Status::Installing { percent: 99 });
        t.progress(&Progress {
            status: PROGRESS_DONE,
            ..Default::default()
        });
        assert_eq!(t.status(), &Status::Ready);
    }

    #[test]
    fn a_check_mid_install_does_not_interrupt_it() {
        let mut t = Tracker::watching();
        t.available("aaa", "aaa", "bbb");
        t.installing();
        t.available("aaa", "aaa", "bbb");
        assert_eq!(t.status(), &Status::Installing { percent: 0 });
    }

    #[test]
    fn an_empty_transaction_means_the_new_build_is_already_here() {
        let mut t = Tracker::watching();
        t.available("aaa", "aaa", "bbb");
        t.installing();
        t.progress(&Progress {
            status: PROGRESS_EMPTY,
            ..Default::default()
        });
        assert_eq!(t.status(), &Status::Ready);

        let mut t = Tracker::watching();
        t.available("bbb", "bbb", "bbb");
        t.installing();
        t.progress(&Progress {
            status: PROGRESS_EMPTY,
            ..Default::default()
        });
        assert_eq!(t.status(), &Status::Current, "this process is the newest");
    }

    #[test]
    fn a_failure_says_why_and_can_be_retried() {
        let mut t = Tracker::watching();
        t.installing();
        t.progress(&Progress {
            status: PROGRESS_ERROR,
            error_message: Some(
                "Self update not supported, new version requires new permissions".into(),
            ),
            ..Default::default()
        });
        assert_eq!(
            t.status(),
            &Status::Failed {
                message: "Self update not supported, new version requires new permissions".into()
            }
        );
        t.installing();
        assert_eq!(t.status(), &Status::Installing { percent: 0 });
    }

    #[test]
    fn a_checked_repository_says_whether_there_is_anything_to_install() {
        let mut t = Tracker::watching();
        t.checked("aaa", "bbb");
        assert_eq!(t.status(), &Status::Available);
        t.checked("bbb", "bbb");
        assert_eq!(t.status(), &Status::Current);

        let mut t = Tracker::watching();
        t.installing();
        t.checked("aaa", "aaa");
        assert_eq!(t.status(), &Status::Installing { percent: 0 });
        t.installed();
        t.checked("aaa", "bbb");
        assert_eq!(
            t.status(),
            &Status::Ready,
            "already installed: restart, not install again"
        );
    }

    #[test]
    fn a_local_build_is_offered_the_release_until_something_else_is_found() {
        let mut t = Tracker::watching();
        t.release_offered(Some(Some("tlmb 0.1.25".into())));
        assert_eq!(t.status(), &Status::Release { subject: Some("tlmb 0.1.25".into()) });
        assert!(t.wants_release());
        t.failed("no host access");
        assert!(t.wants_release(), "trying again should switch again");
        t.installing();
        t.release_offered(Some(None));
        assert_eq!(t.status(), &Status::Installing { percent: 0 }, "a check does not interrupt");
        t.installed();
        assert!(!t.wants_release());

        let mut t = Tracker::watching();
        t.release_offered(None);
        assert_eq!(t.status(), &Status::Current, "running the release is current");
        assert!(!t.wants_release());
    }

    #[test]
    fn the_page_gets_a_tagged_shape() {
        let json = serde_json::to_string(&Status::Release { subject: None }).unwrap();
        assert_eq!(json, r#"{"state":"release","subject":null}"#);
        let json = serde_json::to_string(&Status::Installing { percent: 40 }).unwrap();
        assert_eq!(json, r#"{"state":"installing","percent":40}"#);
        let json = serde_json::to_string(&Status::Unsupported).unwrap();
        assert_eq!(json, r#"{"state":"unsupported"}"#);
    }
}
