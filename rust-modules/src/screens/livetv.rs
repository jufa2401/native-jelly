//! The Live TV tab: the programme guide of the signed-in Jellyfin server as a timeline — one row a
//! channel in the server's channel order, its number and logo at the left, and its programmes laid
//! along a time axis two hours wide — under a readout of the selected programme: its name, its
//! channel, its times, how long is left in it (or until it starts), and what it is about. Pressing
//! any programme watches its channel now: a channel plays live, and the guide offers no recordings.
//!
//! Left and Right walk a channel's programmes, and the window follows in half-hour steps once the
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
use crate::ui::widgets::{self, Art, Button};
use crate::ui::{Env, Painter, Rect, View};
use nj_machine::machine::{Canon, Cx, Edge, Effects, EntryId, FocusKey, FocusRead, Fx, GroupId, Handled,
    InputKind, Key, LogicalState, Machine, Measure};
use nj_machine::present::{PresentEvent, Provenance};
use nj_platform::i18n::msg;

pub(crate) const NAME: &str = "livetv";
pub(crate) const SHAPE: &str = "LiveTv{sid:u32,busy:bool,failed:bool,age:?u32,read:i64,offset:i64,channels:[{id:str,name:str,number:str,thumb:str,programmes:[{name:str,start:i64,end:i64}]}],scroll:f32,velocity:f32,pan:f32,pan_velocity:f32}";

/// How old the guide may grow before it is read again.
pub(crate) const REFRESH_MS: u32 = 5 * 60 * 1000;

const TOOLS: GroupId = GroupId(1);
const GUIDE: GroupId = GroupId(2);
const RETRY: u32 = 12;
/// A cell's element is `FIRST + (channel << SLOT_BITS | slot)`: the slot is the minute its
/// programme starts (Unix minutes, wrapped to [`SLOT_BITS`] — unique across a guide far shorter
/// than the two years that takes to wrap), or [`WHOLE`] for a channel with no programmes.
const FIRST: u32 = 32;
const SLOT_BITS: u32 = 20;
const SLOT_MASK: u32 = (1 << SLOT_BITS) - 1;
const WHOLE: u32 = SLOT_MASK;
/// Channels past this many have no element to key them by (the strip's namespace starts above).
const MAX_CHANNELS: usize = ((crate::ui::dispatch::STRIP_BASE - FIRST) >> SLOT_BITS) as usize;

const HEADER: f32 = widgets::TOP_BAR_BOTTOM + space::LG;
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
/// The channel column: its number, then its logo on a card.
const NUMBER_W: f32 = 84.0;
const LOGO_W: f32 = 148.0;
const TIMELINE_X: f32 = MARGIN_X + NUMBER_W + LOGO_W + space::SM;
const TIMELINE_W: f32 = SCR_W - MARGIN_X - TIMELINE_X;
/// The seam between two cells, a cell's inner margin and its corner.
const SEAM: f32 = 4.0;
const CELL_PAD: f32 = space::SM;
const CELL_RADIUS: f32 = 10.0;
/// A half-hour mark's label box on the axis.
const MARK_W: f32 = 160.0;

const MINUTE_MS: i64 = 60_000;
const HALF_HOUR_MS: i64 = 30 * MINUTE_MS;
/// How much time the timeline spans across the screen.
const WINDOW_MS: i64 = 4 * HALF_HOUR_MS;
/// The window holds still while the selection starts within this long of its left edge.
const LEAD_MS: i64 = WINDOW_MS - 2 * HALF_HOUR_MS;
const PX_PER_MS: f32 = TIMELINE_W / WINDOW_MS as f32;

/// One channel as the tab holds it: the catalog row its logo draws and its play starts from, and
/// the guide's programmes.
struct Row {
    movie: PmsMovie,
    channel: Channel,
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
    rows: Vec<Row>,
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
    /// The rows' vertical scroll (px), and the window's left edge (minutes after the axis origin).
    scroll: crate::ui::Spring,
    pan: crate::ui::Spring,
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

impl LiveTvScreen {
    pub(crate) fn new(entry: EntryId, sid: ServerId) -> Self {
        Self { entry, sid, rows: Vec::new(), receipt: None, failed: false, landed: None, answered: 0, read_unix_s: 0,
            offset_s: 0, now: 0, ground: RouteGround::new(), ground_ready: false,
            scroll: crate::ui::Spring::at(0.0), pan: crate::ui::Spring::at(0.0) }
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
        ((self.read_unix_s + p.start_ms.div_euclid(1000)).div_euclid(60) as u32) & SLOT_MASK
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
    fn landing(&self, channel: usize, at: i64) -> Cell {
        let programmes = &self.rows[channel].channel.programmes;
        Cell { channel, programme: programme_at(programmes, at, self.age_ms()) }
    }

    /// The selection's time: where its programme starts, or now for one already airing.
    fn cursor(&self, cell: Cell) -> i64 {
        self.programme(cell).map_or(self.age_ms(), |p| p.start_ms.max(self.age_ms()))
    }

    /// The focus log's fields for this page (`app::bridge::page_probe`): the guide's selected
    /// channel and programme (`-` for none), or `-1` for both while focus is off the guide.
    pub(crate) fn focus_word(&self, focus: Option<FocusKey<u32>>) -> String {
        match self.focused(focus) {
            Some(cell) => format!(" ch={} prog={}", cell.channel,
                cell.programme.map_or_else(|| "-".to_owned(), |i| i.to_string())),
            None => " ch=-1 prog=-1".to_owned(),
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
                self.rows = guide.channels.into_iter().take(MAX_CHANNELS).map(|channel| Row {
                    movie: crate::catalog_fetch::jf_row::row(&channel.item, self.sid, 0),
                    channel,
                }).collect();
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

    fn retry_rect(&self, measure: &dyn Measure) -> Rect {
        let w = Button::pill_w_measured(msg::settings_retry_c(), size::BODY, false, false, measure);
        Rect::new(SCR_W - MARGIN_X - w, HEADER, w, 64.0)
    }

    /// The Retry control stands in for the guide while there are no channels to show.
    fn has_retry(&self) -> bool { self.rows.is_empty() && self.landed.is_some() }

    fn group(&self, elem: u32) -> Option<GroupId> {
        if elem == RETRY && self.has_retry() { return Some(TOOLS); }
        self.cell(elem).map(|_| GUIDE)
    }

    fn seat_key<H: AppLike>(&self, cx: &Cx<'_, H>) -> FocusKey<u32> {
        if self.rows.is_empty() { return self.key(RETRY); }
        let cell = self.selection(&cx.focus).unwrap_or_else(|| self.landing(0, self.age_ms()));
        self.key(self.elem(cell))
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

    fn activate<H: AppLike>(&mut self, elem: u32, fx: &mut Effects<'_, H>) {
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
        if elem == RETRY {
            self.request(fx);
            return;
        }
        let Some(row) = self.cell(elem).and_then(|c| self.rows.get(c.channel)) else { return };
        if row.movie.part.is_empty() { return; }
        fx.push(Fx::App(AppFx::Content(ContentReq::Play {
            play: PlayIntent::Movie(row.movie.clone()), resume_ns: 0, tracks: None,
        })));
    }

    fn draw_channel(&self, p: Painter, channel: usize, measure: &dyn Measure) {
        let row = &self.rows[channel];
        let y = self.row_y(channel, self.scroll.pos);
        if !row.channel.number.is_empty() {
            let number = measure.fit_line(&row.channel.number, NUMBER_W - space::SM, size::LABEL, true);
            Label::new(number.as_ptr(), size::LABEL, theme::TEXT_SECONDARY).bold()
                .draw(p, Rect::new(MARGIN_X, y, NUMBER_W - space::SM, ROW_H));
        }
        let logo = Rect::new(MARGIN_X + NUMBER_W, y, LOGO_W, ROW_H);
        card_row::draw_tile(p, Art::Poster(Some(tile_facts::of(&row.movie))), logo, 1.0, &STYLE, None);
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

    fn draw_page<H: AppLike>(&mut self, f: &mut DrawFrame<'_, '_, H>) {
        let focused = self.focused(f.focus.current);
        let focus_elem = f.focus.current.filter(|k| k.entry == self.entry).map(|k| k.elem);
        let p = f.painter.alpha(f.page_alpha);
        let width = SCR_W - 2.0 * MARGIN_X;
        let heading_w = if self.has_retry() { self.retry_rect(f.measure).x - MARGIN_X - space::LG } else { width };
        let heading = f.measure.fit_line(msg::widgets_player_live_tv(), heading_w, size::LABEL, true);
        Label::new(heading.as_ptr(), size::LABEL, theme::TEXT_SECONDARY).bold()
            .draw(p, Rect::new(MARGIN_X, HEADER, heading_w, 64.0));
        if self.has_retry() {
            let rect = self.retry_rect(f.measure);
            let on = focus_elem == Some(RETRY);
            let scale = if on { widgets::CTRL_FOCUS_SCALE * press_scale(f.press.scale) } else { 1.0 };
            Button::new(msg::settings_retry_c().as_ptr(), size::BODY, rect)
                .palette(self.ground.palette()).focused(on).scale(scale).draw(&Env::inert(), p);
            if f.records_stops() { f.stop(p, Stop { key: self.key(RETRY), rect: rect.scaled(scale), rest_rect: rect,
                clip: Rect::FULL, hover: Hover::Focus, activate: Activate::Press }); }
        }
        // Before the guide first takes focus the readout is the first channel's programme on now.
        let shown = self.selection(&f.focus).or_else(|| (!self.rows.is_empty()).then(|| self.landing(0, self.age_ms())));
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
        } else {
            TextView::new(self.status(), size::BODY, theme::TEXT_READING).with_measure(f.measure)
                .max_lines(3).draw(p, Rect::new(MARGIN_X, TITLE + space::MD, width, 160.0));
        }
        if self.rows.is_empty() { return; }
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
                if (self.scroll.pos - scroll).abs() > 0.25 || self.scroll.vel.abs() > 0.5
                    || (self.pan.pos - pan).abs() > 0.01 || self.pan.vel.abs() > 0.05 {
                    fx.note(PresentEvent::Motion);
                }
            }
            ScreenEvent::Activate(key) => self.activate(*key, fx),
            ScreenEvent::PressCommit(_) => {
                if let Some(key) = cx.focus.current.filter(|k| k.entry == self.entry) {
                    self.activate(key.elem, fx);
                }
            }
            ScreenEvent::FocusMoved { .. } => fx.invalidate(Provenance::Input),
            ScreenEvent::Input(input) => match &input.kind {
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
        if self.has_retry() {
            out.push(GroupSpec { id: TOOLS, kind: GroupKind::Row { wrap: false }, seat: Seat::First,
                reachable: AxisMask::BOTH, edge: [EdgeRule::Stop; 4], extent: self.retry_rect(cx.measure),
                len: 1, elem: ElemKind::Control });
        }
        if !self.rows.is_empty() {
            out.push(GroupSpec { id: GUIDE, kind: GroupKind::Free, seat: Seat::Remembered,
                reachable: AxisMask::BOTH, edge: [EdgeRule::Stop; 4],
                extent: Rect::new(MARGIN_X, ROWS_TOP, SCR_W - 2.0 * MARGIN_X, ROWS as f32 * ROW_PITCH),
                len: self.rows.len(), elem: ElemKind::Card });
        }
    }
    fn group_of(&self, key: &u32, _: &Cx<'_, H>) -> Option<GroupId> { self.group(*key) }
    fn neighbour(&self, key: FocusKey<u32>, dir: Dir, _: &Cx<'_, H>) -> Step<u32> {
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
        } else if self.group(*key) == Some(TOOLS) {
            let rect = self.retry_rect(cx.measure);
            Some(Placed { rect, rest_rect: rect, clip: Rect::FULL, index: Some(0) })
        } else { None }
    }
    fn reconcile(&self, want: FocusKey<u32>, cx: &Cx<'_, H>) -> FocusKey<u32> {
        if self.group(want.elem).is_some() { return want; }
        // The selected programme has ended: what its channel airs now takes its place.
        match self.lapsed(want.elem) {
            Some(cell) => self.key(self.elem(cell)),
            None => self.seat_key(cx),
        }
    }
    fn seat(&self, _: GroupId, _: Placed, cx: &Cx<'_, H>) -> FocusKey<u32> { self.seat_key(cx) }
}

impl<H: AppLike> Screen<H> for LiveTvScreen {
    fn name(&self) -> &'static str { NAME }
    fn strip_reachable(&self) -> bool { true }
    fn as_any(&self) -> Option<&dyn std::any::Any> { Some(self) }
    fn links(&self, out: &mut Vec<Link>) {
        use crate::ui::containers::tabs::STRIP;
        let below = if self.rows.is_empty() { TOOLS } else { GUIDE };
        out.push(Link { from: STRIP, dir: Dir::Down, to: below });
        out.push(Link { from: below, dir: Dir::Up, to: STRIP });
    }
    fn state(&self) -> &dyn LogicalState { self }
    fn crumb(&self, _: &Cx<'_, H>) -> Option<Cow<'_, str>> { None }
    fn prepare(&mut self, _: &mut Budget, _: &Cx<'_, H>) {}
    fn draw(&mut self, f: &mut DrawFrame<'_, '_, H>) {
        self.ground.draw_default(f.painter);
        self.ground_ready = f.page_alpha >= 0.995;
        self.draw_page(f);
    }
    fn ground_ready(&self) -> bool { self.ground_ready }
    fn render(&self) -> RenderStrategy { RenderStrategy::Page }
}

impl LogicalState for LiveTvScreen {
    fn write(&self, c: &mut Canon) {
        c.u32(u32::from(self.sid.raw())).bool(self.receipt.is_some()).bool(self.failed)
            .option(self.landed.map(|at| self.now.wrapping_sub(at)), |c, age| { c.u32(age); })
            .u64(self.read_unix_s as u64).u64(self.offset_s as u64)
            .u32(self.rows.len() as u32);
        for row in &self.rows {
            let ch = &row.channel;
            c.str(&ch.item.id).str(&row.movie.title).str(&ch.number).str(&row.movie.thumb)
                .u32(ch.programmes.len() as u32);
            for p in &ch.programmes { c.str(&p.name).u64(p.start_ms as u64).u64(p.end_ms as u64); }
        }
        c.f32(self.scroll.pos).f32(self.scroll.vel).f32(self.pan.pos).f32(self.pan.vel);
    }
    fn probe(&self, out: &mut String) {
        let programmes: usize = self.rows.iter().map(|r| r.channel.programmes.len()).sum();
        out.push_str(&format!("livetv channels={} programmes={}", self.rows.len(), programmes));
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

    fn guide(read_unix_s: i64, channels: Vec<Channel>) -> LiveTvScreen {
        let mut screen = LiveTvScreen::new(EntryId(7), ServerId::UNSET);
        screen.landed = Some(0);
        screen.read_unix_s = read_unix_s;
        screen.rows = channels.into_iter().map(|channel| Row { movie: PmsMovie::default(), channel }).collect();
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
