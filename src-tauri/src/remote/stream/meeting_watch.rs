//! Auto-start of the meeting watch: when a meeting starts on this computer, the linked phone
//! is asked to start watching it (`meeting_invite`), so nobody has to tap "Watch the
//! meeting". The phone answers with an ordinary `mode: "meeting"` request, which the
//! auto-approve setting accepts — the same session as a tapped one, started by itself.
//!
//! # What counts as a meeting
//!
//! A cheap heuristic, polled every [`POLL`]: **a meeting app is recording from a
//! microphone**. PulseAudio / PipeWire list every recording stream with the program behind it
//! (`pactl list source-outputs`); one that belongs to Zoom, Teams, Webex, Slack or a browser
//! means a call is on. CamLooper's own meeting browser reporting `joined` counts as well,
//! which bridges the few seconds until its microphone stream shows up.
//!
//! It is a heuristic and errs in both directions:
//! * a browser tab that uses the microphone for something else (dictation, a voice
//!   recorder) looks like a meeting, and the phone starts hearing this computer;
//! * a call in a program not on the list, or one joined without a microphone at all, is not
//!   seen. "Watch the meeting" on the phone still works by hand.
//!
//! So it only ever acts for a phone that is linked **and** approved automatically, the
//! banner with "Stop sharing" is up for as long as anything is sent, and a watch that a
//! person stopped is not started again for the same meeting.
//!
//! # What it does
//!
//! [`MeetingWatch`] is the pure part: it is told what was seen and answers with what to do.
//! * A meeting starts (seen on [`START_HITS`] polls in a row) → invite, if the phone is
//!   online. The phone coming online later, while the meeting still runs → invite then.
//! * The meeting ends (not seen for [`END_MISSES`] polls) → stop the watch, if it was one
//!   this module started. A watch the phone's user started by hand is left alone.
//! * At most [`MAX_INVITES`] invites per meeting, and none after a watch of this meeting
//!   was stopped by a person on either side: no loops, no nagging. A watch that broke (the
//!   phone lost its network) is offered again when the phone is back online.
use std::time::{Duration, Instant};

use super::machine::{Phase, StreamStatus};
use super::signal::StreamMode;

pub const POLL: Duration = Duration::from_secs(3);
/// A meeting is on once it was seen this many polls in a row (a microphone test, a
/// permission prompt's preview, are shorter).
pub const START_HITS: u32 = 2;
/// …and over once it was not seen this many polls in a row (15 s: a rejoin, a device
/// switch, are shorter).
pub const END_MISSES: u32 = 5;
pub const MAX_INVITES: u32 = 4;
/// A meeting session that comes up this soon after an invite was started by it.
const INVITE_ANSWER_WINDOW: Duration = Duration::from_secs(30);
/// An invite that was not answered is not repeated sooner than this.
const INVITE_SPACING: Duration = Duration::from_secs(20);

/// Programs whose microphone stream means "in a call": matched against the stream's
/// `application.process.binary` and `application.name`, lowercased, as substrings.
const MEETING_APPS: &[&str] = &[
    "zoom", "teams", "webex", "slack", "skype", "chrome", "chromium", "brave", "msedge", "microsoft-edge", "vivaldi", "opera", "firefox",
];

/// One recording stream as `pactl list source-outputs` prints it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Recording {
    pub binary: String,
    pub app_name: String,
}

impl Recording {
    pub fn is_meeting_app(&self) -> bool {
        let (binary, name) = (self.binary.to_lowercase(), self.app_name.to_lowercase());
        // This program's own capture of what the computer plays (a meeting session's
        // ffmpeg) is never a meeting, whatever it is named.
        if binary.contains("ffmpeg") || binary.contains("camlooper") {
            return false;
        }
        MEETING_APPS.iter().any(|app| binary.contains(app) || name.contains(app))
    }
}

/// The recording streams in the output of `LC_ALL=C pactl list source-outputs`. Only the
/// property lines are read (`key = "value"`); they are not translated and look the same
/// under PulseAudio and pipewire-pulse.
pub fn parse_source_outputs(output: &str) -> Vec<Recording> {
    let mut all = Vec::new();
    let mut current: Option<Recording> = None;
    for line in output.lines() {
        // A block starts at an unindented line ("Source Output #42").
        if !line.is_empty() && !line.starts_with(char::is_whitespace) {
            all.extend(current.take());
            current = line.contains('#').then(Recording::default);
            continue;
        }
        let Some(recording) = current.as_mut() else { continue };
        let Some((key, value)) = line.trim().split_once(" = ") else { continue };
        let value = value.trim().trim_matches('"').to_string();
        match key.trim() {
            "application.process.binary" => recording.binary = value,
            "application.name" => recording.app_name = value,
            _ => {}
        }
    }
    all.extend(current);
    all
}

/// Whether any of `recordings` is a meeting app's.
pub fn meeting_app_recording(recordings: &[Recording]) -> bool {
    recordings.iter().any(Recording::is_meeting_app)
}

/// What [`MeetingWatch::poll`] asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Do {
    /// Send the phone a `meeting_invite`.
    Invite,
    /// The meeting is over: stop the watch this module started.
    StopWatch,
}

/// One poll's observations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seen {
    /// A meeting app records from a microphone right now (or the meeting browser just joined).
    pub in_call: bool,
    /// A phone is linked, the relay socket is up and requests are approved automatically.
    pub eligible: bool,
    /// The relay says the phone is connected.
    pub phone_online: bool,
}

#[derive(Debug, Default)]
pub struct MeetingWatch {
    hits: u32,
    misses: u32,
    /// A meeting is on (debounced).
    active: bool,
    invites: u32,
    last_invite: Option<Instant>,
    /// The phone was online at the last poll.
    phone_was_online: bool,
    /// An invite is owed: the meeting started, or the phone came online during it.
    owed: bool,
    /// A meeting session is up.
    watching: bool,
    /// …and it is one an invite of ours started.
    by_invite: bool,
    /// A watch of this meeting already ended: no more invites until the next meeting.
    done: bool,
    /// The stop in progress is ours (the meeting ended), not a person's.
    stopping: bool,
}

impl MeetingWatch {
    pub fn new() -> Self {
        Self::default()
    }

    /// A meeting is on, as far as the heuristic can tell.
    pub fn active(&self) -> bool {
        self.active
    }

    /// The stream status changed.
    pub fn on_status(&mut self, status: &StreamStatus, now: Instant) {
        let up = status.mode == StreamMode::Meeting && matches!(status.state, Phase::Connecting | Phase::Live | Phase::Stopping);
        if up && !self.watching {
            self.watching = true;
            self.by_invite = self.last_invite.is_some_and(|t| now.saturating_duration_since(t) < INVITE_ANSWER_WINDOW);
            self.owed = false;
        } else if !up && self.watching {
            self.watching = false;
            self.by_invite = false;
            // Stopped by a person, on the phone or here: this meeting's watch is not started
            // again by itself. One that broke (the phone dropped off the network) may be,
            // when the phone comes back online — within the meeting's invites. (Our own
            // stop at the end of the meeting is not an answer to anything.)
            if !std::mem::take(&mut self.stopping) && self.active && status.state != Phase::Error {
                self.done = true;
            }
        }
    }

    /// One poll.
    pub fn poll(&mut self, seen: Seen, now: Instant) -> Option<Do> {
        if seen.in_call {
            self.hits += 1;
            self.misses = 0;
        } else {
            self.misses += 1;
            self.hits = 0;
        }
        let came_online = seen.phone_online && !self.phone_was_online;
        self.phone_was_online = seen.phone_online;

        if !self.active && self.hits >= START_HITS {
            self.active = true;
            self.invites = 0;
            self.done = false;
            self.owed = true;
        } else if self.active && self.misses >= END_MISSES {
            self.active = false;
            self.owed = false;
            self.done = false;
            if self.watching && self.by_invite && !self.stopping {
                self.stopping = true;
                return Some(Do::StopWatch);
            }
            return None;
        }
        if !self.active {
            return None;
        }
        if came_online {
            self.owed = true;
        }
        let spaced = self.last_invite.is_none_or(|t| now.saturating_duration_since(t) >= INVITE_SPACING);
        if self.owed && !self.done && !self.watching && seen.eligible && seen.phone_online && self.invites < MAX_INVITES && spaced {
            self.owed = false;
            self.invites += 1;
            self.last_invite = Some(now);
            return Some(Do::Invite);
        }
        None
    }

    /// The invite could not be sent (a request is pending, a session is up or shutting
    /// down): it is owed again and does not count.
    pub fn invite_not_sent(&mut self) {
        self.owed = true;
        self.invites = self.invites.saturating_sub(1);
        self.last_invite = None;
    }
}

/// The recording streams of this session, or `None` when they cannot be listed (`pactl`
/// missing, no sound server).
#[cfg(target_os = "linux")]
pub async fn list_recordings() -> Option<Vec<Recording>> {
    use std::process::Stdio;
    let run = tokio::process::Command::new("pactl")
        .args(["list", "source-outputs"])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(Duration::from_secs(2), run).await.ok()?.ok()?;
    out.status.success().then(|| parse_source_outputs(&String::from_utf8_lossy(&out.stdout)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `pactl list source-outputs` under pipewire-pulse: Chrome in a Meet call, and the
    /// volume meter of the sound settings.
    const PACTL: &str = r#"Source Output #118
	Driver: PipeWire
	Owner Module: n/a
	Client: 117
	Source: 61
	Sample Specification: float32le 1ch 48000Hz
	Channel Map: mono
	Format: pcm, format.sample_format = "\"float32le\""  format.rate = "48000"  format.channels = "1"
	Corked: no
	Mute: no
	Volume: mono: 65536 / 100% / 0.00 dB
	Properties:
		application.icon_name = "google-chrome"
		application.name = "Google Chrome input"
		application.process.binary = "chrome"
		application.process.id = "81234"
		media.name = "RecordStream"
		node.name = "Google Chrome input"

Source Output #131
	Driver: PipeWire
	Source: 61
	Corked: no
	Properties:
		application.id = "org.gnome.Settings"
		application.name = "Sound Settings"
		application.process.binary = "gnome-control-center"
		media.name = "Peak detect"
"#;

    fn rec(binary: &str, name: &str) -> Recording {
        Recording { binary: binary.into(), app_name: name.into() }
    }

    #[test]
    fn recording_streams_are_read_from_pactl() {
        let all = parse_source_outputs(PACTL);
        assert_eq!(all, vec![rec("chrome", "Google Chrome input"), rec("gnome-control-center", "Sound Settings")]);
        assert!(meeting_app_recording(&all));
        assert!(!meeting_app_recording(&all[1..]), "a volume meter is not a call");
        assert_eq!(parse_source_outputs(""), vec![]);
        assert_eq!(parse_source_outputs("Connection failure: Connection refused\npa_context_connect() failed\n"), vec![]);
    }

    #[test]
    fn meeting_apps_are_recognised_and_our_own_capture_never_is() {
        for (binary, name) in [
            ("zoom", "ZOOM VoiceEngine"),
            ("chrome", "Google Chrome input"),
            ("chromium", "Chromium input"),
            ("firefox", "Firefox"),
            ("teams-for-linux", "teams-for-linux"),
            ("msedge", "Microsoft Edge input"),
            ("brave", "Brave input"),
            ("", "Chromium input"),
            ("slack", "Slack"),
        ] {
            assert!(rec(binary, name).is_meeting_app(), "{binary} / {name}");
        }
        for (binary, name) in [
            ("ffmpeg", "Lavf61.7.100"),
            // A meeting session's own capture, even if it were ever named after a browser.
            ("ffmpeg", "chrome"),
            ("camlooper", "CamLooper"),
            ("obs", "OBS"),
            ("gnome-control-center", "Sound Settings"),
            ("arecord", "ALSA plug-in [arecord]"),
            ("", ""),
        ] {
            assert!(!rec(binary, name).is_meeting_app(), "{binary} / {name}");
        }
    }

    const CALL: Seen = Seen { in_call: true, eligible: true, phone_online: true };
    const QUIET: Seen = Seen { in_call: false, eligible: true, phone_online: true };

    fn meeting_status(state: Phase) -> StreamStatus {
        StreamStatus { state, mode: StreamMode::Meeting, ..StreamStatus::default() }
    }

    /// Poll `seen` every [`POLL`], `n` times; what was asked for.
    fn polls(w: &mut MeetingWatch, t: &mut Instant, seen: Seen, n: u32) -> Vec<Do> {
        (0..n)
            .filter_map(|_| {
                *t += POLL;
                w.poll(seen, *t)
            })
            .collect()
    }

    #[test]
    fn a_meeting_that_starts_invites_the_phone_once_and_its_end_stops_the_watch() {
        let (mut w, mut t) = (MeetingWatch::new(), Instant::now());
        assert_eq!(polls(&mut w, &mut t, QUIET, 3), vec![]);
        // Seen once is not a meeting yet (a microphone test); seen twice is.
        assert_eq!(w.poll(CALL, t), None);
        assert!(!w.active());
        assert_eq!(polls(&mut w, &mut t, CALL, 1), vec![Do::Invite]);
        assert!(w.active());
        // The phone answers: the watch is up, and nothing more is asked for.
        w.on_status(&meeting_status(Phase::Connecting), t);
        w.on_status(&meeting_status(Phase::Live), t);
        assert_eq!(polls(&mut w, &mut t, CALL, 40), vec![]);
        // A short gap (a rejoin) is not the end.
        assert_eq!(polls(&mut w, &mut t, QUIET, END_MISSES - 1), vec![]);
        assert_eq!(polls(&mut w, &mut t, CALL, 3), vec![]);
        // The call ends: the watch we started is stopped, once.
        assert_eq!(polls(&mut w, &mut t, QUIET, END_MISSES + 3), vec![Do::StopWatch]);
        w.on_status(&meeting_status(Phase::Stopping), t);
        w.on_status(&StreamStatus::default(), t);
        // The next meeting is a new one: invited again.
        assert_eq!(polls(&mut w, &mut t, CALL, 3), vec![Do::Invite]);
    }

    #[test]
    fn a_watch_that_a_person_stopped_is_not_started_again_for_the_same_meeting() {
        let (mut w, mut t) = (MeetingWatch::new(), Instant::now());
        assert_eq!(polls(&mut w, &mut t, CALL, 2), vec![Do::Invite]);
        w.on_status(&meeting_status(Phase::Live), t);
        // Stop sharing, here or on the phone: idle again, the meeting still on.
        w.on_status(&StreamStatus::default(), t);
        assert_eq!(polls(&mut w, &mut t, CALL, 30), vec![]);
        // Not even when the phone reconnects.
        assert_eq!(polls(&mut w, &mut t, Seen { phone_online: false, ..CALL }, 2), vec![]);
        assert_eq!(polls(&mut w, &mut t, CALL, 10), vec![]);
        // The meeting ends with no watch up: nothing to stop. The next one invites again.
        assert_eq!(polls(&mut w, &mut t, QUIET, END_MISSES + 1), vec![]);
        assert_eq!(polls(&mut w, &mut t, CALL, 2), vec![Do::Invite]);
    }

    #[test]
    fn a_watch_that_broke_is_offered_again_when_the_phone_is_back() {
        let (mut w, mut t) = (MeetingWatch::new(), Instant::now());
        assert_eq!(polls(&mut w, &mut t, CALL, 2), vec![Do::Invite]);
        w.on_status(&meeting_status(Phase::Live), t);
        // The phone drops off the network: the session ends as an error, not a stop.
        w.on_status(&meeting_status(Phase::Error), t);
        assert_eq!(polls(&mut w, &mut t, Seen { phone_online: false, ..CALL }, 10), vec![], "nobody to invite while it is away");
        assert_eq!(polls(&mut w, &mut t, CALL, 1), vec![Do::Invite], "back online: offered again");
    }

    #[test]
    fn the_phone_coming_online_during_the_meeting_is_invited_then() {
        let (mut w, mut t) = (MeetingWatch::new(), Instant::now());
        let offline = Seen { phone_online: false, ..CALL };
        // The meeting starts with the phone's app closed: nobody to invite.
        assert_eq!(polls(&mut w, &mut t, offline, 20), vec![]);
        // The app is opened: invited on that poll.
        assert_eq!(polls(&mut w, &mut t, CALL, 1), vec![Do::Invite]);
        // No answer (an older phone page ignores the invite): not repeated…
        assert_eq!(polls(&mut w, &mut t, CALL, 20), vec![]);
        // …until the phone reconnects, and then only so many times per meeting.
        let mut sent = 1;
        for _ in 0..10 {
            polls(&mut w, &mut t, offline, 8);
            sent += polls(&mut w, &mut t, CALL, 8).len() as u32;
        }
        assert_eq!(sent, MAX_INVITES);
    }

    #[test]
    fn nothing_is_asked_for_without_auto_approve_or_a_linked_phone() {
        let (mut w, mut t) = (MeetingWatch::new(), Instant::now());
        let not_eligible = Seen { eligible: false, ..CALL };
        assert_eq!(polls(&mut w, &mut t, not_eligible, 20), vec![]);
        assert!(w.active(), "the meeting is seen all the same");
        // Auto-approve is switched on mid-meeting: the invite that was owed goes out.
        assert_eq!(polls(&mut w, &mut t, CALL, 1), vec![Do::Invite]);
    }

    #[test]
    fn a_watch_the_user_started_by_hand_is_left_alone_when_the_meeting_ends() {
        let (mut w, mut t) = (MeetingWatch::new(), Instant::now());
        // Tapped on the phone before any meeting was seen: not ours.
        w.on_status(&meeting_status(Phase::Live), t);
        assert_eq!(polls(&mut w, &mut t, CALL, 5), vec![], "already watching: no invite");
        assert_eq!(polls(&mut w, &mut t, QUIET, END_MISSES + 2), vec![], "and not ours to stop");
        // A camera session is not a watch either.
        let (mut w, mut t) = (MeetingWatch::new(), Instant::now());
        assert_eq!(polls(&mut w, &mut t, CALL, 2), vec![Do::Invite]);
        w.on_status(&StreamStatus { state: Phase::Live, mode: StreamMode::Live, ..StreamStatus::default() }, t);
        assert_eq!(polls(&mut w, &mut t, QUIET, END_MISSES + 2), vec![]);
    }

    #[test]
    fn an_invite_that_could_not_be_sent_is_owed_again() {
        let (mut w, mut t) = (MeetingWatch::new(), Instant::now());
        assert_eq!(polls(&mut w, &mut t, CALL, 2), vec![Do::Invite]);
        // The phone's camera was live just then: the manager sent nothing.
        w.invite_not_sent();
        assert_eq!(polls(&mut w, &mut t, CALL, 1), vec![Do::Invite], "tried again on the next poll");
        // And it does not use up the meeting's invites.
        for _ in 0..20 {
            w.invite_not_sent();
            assert_eq!(polls(&mut w, &mut t, CALL, 1), vec![Do::Invite]);
        }
    }

    /// Against this desktop's sound server; lists nothing private (binaries and app names).
    /// `cargo test --lib meeting_watch::tests::this_desktop -- --ignored --nocapture`
    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "talks to this desktop's sound server"]
    async fn this_desktops_recording_streams_can_be_listed() {
        let all = list_recordings().await.expect("pactl list source-outputs");
        println!("{} recording stream(s); a meeting app among them: {}", all.len(), meeting_app_recording(&all));
        for r in &all {
            println!("  {} / {} → {}", r.binary, r.app_name, r.is_meeting_app());
        }
    }
}
