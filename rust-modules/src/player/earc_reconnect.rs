//! LG CX (webOS 5) with the `earc_route` HBR module: make LG reconnect its eARC output around a
//! lease, which LG itself does not do.
//!
//! Measured on an OLED65CX6LA (04.64.00) with an LG SN10YG on eARC (kernel log lines in the tests):
//! - **A leased play whose eARC output is already running is silent.** LG does run the full leased
//!   connect (`AUDIO_ConnectOutputIndex ... connectDev:eren0(70000), output:3`), but its eARC
//!   transmitter is still running from LG's own unleased start (boot, or a Sound Out toggle without
//!   the lease) and refuses to start again for the lease (`ARC START Error - ARC is already
//!   Running`), so `irqout_init: start earc` never runs for it and the eARC IRQ output underflows
//!   (`earc: underflow` every 2 s) for the whole session. Only an eARC off/on while the lease is
//!   held restarts it (the Sound Out toggle below; LG re-running its eARC setup mid-play also does).
//!   It is not LG's connect dedupe: that skips only its own unleased `mas0` connect, never the
//!   leased `eren` one (earc_route-fix FIX-NOTES, 2026-12-06).
//! - **After a reboot LG can be left mixing** (`_earc_connect_output ... encoderOutput NONE(0)
//!   arc_bypass 0`): eARC carries LG's PCM mix instead of the bitstream, so every HBR play is silent.
//!   Sound Out -> TV speaker -> HDMI eARC restored `BYPASS(5) arc_bypass 1`.
//! - **Leaving HBR** (a track switch from TrueHD to the AC-3 track, stop, suspend): the lease is
//!   gone, but LG keeps the eARC output configured as the leased 8 ch / 192 kHz bypass until its
//!   next full connect, and a 2-channel DD+/AC-3 burst stream on that link is noise.
//!
//! The app cannot reach LG's audio driver, and its LS2 groups (`public` + its storage group) do not
//! include `settings` (`settingsservice/setSystemSettings`) or `system.remote`
//! (`apiadapter/audio/changeSoundOutput`). Homebrew Channel's `exec` is on `public` and runs as
//! root, which is how the HBR installer already works ([`nj_platform::tv::root_exec`]). So:
//! - a lease taken: from [`FIRST_LOOK`] on, read the kernel log since the lease ([`check`]); if
//!   LG's leased connect has no `start earc` past the restart window ([`fallback_due`]), LG
//!   connected without bypass, or LG's leased connect kept mixing (the lease named another decoder
//!   than the one playing), run `earc-reconnect.sh` once (Sound Out toggle, restored in the same
//!   run) while the lease is still held. Nothing is toggled when LG started the output correctly.
//! - the lease moved to the decoder LG actually gave the player ([`lease_moved`]): the same check,
//!   since LG's connect may already have run for the guessed decoder.
//! - a lease LG used, released and not taken again within [`LEAVE_GRACE`] (a seek reload re-takes
//!   it at once): run the toggle, so LG reconnects for the unleased route, at once when the app is
//!   in the background or the next Load decides without a lease (a track switch to AC-3:
//!   [`leave_action`]), otherwise only once the app has left the foreground
//!   ([`app_backgrounded`]). A stop in the foreground (Back) parks it: the
//!   toggle starts LG's eARC output on the unleased route (`irqout_init: start earc`, then
//!   `encoderOutput MAT(6) arc_bypass 0`), and a replay's leased connect then finds it running
//!   (`ARC START Error - ARC is already Running`), never starts it for the lease and underflows
//!   (2026-12-05 21:48, second play of the boot: silent). Without the toggle LG leaves the output
//!   idle after a stop and starts it for the next lease itself; an AC-3 play in the app gets LG's
//!   own unleased connect. A new lease makes a parked toggle stale. A playback start that is
//!   deciding on its route ([`PlayStart`]) holds that toggle back until it has decided, and waits
//!   for a toggle already running before it reads Sound Out ([`wait_for_toggle`]).
//! - after a reconnect toggle under the lease, one more look at the kernel log, logged only
//!   ([`verify`]): whether LG started the output for the lease or it still underflows.
//!
//! With the earc_route module's `arc_restart=1` ([`module_restarts`]) the module itself restarts
//! LG's eARC output once per lease taken or moved (from 0.12.97's module: the eARC leg of LG's own
//! Sound Out switch, close and reopen of LG's eARC output under the lease, ~1.8 s after LG's last
//! leased connect, no audible Sound Out switch). The check polls the kernel log from
//! [`FIRST_LOOK`] on and toggles Sound Out only when LG's leased connect has had no `start earc`
//! for [`MODULE_GRACE`] (the module's restart window): the toggle is a fallback, at most ~3 s
//! after the silent start.
//!
//! How a silent play shows in the kernel log (every saved CX log, 2026-12-05/06): LG's leased connect
//! (`_earc_connect_output ... BYPASS(5) arc_bypass 1`) with no `irqout_init: start earc` at or after
//! it. `ARC START Error - ARC is already Running` follows EVERY connect, the ones that sounded too
//! (tv-run-092 341.39, 0.12.96 run 128.63), so it is no refusal; and LG prints one `earc: underflow`
//! summary at each connect or start and then only counts, so underflow lines after a start say
//! nothing about silence (0.12.96: a working restart's summary line read as `STILL BROKEN`).
//!
//! Only on webOS 5 with a granted lease; one probe per lease (or per move); the script rate-limits
//! itself per reason (20 s), does nothing unless the output is `external_arc`, and has an off switch
//! (`/media/developer/earc_route.noreconnect`).

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The firmware this applies to (LG CX); webOS 6 starts the eARC output itself.
const MAJOR: u32 = 5;
/// The first look after a lease (or its move): LG's leased connect follows the Load's preroll.
const FIRST_LOOK: Duration = Duration::from_millis(1000);
/// Then a look this often while LG's connect or start is awaited.
const POLL: Duration = Duration::from_millis(400);
/// How long the check keeps looking for LG's leased connect (a slow resume over the network).
const CHECK_FOR: Duration = Duration::from_secs(15);
/// With the module's restart: it begins 0.5 s after LG's last leased connect (arc_restart_ms) and
/// keeps LG's eARC output closed 1.2 s (arc_restart_off_ms); its reconnect's `start earc` lands
/// ~1.8 s after that connect. No start by then: the fallback toggle.
const MODULE_GRACE: f64 = 2.4;
/// Without the module's restart: LG's own start comes with its connect (within ~50 ms) or never.
const NO_MODULE_GRACE: f64 = 0.6;
/// A `start earc` this much before LG's first leased connect line is that connect's own start: LG
/// prints the connect line at the end of `_earc_connect_output`, after the start (0.12.96 run:
/// 128.6329 start, 128.6338 line; tv-run-live: 177.7263 start, 177.8842 line).
const START_SLACK: f64 = 0.5;
/// A seek or same-track reload releases and re-takes the lease within well under a second.
const LEAVE_GRACE: Duration = Duration::from_millis(1500);
/// How long a playback start waits for a running Sound Out toggle (one toggle takes ~2-4 s).
const TOGGLE_WAIT: Duration = Duration::from_secs(4);
/// How long a leave-HBR toggle waits for a playback start to decide on its lease.
const START_HOLD: Duration = Duration::from_secs(10);
/// After a reconnect toggle: LG's connect and `start earc` follow the return to eARC within ~0.1 s
/// (the script returns once LG reports external_arc again).
const VERIFY: Duration = Duration::from_millis(1500);
/// The module's restart switch: `1` when the loaded earc_route restarts LG's eARC output itself.
const ARC_RESTART_PARAM: &str = "/sys/module/earc_route/parameters/arc_restart";
/// A toggle that may have left Sound Out on the TV speaker: wait this long, then have the script
/// put `external_arc` back (it acts only while its own "moved" marker exists); twice at most.
const RESTORE_AFTER: Duration = Duration::from_secs(10);
/// The root script: toggles Sound Out and restores `external_arc`. Its lock and state live in a
/// root-only directory the app cannot read, so the app judges only its own toggle
/// ([`Toggle::running`]); the script bounds itself to well under `root_exec`'s 60 s, so that flag
/// covers the whole run.
const SCRIPT: &str = include_str!("../../../companion/hbr/earc-reconnect.sh");
/// The kernel-log lines the verdict reads, and "now" on the kernel log's own clock: a marker line
/// written to `/dev/kmsg` just before the read carries the printk stamp of that moment. `/proc/uptime`
/// (CLOCK_BOOTTIME) keeps counting through a suspend while printk stamps do not, so after the first
/// standby an uptime-based "now" lands after every new line and nothing would ever be judged. The
/// uptime stays as the first line, only for when the marker cannot be written.
///
/// Then the module's `lease`, `arc_restart` and `arc_restarts` as root reads them (`lease:2`): the
/// app sandbox's own read of /sys/module was never shown to work on the TV.
const PROBE: &str = "cut -d' ' -f1 /proc/uptime; m=nj-earc-probe-$$; echo \"$m\" >/dev/kmsg 2>/dev/null; \
     dmesg | grep -E \"start earc|already Running|earc: underflow|_earc_connect_output|earc_route: arc_restart|$m\" | tail -n 160; \
     cd /sys/module/earc_route/parameters 2>/dev/null && grep -H . lease arc_restart arc_restarts 2>/dev/null";
/// The marker [`PROBE`] writes to the kernel log.
const MARKER: &str = "nj-earc-probe-";

/// Bumped on every lease change, so a worker whose lease is gone does nothing.
static GENERATION: AtomicU32 = AtomicU32::new(0);
/// When the current lease was taken: a moved lease's check reads the kernel log from there.
static LEASE_AT: Mutex<Option<Instant>> = Mutex::new(None);
/// When the last lease LG used ended: a lease taken again within [`LEAVE_GRACE`] is a reload (a
/// seek, the same track reloaded), whose output was already running for the previous lease.
static RELEASED_AT: Mutex<Option<Instant>> = Mutex::new(None);
/// The current lease's check saw LG start its eARC output for it: a reload (seek) of it keeps that
/// output running, so the reload's own connect without a start is no silence. Cleared by every
/// fresh lease and every move.
static STARTED_FOR_LEASE: AtomicBool = AtomicBool::new(false);
/// The app holds the screen (SDL lifecycle, `app::run`): a leave toggle waits until it does not.
static FOREGROUND: AtomicBool = AtomicBool::new(true);
/// The generation of a leave toggle parked until the app leaves the foreground; 0 = none.
static PENDING_LEAVE: AtomicU32 = AtomicU32::new(0);
/// The lease generation at which the last playback start decided on a route without a lease (an
/// AC-3 track after a switch from TrueHD, another title): a leave toggle of that generation runs
/// at once instead of being parked.
static UNLEASED_START: AtomicU32 = AtomicU32::new(0);
/// The generation of a leave job that has neither toggled nor parked yet; 0 = none. Quitting hands
/// it to the root side ([`on_quit`]).
static LEAVE_PENDING: AtomicU32 = AtomicU32::new(0);
/// The lease parameter of the earc_route module: a quit's handed-off toggle runs only while no
/// lease is held.
const LEASE_PARAM: &str = "/sys/module/earc_route/parameters/lease";
/// How long after a released lease a leave toggle in the foreground waits for the next Load to
/// start (a track switch reloads at once; opening the stream can take a few seconds).
const SWITCH_WAIT: Duration = Duration::from_secs(4);

/// This app's toggle and the playback starts deciding on a route, under one lock so a leave-HBR
/// toggle and a start cannot both pass their checks at once.
struct Toggle {
    running: bool,
    starting: u32,
}
static TOGGLE: Mutex<Toggle> = Mutex::new(Toggle { running: false, starting: 0 });

fn toggle() -> std::sync::MutexGuard<'static, Toggle> {
    TOGGLE.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Job {
    /// A lease was taken: check that LG started the eARC output for it.
    Check,
    /// The lease was released: reconnect LG for the unleased route unless a lease comes back.
    Leave,
}

/// What a lease change asks for. Pure, for the tests.
pub(crate) fn plan(taken: bool, released: bool) -> Option<Job> {
    match (taken, released) {
        (true, _) => Some(Job::Check),
        (false, true) => Some(Job::Leave),
        (false, false) => None,
    }
}

fn applies() -> bool {
    // Host tests and other firmware: the root script never runs.
    !cfg!(test) && nj_platform::tv::device::info().major == MAJOR
}

/// Called by `es_carrier::set_on` after every change of the lease (outside its lock). `released`
/// is only true for a lease LG used.
pub(crate) fn lease_changed(taken: bool, released: bool) {
    let Some(job) = plan(taken, released) else { return };
    let generation = GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
    let started = Instant::now();
    if taken {
        *LEASE_AT.lock().unwrap_or_else(|e| e.into_inner()) = Some(started);
    }
    if job == Job::Leave {
        LEAVE_PENDING.store(generation, Ordering::Release);
    }
    let reload = {
        let mut released = RELEASED_AT.lock().unwrap_or_else(|e| e.into_inner());
        let reload = taken && released.is_some_and(|at| started.duration_since(at) < LEAVE_GRACE);
        if released_lease(taken, job == Job::Leave) {
            *released = Some(started);
        }
        reload
    };
    // A reload keeps LG's output only if that output was started for the lease it reloads.
    let reload = reload && STARTED_FOR_LEASE.load(Ordering::Acquire);
    if taken && !reload {
        STARTED_FOR_LEASE.store(false, Ordering::Release);
    }
    if !applies() {
        return;
    }
    let _ = nj_base::task::spawn_small("earc reconnect", move || match job {
        Job::Check => check(generation, started, if reload { "reload" } else { "first-play" }, reload),
        Job::Leave => leave(generation),
    });
}

/// Does the loaded earc_route module restart LG's eARC output itself (`arc_restart=1`)? The probe's
/// root read ([`Params`]) decides; this sandbox read is only the fallback when the probe printed no
/// parameters. `echo 0 > .../arc_restart` on the TV brings the app's toggle back at once.
fn module_restarts() -> bool {
    module_restarts_from(std::fs::read_to_string(ARC_RESTART_PARAM).ok().as_deref())
}

/// Pure, for the tests: the parameter's contents (None: no such module or parameter).
pub(crate) fn module_restarts_from(contents: Option<&str>) -> bool {
    contents.is_some_and(|c| c.trim() == "1")
}

/// The earc_route parameters the probe printed as root (`lease:2`, `arc_restart:1`,
/// `arc_restarts:3`); None when the module or the parameter is missing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Params {
    pub lease: Option<u32>,
    pub arc_restart: Option<u32>,
    pub arc_restarts: Option<u32>,
}

impl Params {
    pub(crate) fn from_lines(lines: &[&str]) -> Self {
        let mut params = Params::default();
        for line in lines {
            let Some((name, value)) = line.trim().split_once(':') else { continue };
            let Ok(value) = value.trim().parse::<u32>() else { continue };
            match name {
                "lease" => params.lease = Some(value),
                "arc_restart" => params.arc_restart = Some(value),
                "arc_restarts" => params.arc_restarts = Some(value),
                _ => {}
            }
        }
        params
    }

    /// Does the module restart LG's output itself? The probe's value, else the sandbox read.
    fn module(&self) -> bool {
        self.arc_restart.map_or_else(module_restarts, |v| v == 1)
    }

    fn note(&self) -> String {
        let show = |v: Option<u32>| v.map_or_else(|| "?".to_string(), |v| v.to_string());
        format!(
            "module arc_restart={} arc_restarts={} lease={}",
            show(self.arc_restart),
            show(self.arc_restarts),
            show(self.lease)
        )
    }
}

/// Is the fallback toggle due: LG's leased connect at kernel time `since` has had no `start earc`
/// up to `now`, longer than the module's restart window (or LG's own start without the module)?
/// Pure, for the tests.
pub(crate) fn fallback_due(since: f64, now: f64, module: bool) -> bool {
    now - since >= if module { MODULE_GRACE } else { NO_MODULE_GRACE }
}

/// A lease change that ended a lease LG used without taking a new one.
fn released_lease(taken: bool, released: bool) -> bool {
    !taken && released
}

/// Called by `es_carrier::decoder_assigned` after it moved the held lease to the decoder LG gave
/// the player. Replaces the lease's pending check with a new one ([`check`]): if LG's connect
/// already ran for the guessed decoder, it shows mixing (or no start), and LG is
/// made to connect again while the corrected lease is held.
pub(crate) fn lease_moved() {
    let generation = GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
    STARTED_FOR_LEASE.store(false, Ordering::Release);
    if !applies() {
        return;
    }
    // From the lease's own time: LG's connect for the guessed decoder may predate the move, and its
    // mixing line is what shows the mismatch; the module's restart for the move starts it again.
    let started = LEASE_AT.lock().unwrap_or_else(|e| e.into_inner()).unwrap_or_else(Instant::now);
    let _ = nj_base::task::spawn_small("earc reconnect", move || check(generation, started, "lease-moved", false));
}

/// Held by a playback start from before it reads Sound Out until it has decided on the lease, so
/// a leave-HBR toggle neither runs while the start reads the output (it would read the toggle's
/// transient `tv_speaker`) nor under a lease the start has just taken.
pub(crate) struct PlayStart(());

impl PlayStart {
    pub(crate) fn begin() -> Self {
        toggle().starting += 1;
        PlayStart(())
    }
}

impl Drop for PlayStart {
    fn drop(&mut self) {
        let mut t = toggle();
        t.starting = t.starting.saturating_sub(1);
        if !crate::player::es_carrier::lease_held() {
            UNLEASED_START.store(GENERATION.load(Ordering::Acquire), Ordering::Release);
        }
    }
}

/// Did a playback start decide on an unleased route after the lease of `generation` ended?
fn unleased_start_since(generation: u32) -> bool {
    UNLEASED_START.load(Ordering::Acquire) == generation
}

/// What a leave toggle does once its lease is gone for good.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LeaveAction {
    /// Toggle now: the app is in the background, or the next Load in the foreground is not HBR (an
    /// audio-track switch to AC-3, another title). LG would keep the leased link for it.
    Now,
    /// Park until the app leaves the foreground: a stop (Back to the browser), where a replay of
    /// the HBR title is likely and a toggle now would leave LG's output running unleased.
    Park,
}

/// Pure, for the tests.
pub(crate) fn leave_action(foreground: bool, unleased_start_followed: bool) -> LeaveAction {
    if !foreground || unleased_start_followed {
        LeaveAction::Now
    } else {
        LeaveAction::Park
    }
}

/// Before a playback start reads Sound Out: wait, at most [`TOGGLE_WAIT`], for this app's Sound Out
/// toggle in flight to finish, since mid-toggle the output reads `tv_speaker`. Answers whether it
/// is still running when the wait ends. Nothing outside this process counts: a lock left behind by
/// a killed script must never make the owner's real `tv_speaker` read as `external_arc`.
pub(crate) fn wait_for_toggle() -> bool {
    if !applies() && !cfg!(test) {
        return false; // other firmware never toggles
    }
    let busy = || toggle().running;
    if !busy() {
        return false;
    }
    crate::player::log("earc reconnect: a Sound Out toggle is running; waiting for it before reading the output");
    let deadline = Instant::now() + TOGGLE_WAIT;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
        if !busy() {
            return false;
        }
    }
    true
}

/// A reading of `tv_speaker` while this app's toggle is still running is the toggle's own transient
/// state, not the owner's choice: the script only toggles from `external_arc` and puts it back.
pub(crate) fn transient_speaker(output: &str, own_toggle_running: bool) -> bool {
    own_toggle_running && output == "tv_speaker"
}

fn current(generation: u32) -> bool {
    GENERATION.load(Ordering::Acquire) == generation
}

/// Polls the kernel log from [`FIRST_LOOK`] after the lease until LG has started its eARC output for
/// it (nothing to do), connected it wrongly (toggle now), or left its leased connect without a start
/// past the restart window ([`fallback_due`]: toggle, ~3 s after the silent start at most).
fn check(generation: u32, started: Instant, reason: &'static str, reload: bool) {
    std::thread::sleep(FIRST_LOOK);
    loop {
        if !current(generation) {
            return; // the lease changed (seek, stop, move): its own job judges it
        }
        let reply = match nj_platform::tv::root_exec(PROBE) {
            Ok(reply) => reply,
            Err(e) => {
                crate::player::log(&format!("earc reconnect: kernel log not readable ({e}); nothing done"));
                return;
            }
        };
        let Some((now, lines)) = parse_probe(&reply) else {
            crate::player::log("earc reconnect: unreadable kernel log reply; nothing done");
            return;
        };
        let params = Params::from_lines(&lines);
        let module = params.module();
        let age = started.elapsed().as_secs_f64();
        // The lease's moment on the kernel clock, a little early so LG's first connect line counts.
        // `Instant` is CLOCK_MONOTONIC, which, like printk's clock, stops during a suspend.
        let t0 = now - age - 0.5;
        let why = match judge(&lines, t0, reload) {
            Verdict::Fine(NOTHING_YET) if started.elapsed() < CHECK_FOR => {
                std::thread::sleep(POLL);
                continue;
            }
            Verdict::Fine(why) => {
                if why == STARTED {
                    STARTED_FOR_LEASE.store(true, Ordering::Release);
                }
                crate::player::log(&format!(
                    "earc reconnect: not needed ({why}) [{reason}; lease +{age:.1} s, kernel {now:.2}; {}]",
                    params.note()
                ));
                return;
            }
            Verdict::Starved(_, since) if !fallback_due(since, now, module) => {
                std::thread::sleep(POLL);
                continue;
            }
            Verdict::Starved(why, since) => format!("{why} for {:.1} s", now - since),
            Verdict::Reconnect(why) => why.to_string(),
        };
        if start_toggle(generation, false) {
            crate::player::log(&format!(
                "earc reconnect: {why}; reconnecting LG's eARC output while leased [{reason}{}; lease +{age:.1} s, kernel {now:.2}; {}]",
                if module { " fallback" } else { "" },
                params.note()
            ));
            let toggled = Instant::now();
            run(reason);
            verify(generation, toggled, reason);
        }
        return;
    }
}

/// One look after a reconnect toggle under the lease: did LG start its eARC output for the lease,
/// and did its last connect take the leased bypass (`BYPASS(5) arc_bypass 1`)? A connect without
/// it means the lease was not LG's when it connected: the lease is written again (which also arms
/// the module's restart when the module had lost it) and, without the module, Sound Out toggled
/// once more. Logged either way; nothing further.
fn verify(generation: u32, toggled: Instant, reason: &str) {
    std::thread::sleep(VERIFY);
    if !current(generation) {
        return;
    }
    let reply = nj_platform::tv::root_exec(PROBE).unwrap_or_default();
    let Some((now, lines)) = parse_probe(&reply) else {
        crate::player::log(&format!("earc reconnect: after the {reason} toggle: kernel log not readable"));
        return;
    };
    let params = Params::from_lines(&lines);
    let t0 = now - toggled.elapsed().as_secs_f64() - 0.5;
    let bypass = last_connect_bypass(&lines, t0);
    let expected = crate::player::es_carrier::leased_value();
    crate::player::log(&format!(
        "earc reconnect: after the {reason} toggle: {}; LG's last connect {} [kernel {now:.2}; {}]",
        after_toggle(&judge(&lines, t0, false)),
        match bypass {
            Some(true) => "BYPASS(5) arc_bypass 1",
            Some(false) => "WITHOUT the leased bypass",
            None => "not in the log",
        },
        params.note()
    ));
    if !needs_reassert(bypass, params.lease, expected) {
        return;
    }
    let Some(index) = crate::player::es_carrier::reassert_lease() else {
        crate::player::log("earc reconnect: no lease held any more; nothing re-taken");
        return;
    };
    crate::player::log(&format!(
        "earc reconnect: LG connected without the lease; lease for index {index} written again (module lease was {})",
        params.lease.map_or_else(|| "?".to_string(), |l| l.to_string())
    ));
    if !params.module() && start_toggle(generation, false) {
        run("reassert");
    }
    std::thread::sleep(Duration::from_secs(3));
    if !current(generation) {
        return;
    }
    let reply = nj_platform::tv::root_exec(PROBE).unwrap_or_default();
    if let Some((now, lines)) = parse_probe(&reply) {
        let t0 = now - toggled.elapsed().as_secs_f64() - 0.5;
        crate::player::log(&format!(
            "earc reconnect: after re-taking the lease: LG's last connect {} [{}]",
            if last_connect_bypass(&lines, t0) == Some(true) { "BYPASS(5) arc_bypass 1" } else { "still WITHOUT the leased bypass" },
            Params::from_lines(&lines).note()
        ));
    }
}

/// Must the lease be written again after a toggle? When LG's last connect after it did not take
/// the leased bypass, or the module's lease is not the one this app holds. Pure, for the tests.
pub(crate) fn needs_reassert(bypass: Option<bool>, module_lease: Option<u32>, held: Option<u32>) -> bool {
    held.is_some() && (bypass == Some(false) || module_lease.is_some_and(|l| Some(l) != held))
}

/// LG's last eARC connect at or after `t0`: did it take the leased bypass (`arc_bypass 1`)?
pub(crate) fn last_connect_bypass(lines: &[&str], t0: f64) -> Option<bool> {
    lines
        .iter()
        .filter(|l| l.contains("_earc_connect_output") && stamp(l).is_some_and(|ts| ts >= t0))
        .last()
        .map(|l| l.contains("BYPASS(5) arc_bypass 1"))
}

/// The app-log wording of [`verify`]'s verdict.
pub(crate) fn after_toggle(verdict: &Verdict) -> String {
    match verdict {
        Verdict::Fine(why) => format!("fine ({why})"),
        Verdict::Reconnect(why) | Verdict::Starved(why, _) => format!("STILL BROKEN ({why}); no further toggle"),
    }
}

fn leave(generation: u32) {
    std::thread::sleep(LEAVE_GRACE);
    // In the foreground, wait a little for the next Load (a track switch reloads at once); a
    // playback start deciding on its route holds the toggle back (see `PlayStart`).
    let switch_until = Instant::now() + SWITCH_WAIT;
    let hold_until = Instant::now() + START_HOLD;
    loop {
        if !current(generation) {
            return; // a new lease (replay, seek reload): its own jobs decide
        }
        if toggle().starting > 0 {
            if Instant::now() >= hold_until {
                break;
            }
        } else if unleased_start_since(generation) || !FOREGROUND.load(Ordering::Acquire) || Instant::now() >= switch_until {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if LEAVE_PENDING.compare_exchange(generation, 0, Ordering::AcqRel, Ordering::Acquire).is_err() {
        return; // the quit took it ([`on_quit`])
    }
    match leave_action(FOREGROUND.load(Ordering::Acquire), unleased_start_since(generation)) {
        LeaveAction::Now => leave_toggle(generation),
        LeaveAction::Park if parks(generation) => crate::player::log(
            "earc reconnect: HBR lease released by a stop in the foreground; the Sound Out toggle waits until the app leaves the foreground",
        ),
        LeaveAction::Park => leave_toggle(generation),
    }
}

fn leave_toggle(generation: u32) {
    if !start_toggle(generation, true) {
        return; // a reload took the lease again (still HBR), or a start is still deciding
    }
    crate::player::log("earc reconnect: HBR lease released; reconnecting LG's eARC output for the unleased route");
    run("leave-hbr");
}

/// Park the leave toggle of `generation` while the app holds the screen. `false` when the app is in
/// the background, or left the foreground while parking and this call took the toggle back: the
/// caller toggles now. Whoever takes [`PENDING_LEAVE`] (this or [`app_backgrounded`]) toggles.
fn parks(generation: u32) -> bool {
    // A stale job (a newer lease, or a newer release) must not overwrite a valid parked generation.
    current(generation) && park(&FOREGROUND, &PENDING_LEAVE, generation)
}

fn park(foreground: &AtomicBool, pending: &AtomicU32, generation: u32) -> bool {
    if !foreground.load(Ordering::Acquire) {
        return false;
    }
    pending.store(generation, Ordering::Release);
    foreground.load(Ordering::Acquire)
        || pending.compare_exchange(generation, 0, Ordering::AcqRel, Ordering::Acquire).is_err()
}

/// The background edge's half of [`park`]: the parked leave toggle's generation, if any.
fn take_parked(foreground: &AtomicBool, pending: &AtomicU32) -> Option<u32> {
    foreground.store(false, Ordering::Release);
    Some(pending.swap(0, Ordering::AcqRel)).filter(|&g| g != 0)
}

/// The app lost the screen (SDL will/did enter background; a quit goes through [`on_quit`]): run a
/// leave toggle that a stop in the foreground parked, unless a lease taken since made it stale
/// ([`start_toggle`]).
pub(crate) fn app_backgrounded() {
    let Some(generation) = take_parked(&FOREGROUND, &PENDING_LEAVE) else { return };
    if !applies() {
        return;
    }
    let _ = nj_base::task::spawn_small("earc reconnect", move || leave_toggle(generation));
}

/// The app is quitting (`app::run::shutdown`, after the playback stopped and its lease ended): a
/// leave toggle that is parked or still waiting would die with the process, so it is handed to the
/// root side instead. One root exec starts a detached shell that waits 2 s (the process is gone by
/// then), checks that no lease is held, and runs the toggle; the exec itself returns at once.
pub(crate) fn on_quit() {
    let parked = PENDING_LEAVE.swap(0, Ordering::AcqRel);
    let waiting = LEAVE_PENDING.swap(0, Ordering::AcqRel);
    let Some(generation) = quit_handoff(parked, waiting) else { return };
    if !current(generation) || !applies() {
        return;
    }
    GENERATION.fetch_add(1, Ordering::AcqRel); // an in-process leave job finds itself stale
    match nj_platform::tv::root_exec(&handoff_command(SCRIPT, LEASE_PARAM, 2)) {
        Ok(_) => crate::player::log("earc reconnect: quitting; the leave toggle runs as root in 2 s"),
        Err(e) => crate::player::log(&format!("earc reconnect: quitting; leave toggle not handed off ({e})")),
    }
}

/// The leave generation a quit must hand off: a parked toggle, else one still waiting. Pure.
pub(crate) fn quit_handoff(parked: u32, waiting: u32) -> Option<u32> {
    [parked, waiting].into_iter().find(|&g| g != 0)
}

/// The root command a quit sends: a detached subshell that outlives this process, waits `delay`
/// seconds, skips when a lease is held, then runs the script for `leave-hbr`.
pub(crate) fn handoff_command(script: &str, lease_param: &str, delay: u32) -> String {
    format!(
        "(\ntrap '' HUP\nsleep {delay}\n[ \"$(cat {lease_param} 2>/dev/null)\" = 0 ] || exit 0\nNJ_REASON=leave-hbr\n{script}\n) </dev/null >/dev/null 2>&1 &\necho \"reconnect: handed off\"\n"
    )
}

/// The app has the screen again (SDL will/did enter foreground).
pub(crate) fn app_foregrounded() {
    FOREGROUND.store(true, Ordering::Release);
}

/// Claim the toggle for the job of `generation`: only while that lease state is still current and,
/// for a leave, no lease is held and no playback start is deciding.
fn start_toggle(generation: u32, leaving: bool) -> bool {
    let mut t = toggle();
    if !current(generation) || (leaving && (t.starting > 0 || crate::player::es_carrier::lease_held())) {
        return false;
    }
    t.running = true;
    true
}

fn run(reason: &str) {
    let command = format!("NJ_REASON={reason}\n{SCRIPT}");
    let result = nj_platform::tv::root_exec(&command);
    match &result {
        Ok(out) => crate::player::log(&format!("earc reconnect: {}", out.trim())),
        Err(e) => crate::player::log(&format!("earc reconnect: root exec failed ({e})")),
    }
    // Verify the end state from the app's side too: the output this toggle started from was
    // external_arc, so a `tv_speaker` now is the toggle's, not the owner's.
    let speaker = sound_output_now() == "tv_speaker";
    toggle().running = false;
    if needs_restore(&result, speaker) {
        crate::player::log(&format!("earc reconnect: the {reason} toggle may have left Sound Out on the TV speaker; restoring"));
        let _ = nj_base::task::spawn_small("earc restore", restore);
    }
}

/// The sound output as LG reports it now (`tv_speaker`, `external_arc`, …; empty if unknown).
fn sound_output_now() -> String {
    use nj_platform::devcaps::sound_output;
    let asked = sound_output::seq();
    sound_output::refresh();
    sound_output::fresh_since(asked, Duration::from_millis(1200)).label().to_string()
}

/// Must a toggle's end be repaired? When the root exec gave no answer (killed, timed out: the
/// script may have stopped between the two switches), when the script reported a failure, or when
/// Sound Out reads `tv_speaker` after it. Pure, for the tests.
pub(crate) fn needs_restore(result: &Result<String, String>, speaker_after: bool) -> bool {
    speaker_after || result.as_ref().map_or(true, |out| out.contains("FAILED"))
}

/// Has a restore run settled it (put back, already back, or nothing of ours to put back)?
pub(crate) fn restore_settled(result: &Result<String, String>) -> bool {
    result.as_ref().is_ok_and(|out| {
        ["restored", "restore: already external_arc", "restore: no toggle left the output", "left alone"]
            .iter()
            .any(|word| out.contains(word))
    })
}

/// Put `external_arc` back after a toggle that may have left the TV speaker selected: the script's
/// restore mode acts only while its "moved" marker exists, so the owner's own choice of TV speaker
/// is never overridden. Two tries, [`RESTORE_AFTER`] apart; this app's toggle flag is held during
/// each so a playback start does not read the transient speaker.
fn restore() {
    for attempt in 1..=2 {
        std::thread::sleep(RESTORE_AFTER);
        {
            let mut t = toggle();
            if t.running {
                continue; // another toggle of ours is running and restores at its own end
            }
            t.running = true;
        }
        let result = nj_platform::tv::root_exec(&format!("NJ_REASON=restore\n{SCRIPT}"));
        toggle().running = false;
        match &result {
            Ok(out) => crate::player::log(&format!("earc reconnect: restore {attempt}: {}", out.trim())),
            Err(e) => crate::player::log(&format!("earc reconnect: restore {attempt}: root exec failed ({e})")),
        }
        if restore_settled(&result) {
            return;
        }
    }
    crate::player::log("earc reconnect: Sound Out could not be put back to HDMI eARC; set it in the TV's settings");
}

/// The probe's answer: "now" on the kernel log's clock (the stamp of [`PROBE`]'s marker line, or
/// the uptime line when no marker made it into the log), and the kernel-log lines without the marker.
pub(crate) fn parse_probe(reply: &str) -> Option<(f64, Vec<&str>)> {
    let mut lines = reply.lines();
    let uptime = lines.next()?.trim().parse::<f64>().ok()?;
    let (markers, rest): (Vec<&str>, Vec<&str>) = lines.partition(|l| l.contains(MARKER));
    let now = markers.last().and_then(|l| stamp(l)).unwrap_or(uptime);
    Some((now, rest))
}

/// [`judge`]'s answer when the log shows neither a leased connect nor a problem yet.
const NOTHING_YET: &str = "no leased eARC connect yet";
/// [`judge`]'s answer when LG (re)started its eARC output at or after its leased connect.
const STARTED: &str = "LG started the eARC output for the lease";
/// [`judge`]'s answer for a reload of a lease whose output LG had started: it keeps running.
const RELOAD_RUNNING: &str = "a reload: LG's eARC output keeps running for the lease";
/// [`Verdict::Starved`]: LG's leased connect without a start.
const NO_START: &str = "LG's leased eARC connect has no `start earc`";
/// [`Verdict::Starved`]: an underflow with no connect line in the window and no start after it.
const UNDERFLOW_NO_START: &str = "the eARC output underflows with no `start earc`";

#[derive(Debug, PartialEq)]
pub(crate) enum Verdict {
    Fine(&'static str),
    /// LG connected wrongly: toggle now.
    Reconnect(&'static str),
    /// No start for LG's leased connect (kernel time of that connect): toggle once the restart
    /// window has passed ([`fallback_due`]).
    Starved(&'static str, f64),
}

/// The kernel timestamp of a dmesg line (`[  62.931234] ...`, optionally after `<6>`).
fn stamp(line: &str) -> Option<f64> {
    let open = line.find('[')?;
    let close = open + line[open..].find(']')?;
    line[open + 1..close].trim().parse().ok()
}

/// Did LG start its eARC output for the lease taken at kernel time `t0`? Reads only lines at or
/// after `t0`.
///
/// A leased play sounds when LG's eARC transmitter is (re)initialised for it: `irqout_init: start
/// earc` at or after LG's first leased connect (`_earc_connect_output ... arc_bypass 1`; LG prints
/// that line at the end of the connect, up to ~0.2 s after the connect's own start, [`START_SLACK`]).
/// A leased connect with no start after it found the transmitter running from an earlier, unleased
/// start and is silent (tv-run-092 333.51, 391.88; tv-run-live 171.88): [`Verdict::Starved`] from the
/// last leased connect, which the module's restart answers within [`MODULE_GRACE`].
///
/// Not evidence either way: `ARC START Error - ARC is already Running` (after every connect, the
/// ones that sounded too), and `earc: underflow` after a start (LG prints one summary at each
/// connect or start, then only counts until the next one). 0.12.96 cancelled a start on `already
/// Running` and counted that summary: a working restart read as silent (2026-12-06 10:12, 128.63).
pub(crate) fn judge(lines: &[&str], t0: f64, reload: bool) -> Verdict {
    let mut starts = Vec::new();
    let (mut first_leased, mut last_leased, mut first_underflow) = (None, None, None);
    let mut last_connect: Option<&str> = None;
    for line in lines {
        let Some(ts) = stamp(line) else { continue };
        if ts < t0 {
            continue;
        }
        if line.contains("start earc") {
            starts.push(ts);
        } else if line.contains("earc: underflow") {
            first_underflow.get_or_insert(ts);
        } else if line.contains("_earc_connect_output") {
            last_connect = Some(line);
            if line.contains("arc_bypass 1") {
                first_leased.get_or_insert(ts);
                last_leased = Some(ts);
            }
        }
    }
    if last_connect.is_some_and(|l| l.contains("arc_bypass 0")) {
        return Verdict::Reconnect("LG connected eARC without bypass (mixing)");
    }
    // A leased connect (bypass forced) that still carries LG's mixing flag: the module clears that
    // flag only when the lease names LG's main decoder, so the lease named the other one when LG
    // connected (decoder 0 playing, lease on 1: underflow or plain silence, never `mixing 0`).
    if last_connect.is_some_and(|l| l.contains("arc_bypass 1") && l.contains("mixing 1 ")) {
        return Verdict::Reconnect("LG's leased eARC connect kept mixing (lease on another decoder)");
    }
    let started_after = |at: f64| starts.iter().any(|&s| s >= at - START_SLACK);
    match (first_leased, last_leased, first_underflow) {
        (Some(first), _, _) if started_after(first) => Verdict::Fine(STARTED),
        (Some(_), _, _) if reload => Verdict::Fine(RELOAD_RUNNING),
        (Some(_), Some(last), _) => Verdict::Starved(NO_START, last),
        (None, _, Some(underflow)) if !reload && !started_after(underflow) => Verdict::Starved(UNDERFLOW_NO_START, underflow),
        _ => Verdict::Fine(NOTHING_YET),
    }
}

#[cfg(test)]
mod tests {
    use super::{judge, parse_probe, plan, Job, Verdict};

    // Lines from the CX's kernel log (OLED65CX6LA, 04.64.00, Mokto's earc_route CX build).
    const SILENT_FIRST: &[&str] = &[
        "[   62.931000] audio        INF (01780:01780) AUDIO_SetIecOutEncodedType 1757: output(3) EncodedType(6) .",
        "[   62.932000] audio        INF (03150:03808) MIXED_IP_AUDIO_SetEarcChannel 2512: eARC channel : (ch)8, acmod :2",
        "[   63.100000] aud_imc      NOT (01478:01478) aud1     1238:   51.9]   irq_out 0x604ab568 NOT   do_underflow. 344: (ignored: 0)      earc: underflow..",
        "[   65.100000] aud_imc      NOT (01478:01478) aud1     1238:   53.9]   irq_out 0x604ab568 NOT   do_underflow. 344: (ignored: 46)      earc: underflow..",
    ];
    const PASSING: &[&str] = &[
        "<6>[38520.260000] audio        INF (01780:01780) AUDIO_SetIecOutEncodedType 1757: output(3) EncodedType(6) .",
        "<6>[38520.261000] alsa_sndout  NOT (01780:01780) _earc_connect_output     2715: done. should_connect 1 earc_codec_type 7 mixing 0 encoderOutput BYPASS(5) arc_bypass 1",
        "<6>[38520.262000] aud_imc      NOT (01478:01478) aud1  1238:  38509.1]  irq_out 0x604b75b0 NOT  irqout_init. 800: start earc",
        "<6>[38520.263000] aud_imc      NOT (01478:01478) aud1  1238:  38509.1]  irq_out 0x604b75b0 NOT  do_underflow. 344: (ignored: 48)      earc: underflow..",
        "<6>[38520.270000] aud_imc      NOT (01478:01478) aud1  1238:  38509.1]  irq_out 0x604b75b0 NOT  irqout_init. 800: start earc",
    ];
    const MIXING: &[&str] = &[
        "[  460.620847] alsa_sndout  NOT (01780:01780) _earc_connect_output     2710: done. should_connect 0 codec 2 earc_codec_type 1 mixing 1 encoderOutput NONE(0) arc_bypass 0",
        "[  460.643723] aud_imc      NOT (04756:04756) aud1     1238:  449.423077]   irq_out 0x604b75b0 NOT   irqout_init. 800: start earc",
    ];

    #[test]
    fn the_silent_first_play_signature_asks_for_a_reconnect() {
        assert_eq!(judge(SILENT_FIRST, 62.5, false), Verdict::Starved(super::UNDERFLOW_NO_START, 63.1));
    }

    #[test]
    fn a_started_output_with_its_summary_underflow_is_left_alone() {
        assert_eq!(judge(PASSING, 38519.8, false), Verdict::Fine(super::STARTED));
    }

    /// LG prints one underflow summary at each connect or start and then only counts: lines after
    /// LG's start for the lease say nothing about silence.
    #[test]
    fn underflow_lines_after_the_start_for_the_lease_say_nothing() {
        let mut lines = PASSING.to_vec();
        lines.push("<6>[38523.000000] irq_out 0x604b75b0 NOT do_underflow. 344: (ignored: 900) earc: underflow..");
        lines.push("<6>[38525.000000] irq_out 0x604b75b0 NOT do_underflow. 344: (ignored: 990) earc: underflow..");
        assert_eq!(judge(&lines, 38519.8, false), Verdict::Fine(super::STARTED));
    }

    /// 2026-12-06 00:10, 0.12.95 (tv-logs-0006/nativejelly-events.log): the first play's lease moved
    /// from index 1 to 0 (line 123), the lease-moved check toggled Sound Out (line 212; the script:
    /// `done: tv_speaker -> external_arc`, line 248), and the play sounded, with LG connected
    /// `mixing 0 BYPASS(5) arc_bypass 1`, yet the after-toggle look logged `STILL BROKEN` (line
    /// 272): the in-place seek to 34 s ran during the toggle (lines 223-231) and its gap logged one
    /// underflow after LG's `start earc`. The kernel log of that moment was not saved; these are the
    /// lines LG logs for that sequence (formats as in tv-run-092), at the events log's timing.
    const TOGGLE_THAT_WORKED_WITH_A_SEEK: &[&str] = &[
        "<6>[   92.410000] alsa_sndout  NOT (01780:01780) sndout_earc_onoff        3249: earcOnOff (0)",
        "<6>[   94.120000] aud_imc      NOT (01478:01478) aud1                     1238:   82.9]          irq_out 0x604ab568 NOT                 do_underflow. 344: (ignored:262)      earc: underflow..",
        "<6>[   94.150000] alsa_sndout  NOT (01780:01780) _earc_connect_output     2715: done. should_connect 1 earc_codec_type 7 mixing 0 encoderOutput BYPASS(5) arc_bypass 1",
        "<6>[   94.155000] aud_imc      NOT (01478:01478) aud1                     1238:   82.9]          irq_out 0x604b75b0 NOT                  irqout_init. 800: start earc",
        "<6>[   94.170000] alsa_sndout  NOT (01780:01780) _earc_connect_output     2715: done. should_connect 1 earc_codec_type 7 mixing 0 encoderOutput BYPASS(5) arc_bypass 1",
        "<6>[   95.900000] aud_imc      NOT (01478:01478) aud1                     1238:   84.7]          irq_out 0x604ab568 NOT                 do_underflow. 344: (ignored:  0)      earc: underflow..",
    ];

    #[test]
    fn a_toggle_that_restarted_the_output_is_not_still_broken_by_one_gap_underflow() {
        // The verify look (toggle started ~91.9, t0 = 91.4): fine, not STILL BROKEN.
        let verdict = judge(TOGGLE_THAT_WORKED_WITH_A_SEEK, 91.4, false);
        assert_eq!(verdict, Verdict::Fine(super::STARTED));
        assert_eq!(super::after_toggle(&verdict), "fine (LG started the eARC output for the lease)");
    }

    /// LG prints the connect line at the end of `_earc_connect_output`, up to ~0.2 s after that
    /// connect's own `start earc` (tv-run-live 177.7263 start, 177.8842 line): the start counts.
    #[test]
    fn a_start_printed_just_before_its_connect_line_counts() {
        let lines = [
            "<6>[  177.726307] aud_imc      NOT (01482:01482) aud1  1238:  166.503633] irq_out 0x604b75b0 NOT  irqout_init. 800: start earc",
            "<6>[  177.727203] aud_imc      NOT (01482:01482) aud1  1238:  166.504500] mod_arc 0x604b75b0 ERR  _ArcCmd_Start. 417: ARC START Error - ARC is already Running. 2",
            "<6>[  177.737059] aud_imc      NOT (01482:01482) aud1  1238:  166.514344] irq_out 0x604ab568 NOT  do_underflow. 344: (ignored: 49)      earc: underflow..",
            "<6>[  177.884195] alsa_sndout  NOT (01780:01780) _earc_connect_output     2715: done. should_connect 1 earc_codec_type 7 mixing 0 encoderOutput BYPASS(5) arc_bypass 1",
        ];
        assert_eq!(judge(&lines, 176.0, false), Verdict::Fine(super::STARTED));
        // A start from well before the leased connect (an unleased toggle's) does not.
        assert_eq!(judge(&lines[1..], 176.0, false), Verdict::Starved(super::NO_START, 177.884195));
    }

    /// A leased connect after an earlier (unleased) start: that start does not count for it.
    #[test]
    fn a_start_before_the_leased_connect_does_not_count_for_it() {
        assert_eq!(judge(REPLAY_AFTER_LEAVE_TOGGLE, 377.0, false), Verdict::Starved(super::NO_START, 392.356744));
        let probe = super::PROBE;
        assert!(probe.contains("earc_route: arc_restart"), "the probe reads the module's restart lines");
        assert!(probe.contains("grep -H . lease arc_restart arc_restarts"), "and its parameters, as root");
    }

    /// With the module's arc_restart=1 the module restarts LG's output (its `start earc` follows
    /// LG's last leased connect by ~1.8 s) and the app's Sound Out toggle is only a fallback, due
    /// MODULE_GRACE after that connect, i.e. within ~3 s of the silent start.
    #[test]
    fn with_the_modules_restart_the_toggle_is_only_a_fallback() {
        use super::{fallback_due, module_restarts_from, Params};
        assert!(module_restarts_from(Some("1\n")));
        assert!(!module_restarts_from(Some("0\n")), "arc_restart=0 on the TV: the toggle is back");
        assert!(!module_restarts_from(None), "an older module without the parameter");
        assert!(!module_restarts_from(Some("")));
        // The probe's root read of the parameters.
        let params = Params::from_lines(&["[ 1.0] x", "lease:2", "arc_restart:1", "arc_restarts:3", "junk:x"]);
        assert_eq!(params, Params { lease: Some(2), arc_restart: Some(1), arc_restarts: Some(3) });
        assert!(params.module());
        assert!(!Params::from_lines(&["arc_restart:0"]).module());
        // tv-run-092's silent first play: LG's last leased connect at 333.563569, no start.
        let silent = 333.563569;
        assert!(!fallback_due(silent, silent + 2.3, true), "the module's restart window");
        assert!(fallback_due(silent, silent + 2.41, true), "then the fallback, under 3 s");
        assert!(fallback_due(silent, silent + 0.61, false), "without the module at once");
        // The module's restart of that play (tv-run-092's lines, then a restart's own lines).
        let restarted = [
            "<6>[  333.509070] aud_imc      NOT (01478:01478) aud1                     1238:  322.288322]          mod_arc 0x604b75b0 ERR                _ArcCmd_Start. 417: ARC START Error - ARC is already Running. 2",
            "<6>[  333.509696] aud_imc      NOT (01478:01478) aud1                     1238:  322.288911]          irq_out 0x604ab568 NOT                 do_underflow. 344: (ignored:  0)      earc: underflow..",
            "<6>[  333.563569] alsa_sndout  NOT (01780:01780) _earc_connect_output     2715: done. should_connect 1 earc_codec_type 7 mixing 0 encoderOutput BYPASS(5) arc_bypass 1",
            "<6>[  334.070000] earc_route: arc_restart: lease 1: closing LG's eARC output (4 connections, off 1200 ms, mute 0)",
            "<6>[  335.290000] aud_imc      NOT (01478:01478) aud1                     1238:  324.1]          irq_out 0x604b75b0 NOT                  irqout_init. 800: start earc",
            "<6>[  335.291000] aud_imc      NOT (01478:01478) aud1                     1238:  324.1]          mod_arc 0x604b75b0 ERR                _ArcCmd_Start. 417: ARC START Error - ARC is already Running. 2",
            "<6>[  335.292000] aud_imc      NOT (01478:01478) aud1                     1238:  324.1]          irq_out 0x604ab568 NOT                 do_underflow. 344: (ignored: 60)      earc: underflow..",
            "<6>[  335.293000] alsa_sndout  NOT (01780:01780) _earc_connect_output     2715: done. should_connect 1 earc_codec_type 1 mixing 0 encoderOutput BYPASS(5) arc_bypass 1",
            "<6>[  335.300000] earc_route: arc_restart: LG's eARC output reopened for lease 1: 4 connections replayed, 4 leased connects, 1230 ms",
        ];
        assert_eq!(judge(&restarted, 333.0, false), Verdict::Fine(super::STARTED));
        // No restart (an old module, arc_restart unavailable): starved from LG's connect on.
        assert_eq!(judge(&restarted[..3], 333.0, false), Verdict::Starved(super::NO_START, silent));
    }

    /// 2026-12-06 10:12, 0.12.96 + module 3f371717 (tv-logs-0806/dmesg-1013.log): the app's first-play
    /// toggle at 127.45 (TV speaker 127.467-128.59) reopened LG's eARC output under the lease. LG
    /// started it (`start earc` 128.6329, `earc: fs 192000, in_ch 8`), every connect took the leased
    /// bypass, and its summary underflow plus the `already Running` after the start were read as
    /// `STILL BROKEN` (events line 388). The lines exactly as dmesg has them.
    const TOGGLE_096: &[&str] = &[
        "[  128.632892] aud_imc      NOT (01478:01478) aud1                     1238:  117.412411]          irq_out 0x604b75b0 NOT                  irqout_init. 800: start earc",
        "[  128.633371] aud_imc      NOT (01478:01478) aud1                     1238:  117.412955]          mod_arc 0x604b75b0 ERR                _ArcCmd_Start. 417: ARC START Error - ARC is already Running. 2",
        "[  128.633766] aud_imc      NOT (01478:01478) aud1                     1238:  117.413322]          irq_out 0x604ab2a0 NOT                 do_underflow. 344: (ignored:106)      earc: underflow..",
        "[  128.633785] alsa_sndout  NOT (01780:01780) _earc_connect_output     2715: done. should_connect 1 earc_codec_type 1 mixing 0 encoderOutput BYPASS(5) arc_bypass 1",
        "[  128.636820] aud_imc      NOT (01478:01478) aud1                     1238:  117.416355]          mod_arc 0x604b75b0 ERR                _ArcCmd_Start. 417: ARC START Error - ARC is already Running. 2",
        "[  128.637207] alsa_sndout  NOT (01780:01780) _earc_connect_output     2715: done. should_connect 1 earc_codec_type 1 mixing 0 encoderOutput BYPASS(5) arc_bypass 1",
        "[  128.656336] alsa_sndout  NOT (01780:01780) _earc_connect_output     2715: done. should_connect 1 earc_codec_type 1 mixing 0 encoderOutput BYPASS(5) arc_bypass 1",
        "[  128.669446] aud_imc      NOT (01478:01478) aud1                     1238:  117.449000]          mod_arc 0x604b75b0 ERR                _ArcCmd_Start. 417: ARC START Error - ARC is already Running. 2",
        "[  128.669702] alsa_sndout  NOT (01780:01780) _earc_connect_output     2715: done. should_connect 1 earc_codec_type 1 mixing 0 encoderOutput BYPASS(5) arc_bypass 1",
        "[  128.695411] aud_imc      NOT (01478:01478) aud1                     1238:  117.474944]          irq_out 0x604b75b0 NOT                  irqout_init. 800: start earc",
        "[  128.697794] aud_imc      NOT (01478:01478) aud1                     1238:  117.477200]          mod_arc 0x604b75b0 ERR                _ArcCmd_Start. 417: ARC START Error - ARC is already Running. 2",
        "[  135.890383] nj-earc-probe-3220",
    ];
    /// The same boot's leave-HBR toggle after the stop (146.42; the lease was released): LG's
    /// unleased branch, as it must be.
    const LEAVE_096: &[&str] = &[
        "[  149.266243] aud_imc      NOT (01478:01478) aud1                     1238:  138.045777]          irq_out 0x604b75b0 NOT                  irqout_init. 800: start earc",
        "[  149.430103] aud_imc      NOT (01478:01478) aud1                     1238:  138.209644]          irq_out 0x604ab568 NOT                 do_underflow. 344: (ignored: 43)      earc: underflow..",
        "[  149.430496] alsa_sndout  NOT (01780:01780) _earc_connect_output     2715: done. should_connect 1 earc_codec_type 7 mixing 1 encoderOutput MAT(6) arc_bypass 0",
    ];

    #[test]
    fn the_0_12_96_toggle_that_restarted_the_output_is_fine_not_still_broken() {
        use super::{last_connect_bypass, needs_reassert, parse_probe};
        let reply = format!("135.95\n{}\n", TOGGLE_096.join("\n"));
        let (now, lines) = parse_probe(&reply).unwrap();
        assert_eq!(now, 135.890383);
        // verify(): toggled at ~127.0 (the script's first luna call), t0 half a second earlier.
        let t0 = 126.5;
        let verdict = judge(&lines, t0, false);
        assert_eq!(verdict, Verdict::Fine(super::STARTED));
        assert_eq!(super::after_toggle(&verdict), "fine (LG started the eARC output for the lease)");
        assert_eq!(last_connect_bypass(&lines, t0), Some(true));
        assert!(!needs_reassert(Some(true), Some(2), Some(2)), "leased bypass, the module holds our lease");
        // The leave toggle's connect is LG's unleased branch: no bypass. With our lease still held
        // that would call for re-taking it; with the lease released (as at 146.42) it is expected.
        assert_eq!(last_connect_bypass(LEAVE_096, 148.0), Some(false));
        assert!(needs_reassert(Some(false), Some(0), Some(2)), "lease held by the app, LG connected without it");
        assert!(!needs_reassert(Some(false), Some(0), None), "no lease held: MAT(6) arc_bypass 0 is right");
        assert!(needs_reassert(Some(true), Some(1), Some(2)), "the module's lease is not ours");
        assert!(!needs_reassert(None, None, Some(2)), "nothing to judge");
    }

    #[test]
    fn lg_mixing_instead_of_bypassing_asks_for_a_reconnect() {
        assert_eq!(judge(MIXING, 460.0, false), Verdict::Reconnect("LG connected eARC without bypass (mixing)"));
    }

    /// 0.12.92, first play of the boot (tv-run-092.log): LG ran the FULL leased connect twice
    /// (`connectDev:eren0(70000)`, `BYPASS(5) mixing 0`), its transmitter was not started again (no
    /// `start earc`) and the play was silent. A full connect is no cure.
    #[test]
    fn a_full_leased_connect_onto_a_running_output_still_asks_for_a_reconnect() {
        let lines = [
            "[  333.509070] aud_imc      NOT (01478:01478) aud1                     1238:  322.288322]          mod_arc 0x604b75b0 ERR                _ArcCmd_Start. 417: ARC START Error - ARC is already Running. 2",
            "[  333.509696] aud_imc      NOT (01478:01478) aud1                     1238:  322.288911]          irq_out 0x604ab568 NOT                 do_underflow. 344: (ignored:  0)      earc: underflow..",
            "[  333.509781] aud_master   NOT (01780:01780) AUDIO_ConnectOutputIndex 1750: connectDev:eren0(70000), output:3, SE:0, DAP:0, VX:0, AISE:0",
            "[  333.509791] alsa_sndout  NOT (01780:01780) _earc_connect_output     2715: done. should_connect 1 earc_codec_type 1 mixing 0 encoderOutput BYPASS(5) arc_bypass 1",
            "[  333.562658] aud_imc      NOT (01478:01478) aud1                     1238:  322.341911]          mod_arc 0x604b75b0 ERR                _ArcCmd_Start. 417: ARC START Error - ARC is already Running. 2",
            "[  333.563559] aud_master   NOT (01780:01780) AUDIO_ConnectOutputIndex 1750: connectDev:eren0(70000), output:3, SE:0, DAP:0, VX:0, AISE:0",
            "[  333.563569] alsa_sndout  NOT (01780:01780) _earc_connect_output     2715: done. should_connect 1 earc_codec_type 7 mixing 0 encoderOutput BYPASS(5) arc_bypass 1",
        ];
        assert_eq!(judge(&lines, 333.0, false), Verdict::Starved(super::NO_START, 333.563569));
    }

    #[test]
    fn lines_from_before_the_lease_are_ignored() {
        assert_eq!(judge(SILENT_FIRST, 70.0, false), Verdict::Fine(super::NOTHING_YET));
        assert_eq!(judge(MIXING, 461.0, false), Verdict::Fine(super::NOTHING_YET));
        assert_eq!(judge(&["no stamp: earc: underflow", "[garbage] earc: underflow"], 0.0, false), Verdict::Fine(super::NOTHING_YET));
    }

    /// After a suspend, /proc/uptime runs ahead of the printk clock by the time asleep: the marker's
    /// stamp, not the uptime, is "now", so the lease's lines are still judged.
    #[test]
    fn now_comes_from_the_kernel_log_so_a_suspend_does_not_hide_the_lines() {
        let reply = "4123.45\n\
            [  333.509696] aud_imc NOT (01478:01478) aud1 irq_out 0x604ab568 NOT do_underflow. 344: (ignored:  0)      earc: underflow..\n\
            [  333.563569] alsa_sndout NOT (01780:01780) _earc_connect_output 2715: done. should_connect 1 earc_codec_type 7 mixing 0 encoderOutput BYPASS(5) arc_bypass 1\n\
            [  338.200000] nj-earc-probe-1234\n\
            lease:1\n";
        let (now, lines) = parse_probe(reply).unwrap();
        assert_eq!(now, 338.2, "the marker's stamp, not the uptime (3785 s of suspend)");
        assert_eq!(lines.len(), 3, "the marker is not a log line to judge");
        // A look 5 s after the lease: t0 = now - 5 - 0.5.
        assert_eq!(judge(&lines, now - 5.5, false), Verdict::Starved(super::NO_START, 333.563569));
        // With the uptime as "now" the same lines would all fall before t0.
        assert_eq!(judge(&lines, 4123.45 - 5.5, false), Verdict::Fine(super::NOTHING_YET));
        // No marker (kmsg not writable): the uptime is the fallback.
        assert_eq!(parse_probe("12.5\n[ 1.0] a\n").unwrap().0, 12.5);
    }

    #[test]
    fn the_probe_reply_is_uptime_then_log_lines() {
        let (up, lines) = parse_probe("123.45\n[ 1.0] a\n[ 2.0] b\n").unwrap();
        assert_eq!((up, lines.len()), (123.45, 2));
        assert!(parse_probe("").is_none());
        assert!(parse_probe("Homebrew Channel: Denied\n").is_none());
    }

    #[test]
    fn a_taken_lease_is_checked_and_a_released_one_reconnects() {
        assert_eq!(plan(true, false), Some(Job::Check));
        assert_eq!(plan(true, true), Some(Job::Check), "a reload that re-takes the lease is HBR again");
        assert_eq!(plan(false, true), Some(Job::Leave));
        assert_eq!(plan(false, false), None, "no lease before or after: nothing to do");
    }

    /// The silent plays of 2026-12-05 21:08 and 21:15 (ADEC 0 with the lease on index 1): LG's
    /// leased connect forced bypass but kept mixing, and the 21:15 one never logged an underflow.
    const LEASE_ON_THE_OTHER_DECODER: &[&str] = &[
        "[  171.849127] aud_master   ERR (01780:01780) _AUDIO_ConnectOutput_CheckParams  395: index(1) is not main index(0) nor defualt PCM index(15)",
        "[  171.849137] alsa_sndout  NOT (01780:01780) _earc_connect_output     2715: done. should_connect 1 earc_codec_type 7 mixing 1 encoderOutput BYPASS(5) arc_bypass 1",
        "[  171.870693] alsa_sndout  NOT (01780:01780) _earc_connect_output     2715: done. should_connect 1 earc_codec_type 7 mixing 1 encoderOutput BYPASS(5) arc_bypass 1",
    ];

    #[test]
    fn a_leased_connect_that_kept_mixing_asks_for_a_reconnect() {
        assert_eq!(
            judge(LEASE_ON_THE_OTHER_DECODER, 171.0, false),
            Verdict::Reconnect("LG's leased eARC connect kept mixing (lease on another decoder)")
        );
        // After the move and the toggle LG connects for the right decoder: mixing 0, left alone.
        let mut lines = LEASE_ON_THE_OTHER_DECODER.to_vec();
        lines.push("[  173.900000] alsa_sndout  NOT (01780:01780) _earc_connect_output     2715: done. should_connect 1 earc_codec_type 7 mixing 0 encoderOutput BYPASS(5) arc_bypass 1");
        lines.push("[  173.901000] aud_imc      NOT (01478:01478) aud1  1238:  162.7]  irq_out 0x604b75b0 NOT  irqout_init. 800: start earc");
        assert_eq!(judge(&lines, 171.0, false), Verdict::Fine(super::STARTED));
        // The pre-lease connect of an earlier play does not count.
        assert_eq!(judge(LEASE_ON_THE_OTHER_DECODER, 172.0, false), Verdict::Fine(super::NOTHING_YET));
    }

    /// Process-global toggle state; the tests that touch it take this lock.
    static TOGGLE_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn a_playback_start_holds_the_leave_toggle_back() {
        let _g = TOGGLE_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let generation = super::GENERATION.load(std::sync::atomic::Ordering::Acquire);
        let start = super::PlayStart::begin();
        assert!(!super::start_toggle(generation, true), "a start is reading Sound Out / taking its lease");
        assert!(super::start_toggle(generation, false), "a leased check is not held back");
        super::toggle().running = false;
        drop(start);
        assert!(super::start_toggle(generation, true), "the start decided without a lease: leave");
        super::toggle().running = false;
        assert!(!super::start_toggle(generation.wrapping_sub(1), true), "a job for an older lease state");
    }

    #[test]
    fn a_start_waits_for_a_running_toggle_and_reads_its_speaker_as_transient() {
        let _g = TOGGLE_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        assert!(!super::wait_for_toggle(), "nothing running: no wait");
        super::toggle().running = true;
        let t = std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(200));
            super::toggle().running = false;
        });
        let started = std::time::Instant::now();
        assert!(!super::wait_for_toggle(), "the toggle finished within the wait");
        assert!(started.elapsed() >= std::time::Duration::from_millis(200));
        t.join().unwrap();
        assert!(super::transient_speaker("tv_speaker", true));
        assert!(!super::transient_speaker("tv_speaker", false), "the owner's own choice");
        assert!(!super::transient_speaker("external_arc", true));
    }

    /// 2026-12-05, 0.12.92, one boot (kernel log of that session). Back at 373.06 ended the first play's lease;
    /// the app's leave-HBR toggle turned eARC off and on and LG started its output on the unleased
    /// route (`start earc` 378.48, `MAT(6) arc_bypass 0` 378.65). The replay's lease (Load 391.88,
    /// decoder 0, lease index 0, mixing cleared) connected with bypass but found the output running:
    /// no `start earc`, underflow, silence.
    const REPLAY_AFTER_LEAVE_TOGGLE: &[&str] = &[
        "<6>[  377.437640] audio        INF (01780:01780) MIXED_IP_AUDIO_SetEarcOnOff 1979: eARC On/Off : 0",
        "<6>[  378.482192] aud_imc      NOT (01478:01478) aud1                     1238:  367.261444]          irq_out 0x604b75b0 NOT                  irqout_init. 800: start earc",
        "<6>[  378.654097] alsa_sndout  NOT (01780:01780) _earc_connect_output     2715: done. should_connect 1 earc_codec_type 7 mixing 1 encoderOutput MAT(6) arc_bypass 0",
        "<6>[  391.884846] media_event  NOT (07698:08586) gst_lx_adec_set_property 3293: <lxaudiodec> Set audio index(resource-info) to 0",
        "<6>[  392.288253] aud_imc      NOT (01478:01478) aud1                     1238:  381.067388]          mod_arc 0x604b75b0 ERR                _ArcCmd_Start. 417: ARC START Error - ARC is already Running. 2",
        "<6>[  392.288614] aud_imc      NOT (01478:01478) aud1                     1238:  381.067855]          irq_out 0x604ab568 NOT                 do_underflow. 344: (ignored: 41)      earc: underflow..",
        "<6>[  392.303735] alsa_sndout  NOT (01780:01780) _earc_connect_output     2715: done. should_connect 1 earc_codec_type 1 mixing 0 encoderOutput BYPASS(5) arc_bypass 1",
        "<6>[  392.317865] alsa_sndout  NOT (01780:01780) _earc_connect_output     2715: done. should_connect 1 earc_codec_type 7 mixing 0 encoderOutput BYPASS(5) arc_bypass 1",
        "<6>[  392.356744] alsa_sndout  NOT (01780:01780) _earc_connect_output     2715: done. should_connect 1 earc_codec_type 7 mixing 0 encoderOutput BYPASS(5) arc_bypass 1",
    ];

    #[test]
    fn the_replay_after_the_leave_toggle_is_starved_and_the_unleased_start_does_not_count() {
        assert_eq!(judge(REPLAY_AFTER_LEAVE_TOGGLE, 391.38, false), Verdict::Starved(super::NO_START, 392.356744));
        // Even read from before the leave toggle, LG's `start earc` for the unleased route is 14 s
        // before the leased connect: it is not a start for this lease.
        assert_eq!(judge(REPLAY_AFTER_LEAVE_TOGGLE, 377.0, false), Verdict::Starved(super::NO_START, 392.356744));
    }

    /// The same boot's first play: lease moved to decoder 0 before LG's connect (mixing 0), output
    /// already running from boot (underflow 333.51, no `start earc`), then the lease-moved toggle
    /// (TV speaker 339.11, back 341.35): `start earc` 341.39 and sound.
    const FIRST_PLAY_AND_ITS_TOGGLE: &[&str] = &[
        "<6>[  333.509696] aud_imc      NOT (01478:01478) aud1                     1238:  322.288911]          irq_out 0x604ab568 NOT                 do_underflow. 344: (ignored:  0)      earc: underflow..",
        "<6>[  333.563569] alsa_sndout  NOT (01780:01780) _earc_connect_output     2715: done. should_connect 1 earc_codec_type 7 mixing 0 encoderOutput BYPASS(5) arc_bypass 1",
        "<6>[  341.349536] aud_imc      NOT (01478:01478) aud1                     1238:  330.128777]          irq_out 0x604ab568 NOT                 do_underflow. 344: (ignored:409)      earc: underflow..",
        "<6>[  341.383669] alsa_sndout  NOT (01780:01780) _earc_connect_output     2715: done. should_connect 1 earc_codec_type 7 mixing 0 encoderOutput BYPASS(5) arc_bypass 1",
        "<6>[  341.387804] aud_imc      NOT (01478:01478) aud1                     1238:  330.167088]          irq_out 0x604b75b0 NOT                  irqout_init. 800: start earc",
    ];

    #[test]
    fn the_after_toggle_look_tells_a_started_output_from_a_starved_one() {
        // The lease-moved check at ~334.8 saw the first two lines only.
        assert_eq!(judge(&FIRST_PLAY_AND_ITS_TOGGLE[..2], 332.9, false), Verdict::Starved(super::NO_START, 333.563569));
        // After the toggle (started ~339.0): LG's leased start, the underflow summary before it ignored.
        let after = super::after_toggle(&judge(FIRST_PLAY_AND_ITS_TOGGLE, 338.5, false));
        assert_eq!(after, "fine (LG started the eARC output for the lease)");
        assert_eq!(
            super::after_toggle(&judge(REPLAY_AFTER_LEAVE_TOGGLE, 391.38, false)),
            "STILL BROKEN (LG's leased eARC connect has no `start earc`); no further toggle"
        );
    }

    #[test]
    fn a_stop_in_the_foreground_parks_the_leave_toggle_until_the_app_leaves() {
        use std::sync::atomic::{AtomicBool, AtomicU32};
        let (foreground, pending) = (AtomicBool::new(true), AtomicU32::new(0));
        // Back at 373.06 with the app in front: parked, so the replay at 391.88 finds LG's eARC
        // output idle instead of started on the unleased route.
        assert!(super::park(&foreground, &pending, 7));
        // Home later: the background edge takes it (and only once).
        assert_eq!(super::take_parked(&foreground, &pending), Some(7));
        assert_eq!(super::take_parked(&foreground, &pending), None);
    }

    #[test]
    fn a_lease_that_ends_in_the_background_toggles_at_once() {
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
        let (foreground, pending) = (AtomicBool::new(true), AtomicU32::new(0));
        // Home mid-play (21:48:58): the background edge comes first with nothing parked, then the
        // suspend releases the lease and its leave job must toggle now (HBO Max is next).
        assert_eq!(super::take_parked(&foreground, &pending), None);
        assert!(!super::park(&foreground, &pending, 8));
        assert_eq!(pending.load(Ordering::Acquire), 0);
    }

    /// A seek on TrueHD reloads: release, then a lease again within LEAVE_GRACE while LG's output
    /// keeps running. When this lease's check had seen LG start the output, the reload's connect
    /// without a start is no silence (judged with `reload`); otherwise it is judged as a fresh lease.
    #[test]
    fn a_reload_of_a_started_lease_is_left_alone_and_one_of_a_silent_lease_is_not() {
        const SEEK: &[&str] = &[
            "<6>[ 1200.300000] aud_imc      NOT (01478:01478) aud1  1238:  1189.1]  mod_arc 0x604b75b0 ERR  _ArcCmd_Start. 417: ARC START Error - ARC is already Running. 2",
            "<6>[ 1200.310000] aud_imc      NOT (01478:01478) aud1  1238:  1189.1]  irq_out 0x604ab568 NOT  do_underflow. 344: (ignored:  3)      earc: underflow..",
            "<6>[ 1200.330000] alsa_sndout  NOT (01780:01780) _earc_connect_output     2715: done. should_connect 1 earc_codec_type 7 mixing 0 encoderOutput BYPASS(5) arc_bypass 1",
        ];
        assert_eq!(judge(SEEK, 1199.5, true), Verdict::Fine(super::RELOAD_RUNNING));
        assert_eq!(judge(SEEK, 1199.5, false), Verdict::Starved(super::NO_START, 1200.33), "a fresh lease");
        // The real starved replay of 2026-12-05 (35 s of silence) is a fresh lease.
        assert_eq!(judge(REPLAY_AFTER_LEAVE_TOGGLE, 391.38, false), Verdict::Starved(super::NO_START, 392.356744));
    }

    #[test]
    fn a_lease_taken_again_right_after_a_release_is_a_reload() {
        let _g = TOGGLE_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        super::lease_changed(true, false);
        super::lease_changed(false, true); // seek: teardown releases
        let at = *super::RELEASED_AT.lock().unwrap();
        assert!(at.is_some_and(|at| at.elapsed() < super::LEAVE_GRACE), "the release is remembered");
        assert!(super::released_lease(false, true));
        assert!(!super::released_lease(true, true), "a reload that re-takes it is not an end");
        assert!(!super::released_lease(false, false));
    }

    /// TrueHD -> AC-3 track switch in the foreground: the AC-3 Load decides without a lease after the
    /// TrueHD lease ended, so the leave toggle runs now (LG would keep the leased 8 ch link for the
    /// AC-3 bursts); Back to the browser with no Load after it parks the toggle.
    #[test]
    fn a_track_switch_to_ac3_toggles_now_and_a_stop_parks() {
        let _g = TOGGLE_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        use super::{leave_action, unleased_start_since, LeaveAction};
        super::lease_changed(true, false); // TrueHD plays on HBR
        super::lease_changed(false, true); // engine::teardown for the switch: the lease LG used ends
        let switch = super::GENERATION.load(std::sync::atomic::Ordering::Acquire);
        assert!(!unleased_start_since(switch), "nothing has started yet");
        drop(super::PlayStart::begin()); // the AC-3 Load: start_bufferfeed decides, no lease taken
        assert!(unleased_start_since(switch));
        assert_eq!(leave_action(true, unleased_start_since(switch)), LeaveAction::Now, "in the foreground");
        assert!(super::start_toggle(switch, true), "and nothing holds it back");
        super::toggle().running = false;
        // Back to the browser after a TrueHD play: no Load follows.
        super::lease_changed(true, false);
        super::lease_changed(false, true);
        let stop = super::GENERATION.load(std::sync::atomic::Ordering::Acquire);
        assert!(!unleased_start_since(stop));
        assert_eq!(leave_action(true, unleased_start_since(stop)), LeaveAction::Park);
        // Home instead: the app is in the background, toggle now.
        assert_eq!(leave_action(false, false), LeaveAction::Now);
    }

    #[test]
    fn a_quit_hands_a_parked_or_waiting_leave_toggle_to_root() {
        assert_eq!(super::quit_handoff(7, 0), Some(7), "parked by a stop in the foreground");
        assert_eq!(super::quit_handoff(0, 8), Some(8), "the quit's own stop: its leave job is still waiting");
        assert_eq!(super::quit_handoff(0, 0), None, "nothing to do");
        let _g = TOGGLE_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        super::lease_changed(true, false);
        super::lease_changed(false, true); // shutdown's stop_bufferfeed ends the lease
        let g = super::GENERATION.load(std::sync::atomic::Ordering::Acquire);
        assert_eq!(super::LEAVE_PENDING.load(std::sync::atomic::Ordering::Acquire), g);
        super::on_quit(); // host: applies() is false, so nothing is executed
        assert_eq!(super::LEAVE_PENDING.load(std::sync::atomic::Ordering::Acquire), 0, "taken by the quit");
    }

    /// The handed-off command returns at once and the detached run toggles after it, but only
    /// while no lease is held.
    #[cfg(unix)]
    #[test]
    fn the_quit_handoff_returns_at_once_and_toggles_later() {
        for shell in script::shells() {
            for (lease, toggles) in [("0", true), ("2", false)] {
                let b = script::Bench::new(&format!("handoff{lease}"));
                let param = b.dir.join("lease");
                std::fs::write(&param, lease).unwrap();
                let command = super::handoff_command(&b.script(), &param.display().to_string(), 1);
                let started = std::time::Instant::now();
                let out = b.run_command(&shell, &command);
                assert!(out.contains("handed off"), "{shell:?}: {out}");
                assert!(started.elapsed() < std::time::Duration::from_millis(900), "{shell:?}: the exec does not wait");
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while !b.state().join("log").exists() && std::time::Instant::now() < deadline {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                if toggles {
                    while !std::fs::read_to_string(b.state().join("log")).unwrap_or_default().contains("done")
                        && std::time::Instant::now() < deadline
                    {
                        std::thread::sleep(std::time::Duration::from_millis(100));
                    }
                    let log = std::fs::read_to_string(b.state().join("log")).unwrap_or_default();
                    assert!(log.contains("[leave-hbr] done"), "{shell:?}: {log}");
                } else {
                    std::thread::sleep(std::time::Duration::from_millis(1500));
                    assert!(!b.dir.join("calls").exists(), "{shell:?}: a lease is held: no toggle");
                }
            }
        }
    }

    #[test]
    fn a_replay_makes_a_parked_leave_toggle_stale() {
        let _g = TOGGLE_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        super::lease_changed(true, false); // first play
        super::lease_changed(false, true); // Back: a lease LG used ended
        let parked = super::GENERATION.load(std::sync::atomic::Ordering::Acquire);
        super::lease_changed(true, false); // the replay's lease
        assert!(!super::start_toggle(parked, true), "Home after the replay must not toggle under its lease");
    }

    #[test]
    fn the_root_script_keeps_its_guards() {
        let s = super::SCRIPT;
        for guard in [
            "/media/developer/earc_route.noreconnect",
            "[ \"$cur\" = external_arc ]",
            "/var/run/earc-reconnect",
            "mkdir -m 700",
            "[ -L \"$1\" ] && return 1",
            "-lt 20",
            "kill -0 \"$pid\"",
            "case $n in '' | *[!0-9]*) n= ;; esac",
        ] {
            assert!(s.contains(guard), "earc-reconnect.sh lost {guard:?}");
        }
        assert!(!s.contains("/tmp/"), "no root state in world-writable /tmp");
    }

    #[test]
    fn a_stale_lock_file_never_turns_the_owners_tv_speaker_into_external_arc() {
        let _g = TOGGLE_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        // Whatever the filesystem holds, only this app's running toggle counts.
        assert!(!super::toggle().running);
        assert!(!super::wait_for_toggle(), "no own toggle: no wait, whatever lock exists elsewhere");
        assert!(!super::transient_speaker("tv_speaker", super::wait_for_toggle()));
    }

    /// The root script on the host, under every POSIX shell available (`sh`, `dash`), with a stub
    /// `luna-send` holding the output in a file and the state paths moved into a temp directory.
    #[cfg(unix)]
    mod script {
        use std::path::{Path, PathBuf};
        use std::process::Command;

        pub(super) struct Bench {
            pub dir: PathBuf,
        }

        const STUB: &str = r#"#!/bin/sh
# luna-send -n 1 -w MS URI PAYLOAD
uri=$5 payload=$6
case $uri in
*getSoundOutput) printf '{"returnValue":true,"soundOutput":"%s"}\n' "$(cat "$STUB_DIR/output")" ;;
*changeSoundOutput | *setSystemSettings)
    o=$(echo "$payload" | sed 's/.*[Oo]utput"[^"]*"\([a-z_]*\)".*/\1/')
    [ -e "$STUB_DIR/refuse-$o" ] || echo "$o" >"$STUB_DIR/output"
    echo "$o" >>"$STUB_DIR/calls"
    [ -e "$STUB_DIR/kill-on-$o" ] && { rm -f "$STUB_DIR/kill-on-$o"; kill -TERM "$PPID"; }
    ;;
esac
exit 0
"#;

        impl Bench {
            pub fn new(name: &str) -> Self {
                let dir = std::env::temp_dir().join(format!("nj-earc-script-{name}-{}", std::process::id()));
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::create_dir_all(dir.join("bin")).unwrap();
                let stub = dir.join("bin/luna-send");
                std::fs::write(&stub, STUB).unwrap();
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
                let bench = Bench { dir };
                bench.set_output("external_arc");
                bench
            }
            pub fn state(&self) -> PathBuf {
                self.dir.join("state")
            }
            pub fn set_output(&self, o: &str) {
                std::fs::write(self.dir.join("output"), o).unwrap();
            }
            pub fn output(&self) -> String {
                std::fs::read_to_string(self.dir.join("output")).unwrap().trim().to_string()
            }
            pub fn touch(&self, name: &str) {
                std::fs::write(self.dir.join(name), b"").unwrap();
            }
            pub fn script(&self) -> String {
                super::super::SCRIPT
                    .replace("/var/run/earc-reconnect", &self.state().display().to_string())
                    .replace("/media/developer/.earc-reconnect", &self.dir.join("state2").display().to_string())
                    .replace("/media/developer/earc_route.noreconnect", &self.dir.join("off").display().to_string())
                    .replace("cut -d' ' -f1 /proc/uptime", "date +%s")
                    // Shorter bounds, so a run LG never answers takes seconds, not half a minute.
                    .replace("DEADLINE=$((START + 25))", "DEADLINE=$((START + 3))")
                    .replace("$((DEADLINE + 8))", "$((DEADLINE + 2))")
            }
            /// Runs the script under `shell` with `NJ_REASON=reason`; its stdout.
            pub fn run(&self, shell: &Path, reason: &str) -> String {
                self.run_with(shell, &self.script(), Some(reason))
            }
            /// Runs `command` under `shell` as the root exec would; its stdout.
            pub fn run_command(&self, shell: &Path, command: &str) -> String {
                self.run_with(shell, command, None)
            }
            fn run_with(&self, shell: &Path, command: &str, reason: Option<&str>) -> String {
                let path = format!("{}:{}", self.dir.join("bin").display(), std::env::var("PATH").unwrap_or_default());
                let mut c = Command::new(shell);
                c.arg("-c").arg(command).env("PATH", path).env("STUB_DIR", &self.dir).env_remove("NJ_REASON");
                if let Some(reason) = reason {
                    c.env("NJ_REASON", reason);
                }
                let out = c.output().unwrap();
                String::from_utf8_lossy(&out.stdout).into_owned()
            }
        }

        impl Drop for Bench {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }

        /// The POSIX shells to run the script under.
        pub(super) fn shells() -> Vec<PathBuf> {
            ["/bin/sh", "/bin/dash", "/usr/bin/dash"].iter().map(PathBuf::from).filter(|p| p.exists()).collect()
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_script_toggles_and_restores_external_arc() {
        for shell in script::shells() {
            let b = script::Bench::new("toggle");
            let out = b.run(&shell, "first-play");
            assert!(out.contains("reconnect: done: tv_speaker -> external_arc"), "{shell:?}: {out}");
            assert_eq!(b.output(), "external_arc");
            assert!(!b.state().join("moved").exists() && !b.state().join("lock").exists());
            // The same reason again within 20 s: rate-limited.
            assert!(b.run(&shell, "first-play").contains("skip: the last first-play reconnect"), "{shell:?}");
            // Not external_arc: the owner's choice is left alone.
            b.set_output("tv_speaker");
            assert!(b.run(&shell, "leave-hbr").contains("skip: sound output is 'tv_speaker'"), "{shell:?}");
            assert_eq!(b.output(), "tv_speaker");
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_script_keeps_its_state_private_and_reads_only_numbers() {
        use std::os::unix::fs::PermissionsExt as _;
        for shell in script::shells() {
            let b = script::Bench::new("private");
            std::fs::create_dir(b.state()).unwrap();
            std::fs::set_permissions(b.state(), std::fs::Permissions::from_mode(0o700)).unwrap();
            // A planted stamp that would run a command under bash arithmetic.
            let pwned = b.dir.join("pwned");
            std::fs::write(b.state().join("last-first-play"), format!("a[$(touch {})]", pwned.display())).unwrap();
            let out = b.run(&shell, "first-play");
            assert!(out.contains("done"), "{shell:?}: a non-number stamp counts as none: {out}");
            assert!(!pwned.exists(), "{shell:?}: file content never reaches arithmetic");
            let mode = std::fs::metadata(b.state()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
            // A world-writable or symlinked state directory is refused, and nothing toggles.
            let b = script::Bench::new("symlink");
            std::os::unix::fs::symlink(&b.dir, b.state()).unwrap();
            std::fs::create_dir(b.dir.join("state2")).unwrap();
            std::fs::set_permissions(b.dir.join("state2"), std::fs::Permissions::from_mode(0o777)).unwrap();
            let out = b.run(&shell, "first-play");
            assert!(out.contains("skip: no private state directory"), "{shell:?}: {out}");
            assert!(!std::fs::read_to_string(b.dir.join("calls")).is_ok_and(|c| !c.is_empty()), "{shell:?}: no toggle");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_run_stopped_between_the_two_switches_puts_external_arc_back() {
        use std::os::unix::fs::PermissionsExt as _;
        for shell in script::shells() {
            // SIGTERM right after LG switched to the TV speaker: the exit trap switches back.
            let b = script::Bench::new("term");
            b.touch("kill-on-tv_speaker");
            let out = b.run(&shell, "first-play");
            assert!(out.contains("restored external_arc on exit"), "{shell:?}: {out}");
            assert_eq!(b.output(), "external_arc", "{shell:?}");
            assert!(!b.state().join("moved").exists(), "{shell:?}");
            // LG never goes back to external_arc: FAILED, and the marker stays for a later restore.
            let b = script::Bench::new("refuse");
            b.touch("refuse-external_arc");
            let out = b.run(&shell, "first-play");
            assert!(out.contains("FAILED"), "{shell:?}: {out}");
            assert_eq!(b.output(), "tv_speaker");
            assert!(b.state().join("moved").exists(), "{shell:?}");
            std::fs::remove_file(b.dir.join("refuse-external_arc")).unwrap();
            assert!(b.run(&shell, "restore").contains("restored: tv_speaker -> external_arc"), "{shell:?}");
            assert_eq!(b.output(), "external_arc");
            // A SIGKILLed run (no trap at all) left tv_speaker and its marker: restore mode fixes it.
            let b = script::Bench::new("kill");
            std::fs::create_dir(b.state()).unwrap();
            std::fs::set_permissions(b.state(), std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::write(b.state().join("moved"), b"").unwrap();
            b.set_output("tv_speaker");
            assert!(b.run(&shell, "restore").contains("restored"), "{shell:?}");
            assert_eq!(b.output(), "external_arc");
            // No marker: the TV speaker is the owner's choice and stays.
            b.set_output("tv_speaker");
            assert!(b.run(&shell, "restore").contains("restore: no toggle left the output"), "{shell:?}");
            assert_eq!(b.output(), "tv_speaker");
        }
    }

    #[test]
    fn a_toggle_that_may_have_left_the_tv_speaker_is_restored() {
        use super::{needs_restore, restore_settled};
        assert!(!needs_restore(&Ok("reconnect: done: tv_speaker -> external_arc\n".into()), false));
        assert!(!needs_restore(&Ok("reconnect: skip: off switch\n".into()), false));
        assert!(needs_restore(&Ok("reconnect: FAILED: sound output left at 'tv_speaker'\n".into()), false));
        assert!(needs_restore(&Err("Homebrew Channel did not answer".into()), false), "killed or timed out");
        assert!(needs_restore(&Ok("reconnect: done: tv_speaker -> external_arc\n".into()), true), "the app reads tv_speaker after it");
        assert!(restore_settled(&Ok("reconnect: restored: tv_speaker -> external_arc\n".into())));
        assert!(restore_settled(&Ok("reconnect: restore: no toggle left the output\n".into())));
        assert!(!restore_settled(&Ok("reconnect: skip: another reconnect is running\n".into())), "try again");
        assert!(!restore_settled(&Err("Homebrew Channel did not answer".into())));
    }

    #[cfg(unix)]
    #[test]
    fn a_lock_from_a_killed_run_is_taken_over_and_a_live_one_is_respected() {
        let now = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        for shell in script::shells() {
            let b = script::Bench::new("lock");
            std::fs::create_dir_all(b.state().join("lock")).unwrap();
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(b.state(), std::fs::Permissions::from_mode(0o700)).unwrap();
            // A live owner (this test process), taken just now: respected.
            std::fs::write(b.state().join("lock/owner"), format!("{} {}", std::process::id(), now())).unwrap();
            assert!(b.run(&shell, "first-play").contains("skip: another reconnect is running"), "{shell:?}");
            // The same owner, but taken more than 60 s ago: stale.
            std::fs::write(b.state().join("lock/owner"), format!("{} {}", std::process::id(), now() - 120)).unwrap();
            assert!(b.run(&shell, "first-play").contains("done"), "{shell:?}: an old lock is taken over");
            // A dead owner (SIGKILL leaves the lock behind), or garbage: stale at once.
            std::fs::create_dir_all(b.state().join("lock")).unwrap();
            std::fs::write(b.state().join("lock/owner"), format!("999999 {}", now())).unwrap();
            assert!(b.run(&shell, "leave-hbr").contains("done"), "{shell:?}: a dead owner's lock is taken over");
            std::fs::create_dir_all(b.state().join("lock")).unwrap();
            std::fs::write(b.state().join("lock/owner"), "$(reboot)").unwrap();
            assert!(b.run(&shell, "lease-moved").contains("done"), "{shell:?}: garbage owner");
            assert!(!b.state().join("lock").exists());
        }
    }
}
