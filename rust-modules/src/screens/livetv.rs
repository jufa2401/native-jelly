//! The Live TV tab: the channels of the signed-in Jellyfin server, in two views the tab's toolbar
//! switches between ([`Show`]).
//!
//! * **Channels**, the one the tab opens on: a list of every channel in the server's order — its logo,
//!   number and name, the programme on now with how far it has aired and how long is left — beside a
//!   panel for the selected channel: a large logo, the programme on now with its times and what it is
//!   about, and the programmes after it. A channel the server has no programme information for says
//!   so rather than showing an empty row, so a playlist tuner without a guide still lists by name.
//! * **Guide**: the programme guide as a timeline — one row a channel, its logo, name and number at
//!   the left and its programmes laid along a time axis two hours wide — under a readout of the
//!   selected programme: its name, its channel, its times, how long is left in it (or until it
//!   starts), and what it is about.
//!
//! Pressing a channel, or any of its programmes, watches the channel now: a channel plays live, and
//! the tab offers no recordings. Switching views keeps the selected channel: the toolbar hands it to
//! the other view's group (`Fx::Remember`), which seats on it.
//!
//! In the guide, Left and Right walk a channel's programmes, and the window follows in half-hour steps once the
//! selection starts more than an hour past its left edge. Up and Down change channel and land on
//! the programme airing at the selection's time, as a printed guide is read down a column.
//!
//! The guide is read on mount and again once it is [`REFRESH_MS`] old (programmes change on the
//! half hour). Programme times arrive relative to the moment the guide was read
//! ([`crate::jf::livetv::Programme`]); the screen keeps the tick it landed on to age them, and the
//! wall-clock moment of the read only to label the axis on the TV's own clock.
//!
//! A cell is keyed by its channel and the MINUTE its programme starts, not by its position in the
//! list, so a refresh that drops the programmes that have ended keeps the selection where it was.
use std::borrow::Cow;
use std::sync::mpsc::{self, Receiver, TryRecvError};

use crate::catalog::ServerId;
use crate::catalog_fetch::PmsMovie;
use crate::jf::livetv::{Channel, Error, Guide, Programme};
use crate::appkit::channel_entry::{self, NumberEntry};
use crate::screens::registry::{tile_facts, AppFx, AppLike, ContentReq, HomeTab, PlayIntent};
use crate::ui::card_row;
use crate::ui::consts::{MARGIN_X, MARGIN_Y, SCR_H, SCR_W};
use crate::ui::frame::Budget;
use crate::ui::label::{HAlign, Label, VAlign};
use crate::ui::poster_grid::STYLE;
use crate::ui::route_screen::RouteGround;
use crate::ui::screen::{Activate, At, AxisMask, Dir, DrawFrame, EdgeRule, ElemKind, Focusable, GroupKind,
    GroupSpec, Hover, Link, Placed, RenderStrategy, Screen, ScreenEvent, Seat, Step, Stop};
use crate::ui::text_view::TextView;
use crate::ui::theme::{self, size, space};
use crate::ui::icons::Icon;
use crate::ui::widgets::{self, Art, Button};
use crate::ui::{Env, Painter, Rect, View};
use nj_machine::machine::{Canon, Cx, Edge, Effects, EntryId, FocusKey, FocusRead, Fx, GroupId, Handled,
    InputKind, Key, LogicalState, Machine, Measure};
use nj_machine::present::{PresentEvent, Provenance};
use nj_platform::i18n::msg;

pub(crate) const NAME: &str = "livetv";
pub(crate) const SHAPE: &str = "LiveTv{sid:u32,busy:bool,failed:bool,age:?u32,guide:bool,read:i64,offset:i64,channels:[{id:str,name:str,number:str,favourite:bool,thumb:str,programmes:[{name:str,start:i64,end:i64}]}],favourites:bool,scroll:f32,velocity:f32,pan:f32,pan_velocity:f32,list_scroll:f32,list_velocity:f32,typed:str,jump:Option<u32>}";

/// How old the guide may grow before it is read again.
pub(crate) const REFRESH_MS: u32 = 5 * 60 * 1000;

const TOOLS: GroupId = GroupId(1);
const GUIDE: GroupId = GroupId(2);
const LIST: GroupId = GroupId(3);
const RETRY: u32 = 12;
/// The toolbar's two view switches.
const SHOW_CHANNELS: u32 = 13;
const SHOW_GUIDE: u32 = 14;
/// The toolbar's filter to the favourite channels, offered once there is one.
const SHOW_FAVOURITES: u32 = 15;
/// A guide cell's element is `FIRST + (channel << SLOT_BITS | slot)`: the slot is the minute its
/// programme starts (Unix minutes, wrapped to [`SLOT_SPAN`] — unique across a guide far shorter
/// than the two years that takes to wrap), or [`WHOLE`] for a channel with no programmes. A channel
/// list row is `FIRST + (channel << SLOT_BITS | ROW)`; no minute wraps onto either.
const FIRST: u32 = 32;
const SLOT_BITS: u32 = 20;
const SLOT_MASK: u32 = (1 << SLOT_BITS) - 1;
const WHOLE: u32 = SLOT_MASK;
const ROW: u32 = SLOT_MASK - 1;
const SLOT_SPAN: i64 = ROW as i64;
/// Channels past this many have no element to key them by (the strip's namespace starts above).
const MAX_CHANNELS: usize = ((crate::ui::dispatch::STRIP_BASE - FIRST) >> SLOT_BITS) as usize;

const HEADER: f32 = widgets::TOP_BAR_BOTTOM + space::LG;
const TOOLS_H: f32 = 64.0;
const TITLE: f32 = HEADER + 62.0;
const META: f32 = TITLE + 80.0;
const SUMMARY: f32 = META + space::LG;
/// The time axis's band, then the channel rows under it.
const AXIS_TOP: f32 = SUMMARY + 64.0;
const AXIS_H: f32 = 44.0;
const ROWS_TOP: f32 = AXIS_TOP + AXIS_H + space::XS;
const ROW_H: f32 = 84.0;
const ROW_GAP: f32 = space::XS;
const ROW_PITCH: f32 = ROW_H + ROW_GAP;
/// How many rows fit whole above the bottom margin.
const ROWS: usize = ((SCR_H - MARGIN_Y - ROWS_TOP + ROW_GAP) / ROW_PITCH) as usize;
const ROWS_CLIP: Rect = Rect::new(0.0, ROWS_TOP - space::XS, SCR_W, SCR_H - ROWS_TOP + space::XS);
/// The guide's channel column: its logo on a card, then its name over its number.
const LOGO_W: f32 = 148.0;
const NAME_X: f32 = MARGIN_X + LOGO_W + space::SM;
const NAME_W: f32 = 220.0;
const TIMELINE_X: f32 = NAME_X + NAME_W + space::SM;
const TIMELINE_W: f32 = SCR_W - MARGIN_X - TIMELINE_X;
/// The seam between two cells, a cell's inner margin and its corner.
const SEAM: f32 = 4.0;
const CELL_PAD: f32 = space::SM;
const CELL_RADIUS: f32 = 10.0;
/// A half-hour mark's label box on the axis.
const MARK_W: f32 = 160.0;

/// A favourite channel's star, in the list and the guide's channel column.
const STAR: f32 = 28.0;
/// Where the detail panel's content stops: the favourite hint sits under it.
const PANEL_BOTTOM: f32 = SCR_H - MARGIN_Y - 48.0;

const MINUTE_MS: i64 = 60_000;
const HALF_HOUR_MS: i64 = 30 * MINUTE_MS;
/// How much time the timeline spans across the screen.
const WINDOW_MS: i64 = 4 * HALF_HOUR_MS;
/// The window holds still while the selection starts within this long of its left edge.
const LEAD_MS: i64 = WINDOW_MS - 2 * HALF_HOUR_MS;
const PX_PER_MS: f32 = TIMELINE_W / WINDOW_MS as f32;

/// The channel list: rows down the left of the page under the toolbar, the selected channel's
/// panel to their right.
const LIST_TOP: f32 = HEADER + TOOLS_H + space::MD;
const LIST_W: f32 = 1000.0;
const LIST_ROW_H: f32 = 104.0;
const LIST_PITCH: f32 = LIST_ROW_H + space::XS;
/// How many list rows fit whole above the bottom margin.
const LIST_ROWS: usize = ((SCR_H - MARGIN_Y - LIST_TOP + space::XS) / LIST_PITCH) as usize;
/// The list's clip leaves room for the focused row's pop.
const LIST_CLIP: Rect = Rect::new(0.0, LIST_TOP - space::SM, MARGIN_X + LIST_W + space::LG,
    SCR_H - LIST_TOP + space::SM);
const LIST_RADIUS: f32 = 14.0;
/// A row's logo card (16:9 in the row's height less its inset) and the text column after it.
const LIST_LOGO_H: f32 = LIST_ROW_H - 2.0 * space::XS;
const LIST_LOGO_W: f32 = LIST_LOGO_H * 16.0 / 9.0;
const LIST_TEXT_X: f32 = MARGIN_X + space::XS + LIST_LOGO_W + space::MD;
const LIST_TEXT_W: f32 = MARGIN_X + LIST_W - space::MD - LIST_TEXT_X;
const METER_H: f32 = 6.0;
/// The selected channel's panel.
const PANEL_X: f32 = MARGIN_X + LIST_W + space::XL;
const PANEL_W: f32 = SCR_W - MARGIN_X - PANEL_X;
const PANEL_LOGO_W: f32 = 304.0;
const PANEL_LOGO_H: f32 = PANEL_LOGO_W * 9.0 / 16.0;
/// The preview window at the panel's head, 16:9 across the panel: the selected channel plays here
/// once the selection has rested on it ([`crate::player::preview::DWELL_S`]), as on a set-top box.
const VIDEO: Rect = Rect::new(PANEL_X, LIST_TOP, PANEL_W, (PANEL_W * 9.0 / 16.0) as i32 as f32);
/// At most this many programmes under the panel's "Later".
const LATER: usize = 3;

/// Which of its two views the tab shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Show {
    Channels,
    Guide,
}

/// One channel as the tab holds it: the catalog row its logo draws and its play starts from, the
/// guide's programmes, and where it stands in the whole lineup.
#[derive(Clone)]
struct Row {
    movie: PmsMovie,
    channel: Channel,
    at: usize,
}

/// A cell of the guide: a channel, and one of its programmes or, with none left, the channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Cell {
    channel: usize,
    programme: Option<usize>,
}

pub(crate) struct LiveTvScreen {
    entry: EntryId,
    sid: ServerId,
    /// Every channel, in the server's order.
    lineup: Vec<Row>,
    /// The channels on show: the lineup, or its favourites while [`Self::favourites_only`]. Each
    /// view keys its elements by a channel's index here.
    rows: Vec<Row>,
    favourites_only: bool,
    /// Favourite marks sent to the server, answered `(channel id, on, taken)`.
    marks: (mpsc::Sender<(String, bool, bool)>, Receiver<(String, bool, bool)>),
    receipt: Option<Receiver<Result<Guide, Error>>>,
    failed: bool,
    /// The tick the guide landed on; `None` before the first answer.
    landed: Option<u32>,
    /// The tick the last read answered on, landed or failed: the next is due [`REFRESH_MS`] after.
    answered: u32,
    /// The wall-clock moment the guide was read (Unix seconds) and the TV's offset from UTC then.
    read_unix_s: i64,
    offset_s: i64,
    /// The latest tick seen, so a draw can age the programmes.
    now: u32,
    ground: RouteGround,
    ground_ready: bool,
    view: Show,
    /// The guide rows' vertical scroll (px), and the window's left edge (minutes after the axis
    /// origin).
    scroll: crate::ui::Spring,
    pan: crate::ui::Spring,
    /// The channel list's vertical scroll (px).
    list_scroll: crate::ui::Spring,
    /// How long the selection has rested on one channel, toward its preview.
    rest: Rest,
    /// The channel this page asked to preview ([`ContentReq::LivePreview`]), while that preview
    /// lasts.
    previewing: Option<String>,
    /// Whether the last draw cut the window for a picture, so the page redraws when that changes.
    hole: bool,
    /// A channel number being typed on the remote's number keys.
    typing: NumberEntry,
    /// The channel the number typed reached: [`Focusable::reconcile`] moves the selection to it,
    /// and the first frame that finds it there (or any key) lets go.
    jump: Option<usize>,
}

/// The selected cell's readout, in the words the screen draws.
#[derive(Debug, PartialEq, Eq)]
struct Readout {
    title: String,
    meta: String,
    overview: String,
}

/// What `programme` of `channel` (named `name`) reads `age_ms` after its guide landed: the
/// programme's name, then the channel, its times on `clock`, how long is left in it (or until it
/// starts), and its description. A channel with no programme reads as itself.
fn readout(channel: &Channel, name: &str, programme: Option<&Programme>, age_ms: i64, clock: impl Fn(i64) -> String)
    -> Readout {
    let mut meta = Vec::new();
    if !channel.number.is_empty() { meta.push(channel.number.clone()); }
    let Some(p) = programme else {
        meta.push(msg::jellyfin_livetv_nothing_on().to_owned());
        return Readout { title: name.to_owned(), meta: meta.join("  ·  "), overview: String::new() };
    };
    meta.push(name.to_owned());
    meta.push(format!("{} – {}", clock(p.start_ms), clock(p.end_ms)));
    if p.start_ms > age_ms {
        meta.push(msg::jellyfin_livetv_starts_in(((p.start_ms - age_ms + MINUTE_MS - 1) / MINUTE_MS).max(1)));
    } else {
        meta.push(crate::ui::fmt::time_left(p.end_ms - age_ms));
    }
    Readout { title: p.name.clone(), meta: meta.join("  ·  "), overview: p.overview.clone() }
}

/// The axis's origin `age_ms` after a guide read at `read_unix_s`: the start of the half hour now
/// is in on the TV's clock (`offset_s` ahead of UTC), in programme time.
fn origin_ms(read_unix_s: i64, offset_s: i64, age_ms: i64) -> i64 {
    let local_ms = (read_unix_s + offset_s) * 1000 + age_ms;
    age_ms - local_ms.rem_euclid(HALF_HOUR_MS)
}

/// How far after the origin the window's left edge stands while the selection's time is `ahead`
/// of the origin: still until the selection runs [`LEAD_MS`] past it, then a half hour at a time.
fn window_left(ahead: i64) -> i64 {
    if ahead <= LEAD_MS { 0 } else { (ahead - LEAD_MS + HALF_HOUR_MS - 1) / HALF_HOUR_MS * HALF_HOUR_MS }
}

/// The index of the programme of `programmes` to land on when the selection moves onto them at
/// `at`: the one airing then, else the first after it, else the last; ones ended by `after` are
/// not on the guide. `None` when none is.
fn programme_at(programmes: &[Programme], at: i64, after: i64) -> Option<usize> {
    let live = |p: &Programme| p.end_ms > after;
    programmes.iter().position(|p| live(p) && p.start_ms <= at && at < p.end_ms)
        .or_else(|| programmes.iter().position(|p| live(p) && p.start_ms > at))
        .or_else(|| programmes.iter().rposition(live))
}

fn press_scale(scale: f32) -> f32 { if scale > 0.0 { scale } else { 1.0 } }

/// The most one tick adds to a rest (s). The loop sleeps while nothing on the page moves, so the
/// first tick after a key press carries the whole idle stretch before it: counted whole, it would
/// tune the channel the press only passed through (seen on the TV, 2026-12-08). Once a rest is
/// counting, [`crate::ui::dwell::accumulate`] keeps the ticks coming at the frame rate.
const REST_STEP: f32 = 0.1;

/// **A rest on one channel.** Moving to another starts it again: three channels passed in a
/// second each are three short rests, not one long one (seen on the TV, 2026-12-08).
#[derive(Default)]
struct Rest {
    on: Option<String>,
    secs: f32,
}

impl Rest {
    /// The rest on `channel` with this tick's `dt` added, without counting it.
    fn with(&self, channel: Option<&str>, dt: f32) -> f32 {
        if self.on.as_deref() == channel { self.secs + rest_step(dt) } else { rest_step(dt) }
    }

    /// Count this tick toward the rest on `channel`; `note` keeps the ticks coming while it lasts.
    fn count(&mut self, channel: Option<&str>, dt: f32, note: &mut dyn FnMut(PresentEvent)) {
        if self.on.as_deref() != channel {
            self.on = channel.map(str::to_owned);
            self.secs = 0.0;
        }
        crate::ui::dwell::accumulate(&mut self.secs, rest_step(dt), note);
    }

    fn clear(&mut self) {
        self.on = None;
        self.secs = 0.0;
    }
}

fn rest_step(dt: f32) -> f32 { dt.clamp(0.0, REST_STEP) }

/// What the preview window does this tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PreviewStep {
    /// Nothing to do, and no rest to count: the preview is the selection's already, or none can
    /// start (no channel, the engine is busy, the machine refuses this one).
    Hold,
    /// The preview playing is no longer the selection's.
    Stop,
    /// The selection is resting on a channel that can play: keep counting.
    Rest,
    /// The selection has rested long enough: ask for its preview.
    Start,
}

/// **The preview window's rule.** `previewing` is the channel this page asked to preview (cleared
/// once the machine is idle again, so a preview that ended on its own is asked for again after a
/// rest), `want` the selection's, `occupied` whether a preview holds the engine, `blocked` whether
/// the machine would refuse `want` (a channel that failed, the budget spent), and `rested` the rest
/// with this tick's added. As on a set-top box, the window follows the selection, but only once it
/// has stopped on a channel ([`crate::player::preview::DWELL_S`]): scrolling past channels tunes none.
fn preview_step(previewing: Option<&str>, want: Option<&str>, occupied: bool, blocked: bool, rested: f32)
    -> PreviewStep {
    match (previewing, want) {
        (Some(on), Some(want)) if on == want => PreviewStep::Hold,
        (Some(_), _) => PreviewStep::Stop,
        (None, Some(_)) if occupied || blocked => PreviewStep::Hold,
        (None, Some(_)) if rested >= crate::player::preview::DWELL_S => PreviewStep::Start,
        (None, Some(_)) => PreviewStep::Rest,
        (None, None) => PreviewStep::Hold,
    }
}

/// The screen less `hole`: the bands above and below it, and those either side of it.
fn around(hole: Rect) -> impl Iterator<Item = Rect> {
    let (x1, y1) = (hole.x + hole.w, hole.y + hole.h);
    [
        Rect::new(0.0, 0.0, SCR_W, hole.y),
        Rect::new(0.0, y1, SCR_W, SCR_H - y1),
        Rect::new(0.0, hole.y, hole.x, hole.h),
        Rect::new(x1, hole.y, SCR_W - x1, hole.h),
    ].into_iter().filter(|r| r.w > 0.0 && r.h > 0.0)
}

impl LiveTvScreen {
    pub(crate) fn new(entry: EntryId, sid: ServerId) -> Self {
        Self { entry, sid, lineup: Vec::new(), rows: Vec::new(), favourites_only: false, marks: mpsc::channel(),
            receipt: None, failed: false, landed: None, answered: 0, read_unix_s: 0,
            offset_s: 0, now: 0, ground: RouteGround::new(), ground_ready: false,
            view: Show::Channels, scroll: crate::ui::Spring::at(0.0), pan: crate::ui::Spring::at(0.0),
            list_scroll: crate::ui::Spring::at(0.0), rest: Rest::default(), previewing: None, hole: false,
            typing: NumberEntry::default(), jump: None }
    }

    fn key(&self, elem: u32) -> FocusKey<u32> { FocusKey { entry: self.entry, elem } }

    fn age_ms(&self) -> i64 {
        self.landed.map_or(0, |at| i64::from(self.now.wrapping_sub(at)))
    }

    fn origin(&self) -> i64 { origin_ms(self.read_unix_s, self.offset_s, self.age_ms()) }

    /// Programme time `ms` on the TV's clock.
    fn clock(&self, ms: i64) -> String {
        crate::ui::fmt::time_of_day(self.read_unix_s + ms.div_euclid(1000), self.offset_s)
    }

    fn slot(&self, p: &Programme) -> u32 {
        (self.read_unix_s + p.start_ms.div_euclid(1000)).div_euclid(60).rem_euclid(SLOT_SPAN) as u32
    }

    fn elem(&self, cell: Cell) -> u32 {
        let slot = match cell.programme {
            Some(i) => self.slot(&self.rows[cell.channel].channel.programmes[i]),
            None => WHOLE,
        };
        FIRST + ((cell.channel as u32) << SLOT_BITS | slot)
    }

    /// `channel`'s cells on the guide now: its programmes yet to end, or the channel with none.
    fn cells(&self, channel: usize) -> Vec<Cell> {
        let age = self.age_ms();
        let programmes = &self.rows[channel].channel.programmes;
        let live: Vec<Cell> = (0..programmes.len()).filter(|&i| programmes[i].end_ms > age)
            .map(|i| Cell { channel, programme: Some(i) }).collect();
        if live.is_empty() { vec![Cell { channel, programme: None }] } else { live }
    }

    /// The cell `elem` keys, while it is on the guide: a programme that has ended is not.
    fn cell(&self, elem: u32) -> Option<Cell> {
        if elem >= crate::ui::dispatch::STRIP_BASE { return None; }
        let key = elem.checked_sub(FIRST)?;
        let channel = (key >> SLOT_BITS) as usize;
        if channel >= self.rows.len() { return None; }
        self.cells(channel).into_iter().find(|c| self.elem(*c) == elem)
    }

    fn programme(&self, cell: Cell) -> Option<&Programme> {
        cell.programme.and_then(|i| self.rows.get(cell.channel)?.channel.programmes.get(i))
    }

    /// The cell `channel` lands on at `at`.
    /// The channel the focus is on, in either view.
    fn focused_channel(&self, focus: &FocusRead<u32>) -> Option<usize> {
        match self.view {
            Show::Channels => self.list_selection(focus),
            Show::Guide => self.selection(focus).map(|cell| cell.channel),
        }
    }

    /// A key for number entry, while the channels have focus: digits type a channel number, which
    /// selects that channel once taken; OK takes it now and BACK drops it. Any other key lets the
    /// typing go. `true` when the key was number entry's.
    /// Number entry took the lineup's channel `at`: select it.
    fn take(&mut self, step: channel_entry::Step) {
        if let channel_entry::Step::Take(at) = step { self.jump = self.reach(at); }
    }

    fn number_key(&mut self, key: Key, sym: u32, edge: Edge, focus: &FocusRead<u32>) -> bool {
        if !self.typing.open() && self.focused_channel(focus).is_none() { return false; }
        if edge == Edge::Down { self.jump = None; }
        if let Some(d) = channel_entry::digit(sym) {
            if edge == Edge::Down {
                let step = self.typing.press(d, self.now, numbers(&self.lineup));
                self.take(step);
            }
            return true;
        }
        if !self.typing.open() { return false; }
        match key {
            Key::Ok => {
                if edge == Edge::Down {
                    let step = self.typing.ok(numbers(&self.lineup));
                    self.take(step);
                }
                true
            }
            Key::Back => { if edge == Edge::Down { self.typing.cancel(); } true }
            _ => { self.typing.cancel(); false }
        }
    }

    fn landing(&self, channel: usize, at: i64) -> Cell {
        let programmes = &self.rows[channel].channel.programmes;
        Cell { channel, programme: programme_at(programmes, at, self.age_ms()) }
    }

    /// The selection's time: where its programme starts, or now for one already airing.
    fn cursor(&self, cell: Cell) -> i64 {
        self.programme(cell).map_or(self.age_ms(), |p| p.start_ms.max(self.age_ms()))
    }

    /// The focus log's fields for this page (`app::bridge::page_probe`): the view, then the focused
    /// channel and programme — `-` for none, and `row` for a channel list row — or `-1` for both
    /// while focus is off the channels.
    pub(crate) fn focus_word(&self, focus: Option<FocusKey<u32>>) -> String {
        let view = match self.view { Show::Channels => "channels", Show::Guide => "guide" };
        let row = focus.filter(|k| k.entry == self.entry).and_then(|k| self.row_of(k.elem));
        match (row, self.focused(focus)) {
            (Some(channel), _) => format!(" view={view} ch={channel} prog=row"),
            (None, Some(cell)) => format!(" view={view} ch={} prog={}", cell.channel,
                cell.programme.map_or_else(|| "-".to_owned(), |i| i.to_string())),
            (None, None) => format!(" view={view} ch=-1 prog=-1"),
        }
    }

    fn focused(&self, focus: Option<FocusKey<u32>>) -> Option<Cell> {
        focus.filter(|k| k.entry == self.entry).and_then(|k| self.cell(k.elem))
    }

    /// The guide's selection: the focused cell, or while focus is up on the strip, the one the
    /// guide will seat on again — so the readout, the scroll and the window stay with it.
    fn selection(&self, focus: &FocusRead<u32>) -> Option<Cell> {
        self.focused(focus.current).or_else(|| {
            let elem = focus.remembered(GUIDE)?;
            self.cell(elem).or_else(|| self.lapsed(elem))
        })
    }

    /// The cell that takes over from `elem` once its programme has ended: what its channel airs
    /// now.
    fn lapsed(&self, elem: u32) -> Option<Cell> {
        if !(FIRST..crate::ui::dispatch::STRIP_BASE).contains(&elem) { return None; }
        let channel = ((elem - FIRST) >> SLOT_BITS) as usize;
        (channel < self.rows.len()).then(|| self.landing(channel, self.age_ms()))
    }

    fn row_elem(channel: usize) -> u32 { FIRST + ((channel as u32) << SLOT_BITS | ROW) }

    /// The channel whose list row `elem` keys.
    fn row_of(&self, elem: u32) -> Option<usize> {
        if !(FIRST..crate::ui::dispatch::STRIP_BASE).contains(&elem) { return None; }
        let key = elem - FIRST;
        let channel = (key >> SLOT_BITS) as usize;
        (key & SLOT_MASK == ROW && channel < self.rows.len()).then_some(channel)
    }

    /// The channel list's selection: the focused row, or while focus is elsewhere, the one the
    /// list will seat on again.
    fn list_selection(&self, focus: &FocusRead<u32>) -> Option<usize> {
        focus.current.filter(|k| k.entry == self.entry).and_then(|k| self.row_of(k.elem))
            .or_else(|| focus.remembered(LIST).and_then(|elem| self.row_of(elem)))
    }

    /// The channel selected in the view on show, if any is.
    fn selected_channel(&self, focus: &FocusRead<u32>) -> Option<usize> {
        match self.view {
            Show::Channels => self.list_selection(focus),
            Show::Guide => self.selection(focus).map(|c| c.channel),
        }
    }

    /// `channel`'s programme on air now, and the ones after it (all of them still to come, when
    /// none is on).
    fn now_and_later(&self, channel: usize) -> (Option<&Programme>, impl Iterator<Item = &Programme>) {
        let age = self.age_ms();
        let ch = &self.rows[channel].channel;
        let now = ch.on_at(age);
        (now, ch.programmes.iter().filter(move |p| p.start_ms > age))
    }

    /// The toolbar: the two view switches over channels, or Retry while there are none to show.
    fn tools(&self) -> &'static [u32] {
        if self.has_retry() { &[RETRY] } else if self.rows.is_empty() { &[] }
        else if self.favourites_only || self.lineup.iter().any(|row| row.channel.favourite) {
            &[SHOW_CHANNELS, SHOW_GUIDE, SHOW_FAVOURITES]
        } else { &[SHOW_CHANNELS, SHOW_GUIDE] }
    }

    fn tool_label(elem: u32) -> &'static std::ffi::CStr {
        match elem {
            SHOW_CHANNELS => msg::jellyfin_livetv_channels_c(),
            SHOW_GUIDE => msg::jellyfin_livetv_guide_c(),
            SHOW_FAVOURITES => msg::jellyfin_livetv_favourites_c(),
            _ => msg::settings_retry_c(),
        }
    }

    /// The switch for the view on show carries a check.
    fn tool_checked(&self, elem: u32) -> bool {
        matches!((elem, self.view), (SHOW_CHANNELS, Show::Channels) | (SHOW_GUIDE, Show::Guide))
            || (elem == SHOW_FAVOURITES && self.favourites_only)
    }

    /// The toolbar's controls stand right-aligned on the heading's line, in order.
    fn tool_rect(&self, elem: u32, measure: &dyn Measure) -> Rect {
        let tools = self.tools();
        let width = |e: u32| Button::pill_w_measured(Self::tool_label(e), size::BODY, self.tool_checked(e), false, measure);
        let mut x = SCR_W - MARGIN_X;
        for &e in tools.iter().rev() {
            x -= width(e);
            if e == elem { return Rect::new(x, HEADER, width(e), TOOLS_H); }
            x -= space::SM;
        }
        Rect::new(SCR_W - MARGIN_X, HEADER, 0.0, TOOLS_H)
    }

    fn tools_extent(&self, measure: &dyn Measure) -> Rect {
        let tools = self.tools();
        let (Some(&first), Some(&last)) = (tools.first(), tools.last()) else { return Rect::new(0.0, HEADER, 0.0, TOOLS_H) };
        let (a, b) = (self.tool_rect(first, measure), self.tool_rect(last, measure));
        Rect::new(a.x, HEADER, b.x + b.w - a.x, TOOLS_H)
    }

    /// The group showing the channels in the current view.
    fn content(&self) -> Option<GroupId> {
        (!self.rows.is_empty()).then_some(match self.view { Show::Channels => LIST, Show::Guide => GUIDE })
    }

    /// Rebuild the channels on show from the lineup. The favourites filter lets go once no
    /// favourite is left to show.
    fn show(&mut self) {
        if !self.lineup.iter().any(|row| row.channel.favourite) { self.favourites_only = false; }
        let only = self.favourites_only;
        self.rows = self.lineup.iter().filter(|row| !only || row.channel.favourite).cloned().collect();
    }

    /// Show only the favourites (`on`) or every channel, each view starting on its first.
    fn filter<H: AppLike>(&mut self, on: bool, fx: &mut Effects<'_, H>) {
        self.favourites_only = on;
        self.show();
        self.scroll = crate::ui::Spring::at(0.0);
        self.pan = crate::ui::Spring::at(0.0);
        self.list_scroll = crate::ui::Spring::at(0.0);
        if !self.rows.is_empty() {
            fx.remember(LIST, Self::row_elem(0));
            let cell = self.landing(0, self.age_ms());
            let (scroll, pan) = self.targets(Some(cell));
            self.scroll = crate::ui::Spring::at(scroll);
            self.pan = crate::ui::Spring::at(pan);
            fx.remember(GUIDE, self.elem(cell));
        }
        fx.invalidate(Provenance::Input);
    }

    /// Mark the lineup's channel `at` a favourite (`on`) or not, on show at once; the server is
    /// told by the caller, and a refusal puts the mark back ([`Self::poll_marks`]).
    fn set_mark(&mut self, at: usize, on: bool) {
        let Some(row) = self.lineup.get_mut(at) else { return };
        row.channel.favourite = on;
        self.show();
    }

    /// Holding OK on a channel marks it a favourite, or unmarks one.
    fn toggle_favourite<H: AppLike>(&mut self, channel: usize, fx: &mut Effects<'_, H>) {
        let Some(row) = self.rows.get(channel) else { return };
        let (at, on, id) = (row.at, !row.channel.favourite, row.channel.item.id.clone());
        self.set_mark(at, on);
        fx.push(Fx::App(AppFx::LiveFavourite { sid: self.sid, channel: id, on, reply: self.marks.0.clone() }));
        fx.invalidate(Provenance::Input);
    }

    /// The server's answers to the marks sent: a refused one is put back.
    fn poll_marks<H: AppLike>(&mut self, fx: &mut Effects<'_, H>) {
        while let Ok((id, on, taken)) = self.marks.1.try_recv() {
            if taken { continue; }
            if let Some(at) = self.lineup.iter().position(|row| row.channel.item.id == id) {
                self.set_mark(at, !on);
                fx.invalidate(Provenance::Input);
            }
        }
    }

    /// Where the lineup's channel `at` is on show, showing every channel when the favourites
    /// filter hides it (a number typed reaches any channel).
    fn reach(&mut self, at: usize) -> Option<usize> {
        if self.favourites_only && !self.rows.iter().any(|row| row.at == at) {
            self.favourites_only = false;
            self.show();
        }
        self.rows.iter().position(|row| row.at == at)
    }

    /// Show `view`, handing it the channel selected in the one it replaces so it seats there.
    fn switch<H: AppLike>(&mut self, view: Show, focus: &FocusRead<u32>, fx: &mut Effects<'_, H>) {
        if view == self.view || self.rows.is_empty() { return; }
        let channel = self.selected_channel(focus).unwrap_or(0);
        self.view = view;
        match view {
            Show::Guide => {
                let cell = self.landing(channel, self.age_ms());
                let (scroll, pan) = self.targets(Some(cell));
                self.scroll = crate::ui::Spring::at(scroll);
                self.pan = crate::ui::Spring::at(pan);
                fx.remember(GUIDE, self.elem(cell));
            }
            Show::Channels => {
                self.list_scroll = crate::ui::Spring::at(self.list_target(Some(channel)));
                fx.remember(LIST, Self::row_elem(channel));
            }
        }
        fx.invalidate(Provenance::Input);
    }

    fn request<H: AppLike>(&mut self, fx: &mut Effects<'_, H>) {
        if self.receipt.is_some() { return; }
        let (reply, receipt) = mpsc::channel();
        self.receipt = Some(receipt);
        fx.push(Fx::App(AppFx::LiveGuide { sid: self.sid, reply }));
        fx.invalidate(Provenance::Input);
    }

    fn poll<H: AppLike>(&mut self, fx: &mut Effects<'_, H>) {
        let Some(receipt) = &self.receipt else { return };
        let result = match receipt.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Disconnected) => Err(Error::Failed),
            Err(TryRecvError::Empty) => return,
        };
        self.receipt = None;
        self.answered = self.now;
        match result {
            Ok(guide) => {
                self.failed = false;
                self.landed = Some(self.now);
                self.read_unix_s = guide.read_unix_s;
                self.offset_s = crate::ui::fmt::local_offset_s(guide.read_unix_s);
                self.lineup = guide.channels.into_iter().take(MAX_CHANNELS).enumerate().map(|(at, channel)| Row {
                    movie: crate::catalog_fetch::jf_row::row(&channel.item, self.sid, 0),
                    channel,
                    at,
                }).collect();
                self.show();
            }
            // A failed refresh keeps the guide it already had (still aged from its own read), and
            // is tried again a refresh later ([`Self::answered`]).
            Err(_) => {
                self.failed = self.rows.is_empty();
                if self.failed { self.landed = Some(self.now); }
            }
        }
        fx.invalidate(Provenance::Input);
    }

    fn status(&self) -> &'static str {
        if self.receipt.is_some() && self.rows.is_empty() { msg::jellyfin_livetv_loading() }
        else if self.failed { msg::jellyfin_livetv_failed() }
        else if self.rows.is_empty() && self.landed.is_some() { msg::jellyfin_livetv_none() }
        else { "" }
    }

    /// The Retry control stands in for the guide while there are no channels to show.
    fn has_retry(&self) -> bool { self.rows.is_empty() && self.landed.is_some() }

    fn group(&self, elem: u32) -> Option<GroupId> {
        if self.tools().contains(&elem) { return Some(TOOLS); }
        match self.view {
            Show::Channels => self.row_of(elem).map(|_| LIST),
            Show::Guide => self.cell(elem).map(|_| GUIDE),
        }
    }

    /// Where focus seats in the view on show: its selection, else its first channel; the toolbar
    /// seats on the switch for that view.
    fn seat_key<H: AppLike>(&self, group: Option<GroupId>, cx: &Cx<'_, H>) -> FocusKey<u32> {
        if self.rows.is_empty() { return self.key(RETRY); }
        if group == Some(TOOLS) {
            return self.key(if self.view == Show::Channels { SHOW_CHANNELS } else { SHOW_GUIDE });
        }
        match self.view {
            Show::Channels => self.key(Self::row_elem(self.list_selection(&cx.focus).unwrap_or(0))),
            Show::Guide => {
                let cell = self.selection(&cx.focus).unwrap_or_else(|| self.landing(0, self.age_ms()));
                self.key(self.elem(cell))
            }
        }
    }

    /// Where the list's scroll comes to rest with `channel` selected: its row second from the top.
    fn list_target(&self, channel: Option<usize>) -> f32 {
        let Some(channel) = channel else { return 0.0 };
        channel.saturating_sub(1).min(self.rows.len().saturating_sub(LIST_ROWS)) as f32 * LIST_PITCH
    }

    fn list_row_y(&self, channel: usize, scroll: f32) -> f32 { LIST_TOP + channel as f32 * LIST_PITCH - scroll }

    fn list_rect(&self, channel: usize, scroll: f32) -> Rect {
        Rect::new(MARGIN_X, self.list_row_y(channel, scroll), LIST_W, LIST_ROW_H)
    }

    /// Where the rows' scroll (px) and the window's pan (minutes) come to rest with `cell`
    /// selected: its row second from the top, and its programme's start in the window.
    fn targets(&self, cell: Option<Cell>) -> (f32, f32) {
        let Some(cell) = cell else { return (0.0, 0.0) };
        let top = cell.channel.saturating_sub(1).min(self.rows.len().saturating_sub(ROWS));
        let left = window_left(self.cursor(cell) - self.origin());
        (top as f32 * ROW_PITCH, (left / MINUTE_MS) as f32)
    }

    fn row_y(&self, channel: usize, scroll: f32) -> f32 { ROWS_TOP + channel as f32 * ROW_PITCH - scroll }

    /// Programme time `ms` as an x on the timeline, its left edge `pan` minutes after the origin.
    fn x_of(&self, ms: i64, pan: f32) -> f32 {
        let left = self.origin() as f32 + pan * MINUTE_MS as f32;
        TIMELINE_X + (ms as f32 - left) * PX_PER_MS
    }

    /// `cell`'s rect at `scroll` and `pan`, cut to the timeline; `None` when it is off it.
    fn cell_rect(&self, cell: Cell, scroll: f32, pan: f32) -> Option<Rect> {
        let (x0, x1) = match self.programme(cell) {
            Some(p) => (self.x_of(p.start_ms, pan).max(TIMELINE_X),
                self.x_of(p.end_ms, pan).min(TIMELINE_X + TIMELINE_W + SEAM)),
            None => (TIMELINE_X, TIMELINE_X + TIMELINE_W + SEAM),
        };
        let w = x1 - x0 - SEAM;
        (w > 0.0).then(|| Rect::new(x0, self.row_y(cell.channel, scroll), w, ROW_H))
    }

    /// The channel the preview window is for: the list's selection, else its first channel, in the
    /// Channels view; none in the guide, which has no window.
    fn preview_channel(&self, focus: &FocusRead<u32>) -> Option<usize> {
        if self.view != Show::Channels || self.rows.is_empty() { return None; }
        Some(self.list_selection(focus).unwrap_or(0))
    }

    /// **The preview window's clock, each tick** — [`preview_step`] decides, this performs it.
    fn preview_tick<H: AppLike>(&mut self, dt: f32, focus: &FocusRead<u32>, fx: &mut Effects<'_, H>) {
        let occupied = crate::player::preview::occupies();
        if !occupied { self.previewing = None; }
        let want = self.preview_channel(focus).and_then(|c| self.rows.get(c))
            .filter(|row| !row.movie.part.is_empty());
        let blocked = want.is_some_and(|row|
            crate::player::preview::live_blocked(crate::route::item_sid(row.movie.sid), &row.movie.rk));
        let want_rk = want.map(|row| row.movie.rk.as_str());
        let rested = self.rest.with(want_rk, dt);
        match preview_step(self.previewing.as_deref(), want_rk, occupied, blocked, rested) {
            PreviewStep::Hold => self.rest.clear(),
            PreviewStep::Stop => {
                fx.push(Fx::App(AppFx::Content(ContentReq::PreviewStop)));
                self.previewing = None;
                self.rest.clear();
            }
            PreviewStep::Rest => self.rest.count(want_rk, dt, &mut |event| fx.note(event)),
            PreviewStep::Start => {
                let Some(row) = want else { return };
                self.rest.clear();
                self.previewing = Some(row.movie.rk.clone());
                let window = crate::player::preview::Window {
                    x: VIDEO.x as i32, y: VIDEO.y as i32, w: VIDEO.w as i32, h: VIDEO.h as i32,
                };
                fx.push(Fx::App(AppFx::Content(ContentReq::LivePreview { channel: row.movie.clone(), window })));
            }
        }
    }

    /// Whether the window shows this page's preview picture, so the page must leave it clear.
    fn picture(&self) -> bool {
        self.view == Show::Channels && self.previewing.is_some() && crate::player::preview::view().picture
    }

    fn activate<H: AppLike>(&mut self, elem: u32, focus: &FocusRead<u32>, fx: &mut Effects<'_, H>) {
        if elem >= crate::ui::dispatch::STRIP_BASE {
            let request = match HomeTab::from_strip_elem(elem) {
                Some(HomeTab::LiveTv) => return,
                Some(tab) => ContentReq::MainTab(tab),
                None if elem == crate::ui::dispatch::STRIP_BASE + 4 => ContentReq::Account,
                None => return,
            };
            fx.push(Fx::App(AppFx::Content(request)));
            return;
        }
        match elem {
            RETRY => return self.request(fx),
            SHOW_CHANNELS => return self.switch(Show::Channels, focus, fx),
            SHOW_GUIDE => return self.switch(Show::Guide, focus, fx),
            SHOW_FAVOURITES => return self.filter(!self.favourites_only, fx),
            _ => {}
        }
        let channel = match self.view {
            Show::Channels => self.row_of(elem),
            Show::Guide => self.cell(elem).map(|c| c.channel),
        };
        let Some(row) = channel.and_then(|c| self.rows.get(c)) else { return };
        if row.movie.part.is_empty() { return; }
        fx.push(Fx::App(AppFx::Content(ContentReq::Play {
            play: PlayIntent::Movie(row.movie.clone()), resume_ns: 0, tracks: None,
        })));
    }

    /// The guide's channel column: the logo, then the channel's name over its number.
    fn draw_channel(&self, p: Painter, channel: usize, measure: &dyn Measure) {
        let row = &self.rows[channel];
        let y = self.row_y(channel, self.scroll.pos);
        let logo = Rect::new(MARGIN_X, y, LOGO_W, ROW_H);
        card_row::draw_tile(p, Art::Poster(Some(tile_facts::of(&row.movie))), logo, 1.0, &STYLE, None);
        let name_w = if row.channel.favourite { NAME_W - STAR - space::XS } else { NAME_W };
        let name = measure.fit_line(&row.movie.title, name_w, size::LABEL, true);
        let label = Label::new(name.as_ptr(), size::LABEL, theme::TEXT_PRIMARY).bold().h(HAlign::Left);
        let half = ROW_H / 2.0;
        if row.channel.favourite {
            let top = if row.channel.number.is_empty() { y + (ROW_H - STAR) / 2.0 } else { y + space::XS + (half - space::XS - STAR) / 2.0 };
            crate::ui::icons::draw(p, Icon::Star, Rect::new(NAME_X + NAME_W - STAR, top, STAR, STAR), theme::TEXT_SECONDARY);
        }
        if row.channel.number.is_empty() {
            label.draw(p, Rect::new(NAME_X, y, name_w, ROW_H));
        } else {
            label.draw(p, Rect::new(NAME_X, y + space::XS, name_w, half - space::XS));
            let number = measure.fit_line(&row.channel.number, NAME_W, size::CAPTION, false);
            Label::new(number.as_ptr(), size::CAPTION, theme::TEXT_SECONDARY).h(HAlign::Left)
                .draw(p, Rect::new(NAME_X, y + half, NAME_W, half - space::XS));
        }
    }

    /// A channel list row: the logo, the number and name, then the programme on now with the time
    /// left in it over a meter of how far it has aired — or the next one, or that there is no
    /// programme information. Answers where it drew.
    fn draw_list_row(&self, p: Painter, channel: usize, focused: bool, press: f32, measure: &dyn Measure) -> Rect {
        let row = &self.rows[channel];
        let rest = self.list_rect(channel, self.list_scroll.pos);
        let drawn = if focused { rest.scaled(press) } else { rest };
        let (fill, ink, sub, meter, track) = if focused {
            (theme::ACCENT, theme::INK_ON_ACCENT, theme::INK_ON_ACCENT, theme::GUIDE_PROGRESS_ON_ACCENT,
                theme::GUIDE_PROGRESS_TRACK_ON_ACCENT)
        } else {
            (theme::GUIDE_CELL, theme::TEXT_PRIMARY, theme::TEXT_SECONDARY, theme::GUIDE_PROGRESS,
                theme::GUIDE_PROGRESS_TRACK)
        };
        p.rrect(drawn, LIST_RADIUS, LIST_RADIUS, fill);
        let y = rest.y;
        let logo = Rect::new(MARGIN_X + space::XS, y + space::XS, LIST_LOGO_W, LIST_LOGO_H);
        card_row::draw_tile(p, Art::Poster(Some(tile_facts::of(&row.movie))), logo, 1.0, &STYLE, None);

        // The number and name on the upper line.
        let line_h = (LIST_ROW_H - 2.0 * space::XS - METER_H) / 2.0;
        let mut x = LIST_TEXT_X;
        if !row.channel.number.is_empty() {
            let number = measure.fit_line(&row.channel.number, LIST_TEXT_W / 4.0, size::LABEL, true);
            let w = Label::new(number.as_ptr(), size::LABEL, sub).bold().h(HAlign::Left)
                .draw(p, Rect::new(x, y + space::XS, LIST_TEXT_W / 4.0, line_h));
            x += w + space::SM;
        }
        let mut name_w = LIST_TEXT_X + LIST_TEXT_W - x;
        if row.channel.favourite {
            name_w -= STAR + space::SM;
            let star = Rect::new(LIST_TEXT_X + LIST_TEXT_W - STAR, y + space::XS + (line_h - STAR) / 2.0, STAR, STAR);
            crate::ui::icons::draw(p, Icon::Star, star, sub);
        }
        let name = measure.fit_line(&row.movie.title, name_w, size::LABEL, true);
        Label::new(name.as_ptr(), size::LABEL, ink).bold().h(HAlign::Left)
            .draw(p, Rect::new(x, y + space::XS, name_w, line_h));

        // What is on, on the lower line, with how long is left (or until it starts) at its end.
        let lower = Rect::new(LIST_TEXT_X, y + space::XS + line_h, LIST_TEXT_W, line_h);
        let age = self.age_ms();
        let (now, mut later) = self.now_and_later(channel);
        let (what, when) = match (now, later.next()) {
            (Some(p), _) => (p.name.clone(), crate::ui::fmt::time_left(p.end_ms - age)),
            (None, Some(next)) => (format!("{}  {}", self.clock(next.start_ms), next.name),
                msg::jellyfin_livetv_starts_in(((next.start_ms - age + MINUTE_MS - 1) / MINUTE_MS).max(1))),
            (None, None) => (msg::jellyfin_livetv_nothing_on().to_owned(), String::new()),
        };
        let when_w = if when.is_empty() { 0.0 } else { measure.width_str(&when, size::CAPTION, false) };
        if !when.is_empty() {
            let text = measure.fit_line(&when, when_w, size::CAPTION, false);
            Label::new(text.as_ptr(), size::CAPTION, sub).h(HAlign::Right).draw(p, lower);
        }
        let what_w = (lower.w - when_w - if when.is_empty() { 0.0 } else { space::MD }).max(0.0);
        let text = measure.fit_line(&what, what_w, size::CAPTION, false);
        Label::new(text.as_ptr(), size::CAPTION, if now.is_some() { ink } else { sub }).h(HAlign::Left)
            .draw(p, Rect::new(lower.x, lower.y, what_w, lower.h));
        if let Some(on) = now {
            let frac = (age - on.start_ms) as f32 / (on.end_ms - on.start_ms).max(1) as f32;
            widgets::meter(p, Rect::new(LIST_TEXT_X, y + LIST_ROW_H - space::XS - METER_H - space::XS / 2.0,
                LIST_TEXT_W, METER_H), frac, meter, track);
        }
        drawn
    }

    /// The selected channel's panel: its logo, number and name; the programme on now with its
    /// times, the time left, a meter and what it is about; then the programmes after it.
    fn draw_panel(&self, p: Painter, channel: usize, measure: &dyn Measure) {
        let row = &self.rows[channel];
        // The window: the channel's logo on a plain box until its picture is up, then a hole the
        // video plane shows through (`draw`).
        if !self.hole {
            p.rrect(VIDEO, LIST_RADIUS, LIST_RADIUS, theme::GUIDE_CELL);
            let logo = Rect::new(VIDEO.x + (VIDEO.w - PANEL_LOGO_W) / 2.0, VIDEO.y + (VIDEO.h - PANEL_LOGO_H) / 2.0,
                PANEL_LOGO_W, PANEL_LOGO_H);
            card_row::draw_tile(p, Art::Poster(Some(tile_facts::of(&row.movie))), logo, 1.0, &STYLE, None);
        }
        let mut y = VIDEO.y + VIDEO.h + space::MD;
        let name = if row.channel.number.is_empty() { row.movie.title.clone() }
            else { format!("{}  ·  {}", row.channel.number, row.movie.title) };
        let text = measure.fit_line(&name, PANEL_W, size::HEADLINE, true);
        Label::new(text.as_ptr(), size::HEADLINE, theme::TEXT_PRIMARY).bold().h(HAlign::Left).v(VAlign::CapTop)
            .draw(p, Rect::new(PANEL_X, y, PANEL_W, 0.0));
        y += 64.0;
        let age = self.age_ms();
        let (now, later) = self.now_and_later(channel);
        let later: Vec<&Programme> = later.take(LATER).collect();
        let eyebrow = |p: Painter, y: f32, text: &str| {
            let text = measure.fit_line(text, PANEL_W, size::LABEL, true);
            Label::new(text.as_ptr(), size::LABEL, theme::TEXT_SECONDARY).bold().h(HAlign::Left).v(VAlign::CapTop)
                .draw(p, Rect::new(PANEL_X, y, PANEL_W, 0.0));
        };
        match now {
            Some(on) => {
                eyebrow(p, y, msg::jellyfin_livetv_on_now());
                y += 44.0;
                let title = measure.fit_line(&on.name, PANEL_W, size::TITLE, true);
                Label::new(title.as_ptr(), size::TITLE, theme::TEXT_PRIMARY).bold().h(HAlign::Left).v(VAlign::CapTop)
                    .draw(p, Rect::new(PANEL_X, y, PANEL_W, 0.0));
                y += 60.0;
                let times = format!("{} – {}  ·  {}", self.clock(on.start_ms), self.clock(on.end_ms),
                    crate::ui::fmt::time_left(on.end_ms - age));
                let text = measure.fit_line(&times, PANEL_W, size::LABEL, false);
                Label::new(text.as_ptr(), size::LABEL, theme::TEXT_SECONDARY).h(HAlign::Left).v(VAlign::CapTop)
                    .draw(p, Rect::new(PANEL_X, y, PANEL_W, 0.0));
                y += 40.0;
                let frac = (age - on.start_ms) as f32 / (on.end_ms - on.start_ms).max(1) as f32;
                widgets::meter(p, Rect::new(PANEL_X, y, PANEL_W, METER_H), frac, theme::GUIDE_PROGRESS,
                    theme::GUIDE_PROGRESS_TRACK);
                y += METER_H + space::MD;
                if !on.overview.is_empty() {
                    let about = TextView::new(&on.overview, size::LABEL, theme::TEXT_READING).with_measure(measure)
                        .leading(36.0).max_lines(3);
                    let h = about.measure_h(PANEL_W);
                    about.draw(p, Rect::new(PANEL_X, y, PANEL_W, h));
                    y += h + space::MD;
                }
            }
            None => {
                let text = if later.is_empty() { msg::jellyfin_livetv_nothing_on() } else { "" };
                if !text.is_empty() {
                    let text = measure.fit_line(text, PANEL_W, size::BODY, false);
                    Label::new(text.as_ptr(), size::BODY, theme::TEXT_READING).h(HAlign::Left).v(VAlign::CapTop)
                        .draw(p, Rect::new(PANEL_X, y, PANEL_W, 0.0));
                }
            }
        }
        let hint = if row.channel.favourite { msg::jellyfin_livetv_hold_to_remove() } else { msg::jellyfin_livetv_hold_to_add() };
        let text = measure.fit_line(hint, PANEL_W, size::CAPTION, false);
        Label::new(text.as_ptr(), size::CAPTION, theme::TEXT_TERTIARY).h(HAlign::Left).v(VAlign::CapTop)
            .draw(p, Rect::new(PANEL_X, PANEL_BOTTOM + space::SM, PANEL_W, 0.0));
        if later.is_empty() || y + 44.0 + 40.0 > PANEL_BOTTOM { return; }
        eyebrow(p, y, msg::jellyfin_livetv_later());
        y += 44.0;
        let time_w = later.iter().map(|pr| measure.width_str(&self.clock(pr.start_ms), size::BODY, false))
            .fold(0.0, f32::max);
        for pr in later {
            if y + 40.0 > PANEL_BOTTOM { break; }
            let at = measure.fit_line(&self.clock(pr.start_ms), time_w, size::BODY, false);
            Label::new(at.as_ptr(), size::BODY, theme::TEXT_SECONDARY).h(HAlign::Left).v(VAlign::CapTop)
                .draw(p, Rect::new(PANEL_X, y, time_w, 0.0));
            let x = PANEL_X + time_w + space::MD;
            let name = measure.fit_line(&pr.name, PANEL_X + PANEL_W - x, size::BODY, false);
            Label::new(name.as_ptr(), size::BODY, theme::TEXT_READING).h(HAlign::Left).v(VAlign::CapTop)
                .draw(p, Rect::new(x, y, PANEL_X + PANEL_W - x, 0.0));
            y += 44.0;
        }
    }

    /// Draws `cell`, and answers where it landed; nothing when it is off the window.
    fn draw_cell(&self, p: Painter, cell: Cell, focused: bool, press: f32, measure: &dyn Measure) -> Option<Rect> {
        let rect = self.cell_rect(cell, self.scroll.pos, self.pan.pos)?;
        let programme = self.programme(cell);
        let airing = programme.is_none_or(|p| p.start_ms <= self.age_ms());
        let (fill, ink, sub) = if focused { (theme::ACCENT, theme::INK_ON_ACCENT, theme::INK_ON_ACCENT) }
            else if airing { (theme::GUIDE_CELL_AIRING, theme::TEXT_PRIMARY, theme::TEXT_SECONDARY) }
            else { (theme::GUIDE_CELL, theme::TEXT_READING, theme::TEXT_TERTIARY) };
        let drawn = if focused { rect.scaled(press) } else { rect };
        p.rrect(drawn, CELL_RADIUS, CELL_RADIUS, fill);
        let inner = rect.w - 2.0 * CELL_PAD;
        if inner < CELL_PAD { return Some(drawn); }
        let (name, times) = match programme {
            Some(pr) => (pr.name.as_str(), format!("{} – {}", self.clock(pr.start_ms), self.clock(pr.end_ms))),
            None => (msg::jellyfin_livetv_nothing_on(), String::new()),
        };
        let line = measure.fit_line(name, inner, size::LABEL, focused);
        let mut label = Label::new(line.as_ptr(), size::LABEL, ink).h(HAlign::Left);
        if focused { label = label.bold(); }
        let x = rect.x + CELL_PAD;
        if times.is_empty() {
            label.draw(p, Rect::new(x, rect.y, inner, ROW_H));
        } else {
            // The name in the upper half, its times in the lower.
            let half = ROW_H / 2.0;
            label.draw(p, Rect::new(x, rect.y + space::XS, inner, half - space::XS));
            let when = measure.fit_line(&times, inner, size::CAPTION, false);
            Label::new(when.as_ptr(), size::CAPTION, sub).h(HAlign::Left)
                .draw(p, Rect::new(x, rect.y + half, inner, half - space::XS));
        }
        Some(drawn)
    }

    /// The half-hour marks across the window, each labelled with its time on the TV's clock.
    fn draw_axis(&self, p: Painter, measure: &dyn Measure) {
        let origin = self.origin();
        let left = origin + (self.pan.pos * MINUTE_MS as f32) as i64;
        let mut mark = origin + (left - origin).div_euclid(HALF_HOUR_MS) * HALF_HOUR_MS;
        while mark <= left + WINDOW_MS {
            let x = self.x_of(mark, self.pan.pos);
            if x >= TIMELINE_X - 1.0 && x + MARK_W / 2.0 <= TIMELINE_X + TIMELINE_W {
                let text = measure.fit_line(&self.clock(mark), MARK_W, size::CAPTION, false);
                Label::new(text.as_ptr(), size::CAPTION, theme::TEXT_SECONDARY).h(HAlign::Left)
                    .draw(p, Rect::new(x + space::XS, AXIS_TOP, MARK_W, AXIS_H));
                p.rrect(Rect::new(x, AXIS_TOP + space::XS, 2.0, AXIS_H - 2.0 * space::XS), 1.0, 1.0,
                    theme::TEXT_SEPARATOR);
            }
            mark += HALF_HOUR_MS;
        }
    }

    /// The heading and the toolbar, then the view on show.
    fn draw_page<H: AppLike>(&mut self, f: &mut DrawFrame<'_, '_, H>) {
        let focus_elem = f.focus.current.filter(|k| k.entry == self.entry).map(|k| k.elem);
        let p = f.painter.alpha(f.page_alpha);
        let width = SCR_W - 2.0 * MARGIN_X;
        let heading_w = if self.tools().is_empty() { width }
            else { self.tools_extent(f.measure).x - MARGIN_X - space::LG };
        let heading = f.measure.fit_line(msg::widgets_player_live_tv(), heading_w, size::LABEL, true);
        Label::new(heading.as_ptr(), size::LABEL, theme::TEXT_SECONDARY).bold()
            .draw(p, Rect::new(MARGIN_X, HEADER, heading_w, TOOLS_H));
        for &elem in self.tools() {
            let rect = self.tool_rect(elem, f.measure);
            let on = focus_elem == Some(elem);
            let scale = if on { widgets::CTRL_FOCUS_SCALE * press_scale(f.press.scale) } else { 1.0 };
            let mut button = Button::new(Self::tool_label(elem).as_ptr(), size::BODY, rect)
                .palette(self.ground.palette()).focused(on).scale(scale);
            if self.tool_checked(elem) { button = button.icon(Icon::Check); }
            button.draw(&Env::inert(), p);
            if f.records_stops() { f.stop(p, Stop { key: self.key(elem), rect: rect.scaled(scale), rest_rect: rect,
                clip: Rect::FULL, hover: Hover::Focus, activate: Activate::Press }); }
        }
        if self.rows.is_empty() {
            TextView::new(self.status(), size::BODY, theme::TEXT_READING).with_measure(f.measure)
                .max_lines(3).draw(p, Rect::new(MARGIN_X, TITLE + space::MD, width, 160.0));
            return;
        }
        match self.view {
            Show::Channels => self.draw_channels(f),
            Show::Guide => self.draw_guide(f),
        }
    }

    /// The channel list, and the selected channel's panel beside it.
    fn draw_channels<H: AppLike>(&mut self, f: &mut DrawFrame<'_, '_, H>) {
        let p = f.painter.alpha(f.page_alpha);
        let focused = f.focus.current.filter(|k| k.entry == self.entry).and_then(|k| self.row_of(k.elem));
        let shown = self.list_selection(&f.focus).unwrap_or(0);
        self.draw_panel(p, shown, f.measure);
        let _scope = f.clip(p, LIST_CLIP);
        let clipped = p.clipped(LIST_CLIP);
        let first = (self.list_scroll.pos / LIST_PITCH).floor().max(0.0) as usize;
        let press = press_scale(f.press.scale);
        for channel in first..(first + LIST_ROWS + 2).min(self.rows.len()) {
            let on = focused == Some(channel);
            let rect = self.draw_list_row(clipped, channel, on, if on { press } else { 1.0 }, f.measure);
            if f.records_stops() {
                f.stop(clipped, Stop { key: self.key(Self::row_elem(channel)), rect,
                    rest_rect: self.list_rect(channel, self.list_scroll.pos), clip: LIST_CLIP, hover: Hover::Focus,
                    activate: Activate::Press });
            }
        }
    }

    /// The programme guide under the selected programme's readout.
    fn draw_guide<H: AppLike>(&mut self, f: &mut DrawFrame<'_, '_, H>) {
        let focused = self.focused(f.focus.current);
        let p = f.painter.alpha(f.page_alpha);
        let width = SCR_W - 2.0 * MARGIN_X;
        // Before the guide first takes focus the readout is the first channel's programme on now.
        let shown = self.selection(&f.focus).or_else(|| Some(self.landing(0, self.age_ms())));
        if let Some(cell) = shown {
            let row = &self.rows[cell.channel];
            let info = readout(&row.channel, &row.movie.title, self.programme(cell), self.age_ms(), |ms| self.clock(ms));
            let title = f.measure.fit_line(&info.title, width, size::DISPLAY, true);
            Label::new(title.as_ptr(), size::DISPLAY, theme::TEXT_PRIMARY).bold().v(VAlign::CapTop)
                .draw(p, Rect::new(MARGIN_X, TITLE, width, 0.0));
            let line = f.measure.fit_line(&info.meta, width, size::LABEL, false);
            Label::new(line.as_ptr(), size::LABEL, theme::TEXT_SECONDARY)
                .draw(p, Rect::new(MARGIN_X, META, width, 0.0));
            TextView::new(&info.overview, size::BODY, theme::TEXT_READING).with_measure(f.measure)
                .leading(39.0).max_lines(1).draw(p, Rect::new(MARGIN_X, SUMMARY, width, 44.0));
        }
        self.draw_axis(p, f.measure);
        let now_x = self.x_of(self.age_ms(), self.pan.pos);
        let _scope = f.clip(p, ROWS_CLIP);
        let clipped = p.clipped(ROWS_CLIP);
        let first = (self.scroll.pos / ROW_PITCH).floor().max(0.0) as usize;
        let press = press_scale(f.press.scale);
        for channel in first..(first + ROWS + 2).min(self.rows.len()) {
            self.draw_channel(clipped, channel, f.measure);
            for cell in self.cells(channel) {
                let on = focused == Some(cell);
                let Some(rect) = self.draw_cell(clipped, cell, on, if on { press } else { 1.0 }, f.measure)
                    else { continue };
                if f.records_stops() {
                    let rest = self.cell_rect(cell, self.scroll.pos, self.pan.pos).unwrap_or(rect);
                    f.stop(clipped, Stop { key: self.key(self.elem(cell)), rect, rest_rect: rest, clip: ROWS_CLIP,
                        hover: Hover::Focus, activate: Activate::Press });
                }
            }
        }
        // The "now" rule, over the cells, from the axis down through the last row.
        if (TIMELINE_X..TIMELINE_X + TIMELINE_W).contains(&now_x) {
            let top = ROWS_TOP - space::XS;
            let bottom = (self.row_y(self.rows.len(), self.scroll.pos) - ROW_GAP).min(SCR_H);
            p.rrect(Rect::new(now_x - 1.5, top, 3.0, bottom - top), 1.5, 1.5, theme::GUIDE_NOW_LINE);
        }
    }
}

/// Each channel's number, in the page's order: what number entry types against.
fn numbers(rows: &[Row]) -> impl Iterator<Item = &str> + Clone { rows.iter().map(|row| row.channel.number.as_str()) }

impl<H: AppLike> Machine<H> for LiveTvScreen {
    type Ev = ScreenEvent<H>;
    fn step(&mut self, ev: &Self::Ev, cx: &Cx<'_, H>, fx: &mut Effects<'_, H>) -> Handled {
        match ev {
            ScreenEvent::Mount => self.request(fx),
            ScreenEvent::Tick(t) => {
                let minute = self.age_ms() / MINUTE_MS;
                self.now = t.ms;
                self.poll(fx);
                if self.landed.is_some() && t.ms.wrapping_sub(self.answered) >= REFRESH_MS { self.request(fx); }
                // The clock moves the "now" rule and ends programmes: the page redraws each minute.
                if self.age_ms() / MINUTE_MS != minute { fx.invalidate(Provenance::Input); }
                let (scroll, pan) = self.targets(self.selection(&cx.focus));
                self.scroll.step(scroll, STYLE.k_scroll, t.dt());
                self.pan.step(pan, STYLE.k_scroll, t.dt());
                let list = self.list_target(self.list_selection(&cx.focus));
                self.list_scroll.step(list, STYLE.k_scroll, t.dt());
                self.preview_tick(t.dt(), &cx.focus, fx);
                if self.jump.is_some_and(|at| self.focused_channel(&cx.focus) == Some(at)) { self.jump = None; }
                let open = self.typing.open();
                let step = self.typing.tick(t.ms, numbers(&self.lineup));
                self.take(step);
                self.poll_marks(fx);
                if open != self.typing.open() { fx.invalidate(Provenance::Input); }
                if self.picture() != self.hole { fx.invalidate(Provenance::Input); }
                if (self.scroll.pos - scroll).abs() > 0.25 || self.scroll.vel.abs() > 0.5
                    || (self.pan.pos - pan).abs() > 0.01 || self.pan.vel.abs() > 0.05
                    || (self.list_scroll.pos - list).abs() > 0.25 || self.list_scroll.vel.abs() > 0.5 {
                    fx.note(PresentEvent::Motion);
                }
            }
            ScreenEvent::Activate(key) => self.activate(*key, &cx.focus, fx),
            ScreenEvent::PressCommit(_) => {
                if let Some(key) = cx.focus.current.filter(|k| k.entry == self.entry) {
                    self.activate(key.elem, &cx.focus, fx);
                }
            }
            ScreenEvent::FocusMoved { .. } => fx.invalidate(Provenance::Input),
            ScreenEvent::PressHold(_) => match self.focused_channel(&cx.focus) {
                Some(channel) => self.toggle_favourite(channel, fx),
                None => return Handled::No,
            },
            ScreenEvent::Input(input) => match &input.kind {
                InputKind::Key { key, sym, edge, .. } if self.number_key(*key, *sym, *edge, &cx.focus) => {
                    fx.invalidate(Provenance::Input);
                }
                InputKind::Key { key: Key::Back, edge: Edge::Down, .. } => {
                    fx.push(Fx::App(AppFx::Content(ContentReq::Back)));
                }
                _ => return Handled::No,
            },
            _ => return Handled::No,
        }
        Handled::Yes
    }
}

impl<H: AppLike> Focusable<H> for LiveTvScreen {
    fn groups(&self, cx: &Cx<'_, H>, out: &mut Vec<GroupSpec>) {
        if !self.tools().is_empty() {
            // Entered on the switch for the view on show (`seat`), not on whichever was last.
            out.push(GroupSpec { id: TOOLS, kind: GroupKind::Row { wrap: false }, seat: Seat::Projected,
                reachable: AxisMask::BOTH, edge: [EdgeRule::Stop; 4], extent: self.tools_extent(cx.measure),
                len: self.tools().len(), elem: ElemKind::Control });
        }
        match self.content() {
            Some(GUIDE) => out.push(GroupSpec { id: GUIDE, kind: GroupKind::Free, seat: Seat::Remembered,
                reachable: AxisMask::BOTH, edge: [EdgeRule::Stop; 4],
                extent: Rect::new(MARGIN_X, ROWS_TOP, SCR_W - 2.0 * MARGIN_X, ROWS as f32 * ROW_PITCH),
                len: self.rows.len(), elem: ElemKind::Card }),
            Some(_) => out.push(GroupSpec { id: LIST, kind: GroupKind::Free, seat: Seat::Remembered,
                reachable: AxisMask::BOTH, edge: [EdgeRule::Stop; 4],
                extent: Rect::new(MARGIN_X, LIST_TOP, LIST_W, LIST_ROWS as f32 * LIST_PITCH),
                len: self.rows.len(), elem: ElemKind::Card }),
            None => {}
        }
    }
    fn group_of(&self, key: &u32, _: &Cx<'_, H>) -> Option<GroupId> { self.group(*key) }
    fn neighbour(&self, key: FocusKey<u32>, dir: Dir, _: &Cx<'_, H>) -> Step<u32> {
        let tools = self.tools();
        if let Some(i) = tools.iter().position(|&e| e == key.elem) {
            let next = match dir {
                Dir::Left => i.checked_sub(1),
                Dir::Right => (i + 1 < tools.len()).then_some(i + 1),
                _ => None,
            };
            return next.map_or(Step::Edge, |j| Step::Move(self.key(tools[j])));
        }
        if self.view == Show::Channels {
            let Some(channel) = self.row_of(key.elem) else { return Step::Edge };
            let next = match dir {
                Dir::Up => channel.checked_sub(1),
                Dir::Down => (channel + 1 < self.rows.len()).then_some(channel + 1),
                _ => None,
            };
            return next.map_or(Step::Edge, |c| Step::Move(self.key(Self::row_elem(c))));
        }
        let Some(cell) = self.cell(key.elem) else { return Step::Edge };
        let age = self.age_ms();
        let programmes = &self.rows[cell.channel].channel.programmes;
        let next = match (dir, cell.programme) {
            (Dir::Left, Some(i)) => (0..i).rev().find(|&j| programmes[j].end_ms > age)
                .map(|j| Cell { programme: Some(j), ..cell }),
            (Dir::Right, Some(i)) => (i + 1 < programmes.len()).then_some(Cell { programme: Some(i + 1), ..cell }),
            (Dir::Up, _) => cell.channel.checked_sub(1).map(|c| self.landing(c, self.cursor(cell))),
            (Dir::Down, _) => (cell.channel + 1 < self.rows.len())
                .then(|| self.landing(cell.channel + 1, self.cursor(cell))),
            _ => None,
        };
        next.map_or(Step::Edge, |c| Step::Move(self.key(self.elem(c))))
    }
    fn place(&self, key: &u32, cx: &Cx<'_, H>, at: At) -> Option<Placed> {
        if let Some(cell) = self.cell(*key) {
            let (scroll, pan) = if at == At::Drawn { (self.scroll.pos, self.pan.pos) }
                else { self.targets(self.selection(&cx.focus)) };
            // A cell off the window places as a sliver at its left edge, so it always has a rect.
            let rect = self.cell_rect(cell, scroll, pan)
                .unwrap_or_else(|| Rect::new(TIMELINE_X, self.row_y(cell.channel, scroll), SEAM, ROW_H));
            Some(Placed { rect, rest_rect: rect, clip: ROWS_CLIP, index: Some(*key - FIRST) })
        } else if self.group(*key) == Some(LIST) {
            let channel = self.row_of(*key)?;
            let scroll = if at == At::Drawn { self.list_scroll.pos } else { self.list_target(Some(channel)) };
            let rect = self.list_rect(channel, scroll);
            Some(Placed { rect, rest_rect: rect, clip: LIST_CLIP, index: Some(channel as u32) })
        } else if self.group(*key) == Some(TOOLS) {
            let rect = self.tool_rect(*key, cx.measure);
            let index = self.tools().iter().position(|e| e == key).map(|i| i as u32);
            Some(Placed { rect, rest_rect: rect, clip: Rect::FULL, index })
        } else { None }
    }
    fn reconcile(&self, want: FocusKey<u32>, cx: &Cx<'_, H>) -> FocusKey<u32> {
        if let Some(at) = self.jump.filter(|&at| at < self.rows.len()) {
            return self.key(match self.view {
                Show::Channels => Self::row_elem(at),
                Show::Guide => self.elem(self.landing(at, self.age_ms())),
            });
        }
        if self.group(want.elem).is_some() { return want; }
        // The selected programme has ended: what its channel airs now takes its place.
        match (self.view, self.lapsed(want.elem)) {
            (Show::Guide, Some(cell)) => self.key(self.elem(cell)),
            _ => self.seat_key(self.content(), cx),
        }
    }
    fn seat(&self, group: GroupId, _: Placed, cx: &Cx<'_, H>) -> FocusKey<u32> { self.seat_key(Some(group), cx) }
}

impl<H: AppLike> Screen<H> for LiveTvScreen {
    fn name(&self) -> &'static str { NAME }
    fn strip_reachable(&self) -> bool { true }
    fn as_any(&self) -> Option<&dyn std::any::Any> { Some(self) }
    fn links(&self, out: &mut Vec<Link>) {
        use crate::ui::containers::tabs::STRIP;
        // Down from the strip goes straight to the channels; Up from the channels' top reaches the
        // toolbar, and Up again the strip.
        match self.content() {
            Some(content) => {
                out.push(Link { from: STRIP, dir: Dir::Down, to: content });
                out.push(Link { from: content, dir: Dir::Up, to: TOOLS });
                out.push(Link { from: TOOLS, dir: Dir::Down, to: content });
            }
            None => out.push(Link { from: STRIP, dir: Dir::Down, to: TOOLS }),
        }
        out.push(Link { from: TOOLS, dir: Dir::Up, to: STRIP });
    }
    fn state(&self) -> &dyn LogicalState { self }
    fn crumb(&self, _: &Cx<'_, H>) -> Option<Cow<'_, str>> { None }
    fn prepare(&mut self, _: &mut Budget, _: &Cx<'_, H>) {}
    fn draw(&mut self, f: &mut DrawFrame<'_, '_, H>) {
        self.hole = self.picture();
        if self.hole {
            // The preview's picture is on the video plane UNDER this surface: clear the surface
            // transparent and lay the ground everywhere but the window (`gfx::frame_clear_through`).
            nj_gfx::gfx::frame_clear_through();
            let p = f.painter;
            for band in around(VIDEO) {
                let _scope = f.clip(p, band);
                self.ground.draw_default(p.clipped(band));
            }
        } else {
            self.ground.draw_default(f.painter);
        }
        self.ground_ready = f.page_alpha >= 0.995;
        self.draw_page(f);
        if self.typing.open() {
            let reach = self.typing.best(numbers(&self.lineup)).map(|at| self.lineup[at].movie.title.as_str());
            channel_entry::draw(f.painter, &self.typing, reach, f.measure);
        }
    }
    fn ground_ready(&self) -> bool { self.ground_ready }
    fn render(&self) -> RenderStrategy { RenderStrategy::Page }
}

impl LogicalState for LiveTvScreen {
    fn write(&self, c: &mut Canon) {
        c.u32(u32::from(self.sid.raw())).bool(self.receipt.is_some()).bool(self.failed)
            .option(self.landed.map(|at| self.now.wrapping_sub(at)), |c, age| { c.u32(age); })
            .bool(self.view == Show::Guide).u64(self.read_unix_s as u64).u64(self.offset_s as u64)
            .u32(self.lineup.len() as u32);
        for row in &self.lineup {
            let ch = &row.channel;
            c.str(&ch.item.id).str(&row.movie.title).str(&ch.number).bool(ch.favourite).str(&row.movie.thumb)
                .u32(ch.programmes.len() as u32);
            for p in &ch.programmes { c.str(&p.name).u64(p.start_ms as u64).u64(p.end_ms as u64); }
        }
        c.f32(self.scroll.pos).f32(self.scroll.vel).f32(self.pan.pos).f32(self.pan.vel)
            .f32(self.list_scroll.pos).f32(self.list_scroll.vel);
        c.bool(self.favourites_only);
        c.str(self.typing.typed()).option(self.jump, |c, at| { c.u32(at as u32); });
    }
    fn probe(&self, out: &mut String) {
        let programmes: usize = self.rows.iter().map(|r| r.channel.programmes.len()).sum();
        let view = match self.view { Show::Channels => "channels", Show::Guide => "guide" };
        out.push_str(&format!("livetv view={view} channels={} programmes={}", self.rows.len(), programmes));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR_MS: i64 = 60 * MINUTE_MS;

    fn programme(name: &str, start_min: i64, end_min: i64) -> Programme {
        Programme { name: name.into(), overview: format!("About {name}."), start_ms: start_min * MINUTE_MS,
            end_ms: end_min * MINUTE_MS }
    }

    fn channel() -> Channel {
        Channel { number: "7".into(), programmes: vec![programme("News", -40, 20), programme("Weather", 20, 30)],
            ..Default::default() }
    }

    fn clock(ms: i64) -> String { format!("@{}", ms / MINUTE_MS) }

    #[test]
    fn the_readout_names_the_programme_its_channel_times_and_what_is_left() {
        let _lock = nj_base::testlock::serial();
        let ch = channel();
        let r = readout(&ch, "Seven", ch.programmes.first(), 0, clock);
        assert_eq!(r.title, "News");
        assert_eq!(r.meta, format!("7  ·  Seven  ·  @-40 – @20  ·  {}", crate::ui::fmt::time_left(20 * MINUTE_MS)));
        assert_eq!(r.overview, "About News.");
        // A programme yet to start says how soon.
        let r = readout(&ch, "Seven", ch.programmes.get(1), 0, clock);
        assert_eq!(r.meta, format!("7  ·  Seven  ·  @20 – @30  ·  {}", msg::jellyfin_livetv_starts_in(20)));
        // The guide ages without a refetch: once News ends, Weather is on with its time left.
        let r = readout(&ch, "Seven", ch.programmes.get(1), 25 * MINUTE_MS, clock);
        assert_eq!(r.meta, format!("7  ·  Seven  ·  @20 – @30  ·  {}", crate::ui::fmt::time_left(5 * MINUTE_MS)));
        // A channel with no programme reads as itself.
        let r = readout(&ch, "Seven", None, 0, clock);
        assert_eq!((r.title.as_str(), r.meta), ("Seven", format!("7  ·  {}", msg::jellyfin_livetv_nothing_on())));
    }

    /// The axis starts on the half hour of the TV's own clock: a zone off UTC by a quarter hour
    /// moves it.
    #[test]
    fn the_axis_starts_on_the_local_half_hour() {
        let read = 1_765_000_000 - 1_765_000_000 % 1800 + 10 * 60; // ten minutes past a UTC half hour
        assert_eq!(origin_ms(read, 0, 0), -10 * MINUTE_MS);
        assert_eq!(origin_ms(read, 0, 25 * MINUTE_MS), 20 * MINUTE_MS);
        assert_eq!(origin_ms(read, 45 * 60, 0), -25 * MINUTE_MS);
        assert_eq!(origin_ms(read, 11 * 3600, 0), -10 * MINUTE_MS);
    }

    /// The window holds still for the first hour and a half's starts, then follows a half hour at
    /// a time, so the selected programme's start is always on screen.
    #[test]
    fn the_window_follows_the_selection_in_half_hours() {
        assert_eq!(window_left(-HOUR_MS), 0);
        assert_eq!(window_left(LEAD_MS), 0);
        assert_eq!(window_left(LEAD_MS + MINUTE_MS), HALF_HOUR_MS);
        assert_eq!(window_left(LEAD_MS + HALF_HOUR_MS), HALF_HOUR_MS);
        assert_eq!(window_left(5 * HOUR_MS), 4 * HOUR_MS);
        for ahead in (0..10 * HOUR_MS).step_by(7 * MINUTE_MS as usize) {
            let left = window_left(ahead);
            assert!(left <= ahead && ahead - left <= LEAD_MS && left % HALF_HOUR_MS == 0, "{ahead}: window at {left}");
        }
    }

    #[test]
    fn the_window_tunes_a_channel_only_once_the_selection_rests_on_it() {
        let dwell = crate::player::preview::DWELL_S;
        assert_eq!(preview_step(None, Some("a"), false, false, dwell / 2.0), PreviewStep::Rest);
        assert_eq!(preview_step(None, Some("a"), false, false, dwell), PreviewStep::Start);
        assert_eq!(preview_step(Some("a"), Some("a"), true, false, 0.0), PreviewStep::Hold, "it plays on");
        assert_eq!(preview_step(Some("a"), Some("b"), true, false, 0.0), PreviewStep::Stop, "the selection moved");
        assert_eq!(preview_step(Some("a"), None, true, false, 0.0), PreviewStep::Stop, "the guide has no window");
        assert_eq!(preview_step(None, Some("b"), true, false, dwell), PreviewStep::Hold,
            "the stopped preview still holds the engine");
        assert_eq!(preview_step(None, Some("dead"), false, true, dwell), PreviewStep::Hold,
            "a channel the machine refuses is never asked for");
        assert_eq!(preview_step(None, None, false, false, dwell), PreviewStep::Hold);
    }

    #[test]
    fn a_rest_is_on_one_channel_and_moving_on_starts_it_again() {
        let mut rest = Rest::default();
        let frame = 1.0 / 60.0;
        for channel in ["a", "b", "c"] {
            for _ in 0..(1.0 / frame) as usize { rest.count(Some(channel), frame, &mut |_| {}); }
        }
        assert!(rest.with(Some("c"), frame) < crate::player::preview::DWELL_S,
            "a second on each of three channels is no rest on any");
        assert!(rest.with(Some("d"), frame) <= REST_STEP, "a new channel starts from nothing");
        for _ in 0..(1.5 / frame) as usize { rest.count(Some("c"), frame, &mut |_| {}); }
        assert!(rest.with(Some("c"), frame) >= crate::player::preview::DWELL_S);
        rest.clear();
        assert!(rest.with(Some("c"), frame) <= REST_STEP);
    }

    #[test]
    fn a_tick_after_an_idle_stretch_does_not_count_as_a_rest() {
        let mut rested = 0.0;
        rested += rest_step(30.0);
        assert_eq!(preview_step(None, Some("passed"), false, false, rested), PreviewStep::Rest,
            "a channel a key press only passed through is not tuned");
        for _ in 0..((crate::player::preview::DWELL_S / (1.0 / 60.0)) as usize + 1) { rested += rest_step(1.0 / 60.0); }
        assert_eq!(preview_step(None, Some("passed"), false, false, rested), PreviewStep::Start);
    }

    #[test]
    fn the_window_is_16_by_9_beside_the_list_and_the_ground_covers_the_rest() {
        assert!(VIDEO.x >= MARGIN_X + LIST_W && VIDEO.x + VIDEO.w <= SCR_W - MARGIN_X + 0.5);
        assert!((VIDEO.w / VIDEO.h - 16.0 / 9.0).abs() < 0.01, "{VIDEO:?}");
        let area: f32 = around(VIDEO).map(|r| r.w * r.h).sum();
        assert!((area + VIDEO.w * VIDEO.h - SCR_W * SCR_H).abs() < 1.0, "the bands and the hole tile the screen");
        for band in around(VIDEO) {
            assert!(band.intersect(VIDEO).w <= 0.0 || band.intersect(VIDEO).h <= 0.0, "{band:?} covers the window");
        }
    }

    fn guide(read_unix_s: i64, channels: Vec<Channel>) -> LiveTvScreen {
        let mut screen = LiveTvScreen::new(EntryId(7), ServerId::UNSET);
        screen.landed = Some(0);
        screen.read_unix_s = read_unix_s;
        screen.lineup = channels.into_iter().enumerate().map(|(at, channel)| Row { movie: PmsMovie::default(), channel, at }).collect();
        screen.show();
        screen
    }

    /// Every cell on the guide is found again from the element that keys it — the round trip focus,
    /// OK and the readout all ride on — whatever minute its programme starts on.
    #[test]
    fn every_cell_is_found_again_from_its_element() {
        let empty = Channel::default();
        for read in [1_765_092_600, 1_765_092_600 + 59 * 60, 1_765_000_000] {
            let screen = guide(read, vec![channel(), empty.clone(), channel()]);
            for c in 0..screen.rows.len() {
                for cell in screen.cells(c) {
                    let elem = screen.elem(cell);
                    assert!(elem < crate::ui::dispatch::STRIP_BASE && elem != RETRY);
                    assert_eq!(screen.cell(elem), Some(cell), "read {read}, element {elem}");
                }
            }
        }
    }

    /// A channel list row and a guide cell never share an element, whatever minute a programme
    /// starts on, so each view's group, OK and the handoff between views read the right one.
    #[test]
    fn a_list_row_is_never_a_guide_cell() {
        let empty = Channel::default();
        for read in [1_765_092_600, 1_765_000_000, (SLOT_SPAN - 1) * 60, SLOT_SPAN * 60 - 30 * 60] {
            let screen = guide(read, vec![channel(), empty.clone(), channel()]);
            for c in 0..screen.rows.len() {
                let row = LiveTvScreen::row_elem(c);
                assert!(row < crate::ui::dispatch::STRIP_BASE);
                assert_eq!(screen.row_of(row), Some(c));
                assert_eq!(screen.cell(row), None, "read {read}: row {c} reads as a cell");
                for cell in screen.cells(c) {
                    assert_eq!(screen.row_of(screen.elem(cell)), None, "read {read}: {cell:?} reads as a row");
                }
            }
            assert_eq!(screen.row_of(LiveTvScreen::row_elem(3)), None);
        }
    }

    /// A channel row says what is on with the time left; with nothing on, what starts next; and a
    /// channel without programme information is still listed, by name.
    #[test]
    fn a_channel_offers_its_programme_on_now_and_the_ones_after() {
        let later = Channel { programmes: vec![programme("Soon", 10, 40), programme("After", 40, 70)], ..Default::default() };
        let screen = guide(1_765_092_600, vec![channel(), later, Channel::default()]);
        let (now, after) = screen.now_and_later(0);
        assert_eq!(now.map(|p| p.name.as_str()), Some("News"));
        assert_eq!(after.map(|p| p.name.as_str()).collect::<Vec<_>>(), ["Weather"]);
        let (now, after) = screen.now_and_later(1);
        assert_eq!(now, None);
        assert_eq!(after.map(|p| p.name.as_str()).collect::<Vec<_>>(), ["Soon", "After"]);
        let (now, after) = screen.now_and_later(2);
        assert_eq!((now, after.count()), (None, 0));
    }

    /// The tab opens on the channel list; the toolbar switches between the views and back, and each
    /// view's controls belong to it alone.
    #[test]
    fn the_toolbar_switches_views_and_each_view_owns_its_elements() {
        let screen = guide(1_765_092_600, vec![channel(), channel()]);
        assert_eq!(screen.view, Show::Channels);
        assert_eq!(screen.tools(), &[SHOW_CHANNELS, SHOW_GUIDE]);
        assert!(screen.tool_checked(SHOW_CHANNELS) && !screen.tool_checked(SHOW_GUIDE));
        assert_eq!(screen.group(LiveTvScreen::row_elem(1)), Some(LIST));
        let cell = screen.landing(1, 0);
        assert_eq!(screen.group(screen.elem(cell)), None);
        let mut guide_view = guide(1_765_092_600, vec![channel(), channel()]);
        guide_view.view = Show::Guide;
        assert_eq!(guide_view.group(guide_view.elem(cell)), Some(GUIDE));
        assert_eq!(guide_view.group(LiveTvScreen::row_elem(1)), None);
        assert!(guide_view.tool_checked(SHOW_GUIDE));
        // No channels: the toolbar is Retry alone.
        let none = guide(1_765_092_600, vec![]);
        assert_eq!(none.tools(), &[RETRY]);
    }

    /// A channel number typed while the channels have focus selects that channel: at once when no
    /// other number goes on from it, else on OK. BACK drops the digits without leaving the tab, and
    /// a key's release does not undo its press. On the toolbar, digits are not number entry's.
    #[test]
    fn typing_a_number_selects_its_channel() {
        let numbered = |n: &str| Channel { number: n.into(), ..channel() };
        let mut screen = guide(1_765_092_600, vec![numbered("1"), numbered("12"), numbered("3")]);
        let on = |elem| FocusRead { current: Some(FocusKey { entry: EntryId(7), elem }), ..Default::default() };
        let row = on(LiveTvScreen::row_elem(2));
        let digit = |d: char| d as u32;
        assert!(screen.number_key(Key::Other, digit('1'), Edge::Down, &row));
        assert_eq!(screen.jump, None, "1 may still be 12");
        assert!(screen.number_key(Key::Other, digit('2'), Edge::Down, &row));
        assert!(screen.number_key(Key::Other, digit('2'), Edge::Up, &row));
        assert_eq!(screen.jump, Some(1));
        assert!(screen.number_key(Key::Other, digit('1'), Edge::Down, &row));
        assert!(screen.number_key(Key::Ok, 0, Edge::Down, &row));
        assert_eq!(screen.jump, Some(0), "OK takes the exact number");
        assert!(screen.number_key(Key::Other, digit('3'), Edge::Down, &row));
        assert_eq!(screen.jump, Some(2));
        assert!(screen.number_key(Key::Other, digit('1'), Edge::Down, &row));
        assert!(screen.number_key(Key::Back, 0, Edge::Down, &row), "BACK answers the digits");
        assert!(!screen.typing.open());
        assert!(!screen.number_key(Key::Other, digit('1'), Edge::Down, &on(SHOW_GUIDE)));
    }

    struct TestHost;
    impl nj_machine::machine::Host for TestHost {
        type Arg = crate::ui::fixture::FixtureArg;
        type Fx = AppFx;
        type Msg = crate::screens::registry::AppMsg;
        type Elem = u32;
        type Views<'a> = ();
        type Init = crate::ui::fixture::FixtureArg;
        type Memory = ();
    }

    /// Runs `f` with an `Effects` for [`TestHost`] and answers the favourite marks it sent.
    fn marks_sent(f: impl FnOnce(&mut Effects<'_, TestHost>)) -> Vec<(String, bool)> {
        let mut out = Vec::new();
        let mut present = nj_machine::present::Present::new();
        f(&mut Effects::new(&mut out, nj_machine::machine::MachineId::Session, &mut present));
        out.into_iter().filter_map(|e| match e.fx {
            Fx::App(AppFx::LiveFavourite { channel, on, .. }) => Some((channel, on)),
            _ => None,
        }).collect()
    }

    fn named(id: &str, number: &str, favourite: bool) -> Channel {
        Channel { item: crate::jf::models::BaseItemDto { id: id.into(), ..Default::default() }, number: number.into(),
            favourite, ..channel() }
    }

    fn ids(screen: &LiveTvScreen) -> Vec<&str> { screen.rows.iter().map(|r| r.channel.item.id.as_str()).collect() }

    /// The Favourites switch is offered once a channel is a favourite, shows only those, and lets
    /// go of the filter when the last is unmarked.
    #[test]
    fn the_favourites_switch_shows_only_the_favourite_channels() {
        let mut screen = guide(1_765_092_600, vec![named("a", "1", false), named("b", "2", false)]);
        assert_eq!(screen.tools(), &[SHOW_CHANNELS, SHOW_GUIDE], "no favourite, no switch");
        let sent = marks_sent(|fx| screen.toggle_favourite(1, fx));
        assert_eq!(sent, [("b".to_owned(), true)]);
        assert_eq!(screen.tools(), &[SHOW_CHANNELS, SHOW_GUIDE, SHOW_FAVOURITES]);
        marks_sent(|fx| screen.filter(true, fx));
        assert!(screen.tool_checked(SHOW_FAVOURITES));
        assert_eq!(ids(&screen), ["b"]);
        let sent = marks_sent(|fx| screen.toggle_favourite(0, fx));
        assert_eq!(sent, [("b".to_owned(), false)]);
        assert!(!screen.favourites_only, "no favourite left to show");
        assert_eq!(ids(&screen), ["a", "b"]);
    }

    /// A mark the server refuses is put back.
    #[test]
    fn a_refused_mark_is_put_back() {
        let mut screen = guide(1_765_092_600, vec![named("a", "1", false)]);
        marks_sent(|fx| screen.toggle_favourite(0, fx));
        assert!(screen.rows[0].channel.favourite);
        screen.marks.0.send(("a".into(), true, false)).unwrap();
        marks_sent(|fx| screen.poll_marks(fx));
        assert!(!screen.rows[0].channel.favourite && !screen.lineup[0].channel.favourite);
    }

    /// A number typed under the Favourites filter reaches any channel: one the filter hides shows
    /// every channel again and selects it.
    #[test]
    fn a_number_typed_under_the_filter_reaches_a_hidden_channel() {
        let mut screen = guide(1_765_092_600, vec![named("a", "1", false), named("b", "2", true)]);
        marks_sent(|fx| screen.filter(true, fx));
        assert_eq!(ids(&screen), ["b"]);
        let row = FocusRead { current: Some(FocusKey { entry: EntryId(7), elem: LiveTvScreen::row_elem(0) }),
            ..Default::default() };
        assert!(screen.number_key(Key::Other, '1' as u32, Edge::Down, &row));
        assert!(!screen.favourites_only);
        assert_eq!(screen.jump, Some(0));
        assert_eq!(ids(&screen), ["a", "b"]);
    }

    /// The star rasterizes at the size the tab draws it, with full ink and a clear border.
    #[test]
    fn the_star_rasterizes_clean() {
        let px = STAR as i32;
        let rgba = nj_gfx::svg::rasterize(include_str!("../../../assets/icons/star.svg"), px, px).expect("star");
        let alpha = |x: i32, y: i32| rgba[((y * px + x) * 4 + 3) as usize];
        assert_eq!((0..px).flat_map(|y| (0..px).map(move |x| alpha(x, y))).max(), Some(255));
        assert!((0..px).all(|i| alpha(i, 0) == 0 && alpha(0, i) == 0 && alpha(px - 1, i) == 0));
    }

    /// Moving between channels lands on what airs at the selection's time, as down a printed guide.
    #[test]
    fn a_channel_change_lands_on_the_programme_airing_at_the_selection() {
        let ps = [programme("Ended", -90, -30), programme("A", -30, 30), programme("B", 30, 90), programme("C", 90, 150)];
        assert_eq!(programme_at(&ps, 0, 0), Some(1));
        assert_eq!(programme_at(&ps, 45 * MINUTE_MS, 0), Some(2));
        // An ended programme is not on the guide, even at its own time.
        assert_eq!(programme_at(&ps, -HOUR_MS, 0), Some(1));
        // Past the schedule: its last programme; in a gap: the next one.
        assert_eq!(programme_at(&ps, 10 * HOUR_MS, 0), Some(3));
        let gap = [programme("A", -30, 0), programme("B", 30, 60)];
        assert_eq!(programme_at(&gap, 10 * MINUTE_MS, 0), Some(1));
        // Nothing left on: no programme.
        assert_eq!(programme_at(&ps[..1], 0, 0), None);
    }
}
