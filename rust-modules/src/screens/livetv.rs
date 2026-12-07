//! The Live TV tab: every channel of the signed-in Jellyfin server as a grid of logo cards, in the
//! server's channel order, under a readout of the selected channel — what is on it now, how long
//! is left, and what comes next. Pressing a channel watches it; there is no channel page.
//!
//! The guide is read on mount and again once it is [`REFRESH_MS`] old (programmes change on the
//! half hour). Programme times arrive relative to the moment the guide was read
//! ([`crate::jf::livetv::Programme`]), and the screen keeps only the tick it landed on, so the
//! readout needs no wall clock and no time zone.
use std::borrow::Cow;
use std::sync::mpsc::{self, Receiver, TryRecvError};

use crate::catalog::ServerId;
use crate::catalog_fetch::PmsMovie;
use crate::jf::livetv::{Channel, Error, Programme};
use crate::screens::registry::{tile_facts, AppFx, AppLike, ContentReq, HomeTab, PlayIntent};
use crate::ui::card_row::{self, TileLabel};
use crate::ui::consts::{CARD_H, MARGIN_X, SCR_H, SCR_W};
use crate::ui::frame::Budget;
use crate::ui::label::{Label, VAlign};
use crate::ui::poster_grid::{self, COLS, STYLE};
use crate::ui::route_screen::RouteGround;
use crate::ui::screen::{Activate, At, AxisMask, Dir, DrawFrame, EdgeRule, ElemKind, Focusable, GroupKind,
    GroupSpec, Hover, Link, Placed, RenderStrategy, Screen, ScreenEvent, Seat, Step, Stop};
use crate::ui::text_view::TextView;
use crate::ui::theme::{self, size, space};
use crate::ui::widgets::{self, Art, Button};
use crate::ui::{Env, Painter, Rect, View};
use nj_machine::machine::{Canon, Cx, Edge, Effects, EntryId, FocusKey, Fx, GroupId, Handled, InputKind,
    Key, LogicalState, Machine, Measure};
use nj_machine::present::{PresentEvent, Provenance};
use nj_platform::i18n::msg;

pub(crate) const NAME: &str = "livetv";
pub(crate) const SHAPE: &str = "LiveTv{sid:u32,busy:bool,failed:bool,age:?u32,channels:[{id:str,name:str,number:str,thumb:str,now:?{name:str,start:i64,end:i64},next:?{name:str,start:i64,end:i64}}],scroll:f32,velocity:f32}";

/// How old the guide may grow before it is read again.
pub(crate) const REFRESH_MS: u32 = 5 * 60 * 1000;

const TOOLS: GroupId = GroupId(1);
const GRID: GroupId = GroupId(2);
const RETRY: u32 = 12;
const FIRST: u32 = 32;
const HEADER: f32 = widgets::TOP_BAR_BOTTOM + space::LG;
const TITLE: f32 = HEADER + 62.0;
const META: f32 = TITLE + 80.0;
const SUMMARY: f32 = META + space::LG;
const GRID_TOP: f32 = SUMMARY + 131.0;
const GRID_CLIP: Rect = Rect::new(0.0, GRID_TOP - space::MD, SCR_W, SCR_H - GRID_TOP + space::MD);

/// One channel as the tab holds it: the catalog row its card draws and its play starts from, and
/// the guide's programmes.
struct Row {
    movie: PmsMovie,
    channel: Channel,
}

pub(crate) struct LiveTvScreen {
    entry: EntryId,
    sid: ServerId,
    rows: Vec<Row>,
    receipt: Option<Receiver<Result<Vec<Channel>, Error>>>,
    failed: bool,
    /// The tick the guide landed on; `None` before the first answer.
    landed: Option<u32>,
    /// The latest tick seen, so a draw can age the programmes.
    now: u32,
    ground: RouteGround,
    ground_ready: bool,
    scroll: crate::ui::Spring,
}

/// The selected channel's readout, in the words the screen draws.
#[derive(Debug, PartialEq, Eq)]
struct Readout {
    meta: String,
    /// The programme on now's description.
    overview: String,
    /// When the next programme starts, and its name.
    next: String,
}

/// What `channel` reads `age_ms` after its guide landed: the programme on now and the time left in
/// it, its description, and the next programme. A programme that has ended since is no longer on.
fn readout(channel: &Channel, age_ms: i64) -> Readout {
    let on = |p: &&Programme| p.start_ms <= age_ms && age_ms < p.end_ms;
    let now = channel.now.as_ref().filter(on)
        .or_else(|| channel.next.as_ref().filter(on));
    let next = channel.next.as_ref().filter(|p| p.start_ms > age_ms);
    let mut meta = Vec::new();
    if !channel.number.is_empty() { meta.push(channel.number.clone()); }
    match now {
        Some(p) => {
            meta.push(p.name.clone());
            meta.push(crate::ui::fmt::time_left(p.end_ms - age_ms));
        }
        None => meta.push(msg::jellyfin_livetv_nothing_on().to_owned()),
    }
    let next = next.map(|p| {
        let minutes = ((p.start_ms - age_ms + 59_999) / 60_000).max(1);
        msg::jellyfin_livetv_next(minutes, &p.name)
    }).unwrap_or_default();
    Readout { meta: meta.join("  ·  "), overview: now.map(|p| p.overview.clone()).unwrap_or_default(), next }
}

fn press_scale(scale: f32) -> f32 { if scale > 0.0 { scale } else { 1.0 } }

impl LiveTvScreen {
    pub(crate) fn new(entry: EntryId, sid: ServerId) -> Self {
        Self { entry, sid, rows: Vec::new(), receipt: None, failed: false, landed: None, now: 0,
            ground: RouteGround::new(), ground_ready: false, scroll: crate::ui::Spring::at(0.0) }
    }

    fn key(&self, elem: u32) -> FocusKey<u32> { FocusKey { entry: self.entry, elem } }

    fn index(&self, elem: u32) -> Option<usize> {
        let i = elem.checked_sub(FIRST)? as usize;
        (i < self.rows.len()).then_some(i)
    }

    fn age_ms(&self) -> i64 {
        self.landed.map_or(0, |at| i64::from(self.now.wrapping_sub(at)))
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
        self.landed = Some(self.now);
        match result {
            Ok(channels) => {
                self.failed = false;
                self.rows = channels.into_iter().map(|channel| Row {
                    movie: crate::catalog_fetch::jf_row::row(&channel.item, self.sid, 0),
                    channel,
                }).collect();
            }
            // A failed refresh keeps the guide it already had.
            Err(_) => self.failed = self.rows.is_empty(),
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

    /// The Retry control stands in for the grid while there are no channels to show.
    fn has_retry(&self) -> bool { self.rows.is_empty() && self.landed.is_some() }

    fn group(&self, elem: u32) -> Option<GroupId> {
        if elem == RETRY && self.has_retry() { return Some(TOOLS); }
        self.index(elem).map(|_| GRID)
    }

    fn seat_key<H: AppLike>(&self, cx: &Cx<'_, H>) -> FocusKey<u32> {
        if self.rows.is_empty() { return self.key(RETRY); }
        self.key(cx.focus.remembered(GRID).filter(|e| self.index(*e).is_some()).unwrap_or(FIRST))
    }

    fn scroll_for(&self, elem: Option<u32>) -> f32 {
        elem.and_then(|e| self.index(e)).map_or(0.0, |i| (i / COLS) as f32 * poster_grid::ROW_PITCH)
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
        let Some(row) = self.index(elem).and_then(|i| self.rows.get(i)) else { return };
        if row.movie.part.is_empty() { return; }
        fx.push(Fx::App(AppFx::Content(ContentReq::Play {
            play: PlayIntent::Movie(row.movie.clone()), resume_ns: 0, tracks: None,
        })));
    }

    fn draw_card<H: AppLike>(&self, f: &mut DrawFrame<'_, '_, H>, p: Painter, index: usize, focused: bool) {
        let Some(row) = self.rows.get(index) else { return };
        let cell = poster_grid::cell(index, GRID_TOP, self.scroll.pos, &[]);
        let scale = if focused { STYLE.focus_scale * press_scale(f.press.scale) } else { 1.0 };
        let rect = cell.scaled(scale);
        if !card_row::paint_visible(p, rect, scale, focused) { return; }
        let art = Art::Poster(Some(tile_facts::of(&row.movie)));
        if focused {
            card_row::draw_focused(p, art, rect, scale, &STYLE, None, &TileLabel::default(), f.measure);
        } else { card_row::draw_tile(p, art, rect, scale, &STYLE, None); }
        widgets::poster_label(p, rect, STYLE.tile_radius(rect, scale), &row.movie.title, f.measure);
        if f.records_stops() {
            f.stop(p, Stop { key: self.key(FIRST + index as u32), rect, rest_rect: cell, clip: GRID_CLIP,
                hover: Hover::Focus, activate: Activate::Press });
        }
    }

    fn draw_page<H: AppLike>(&mut self, f: &mut DrawFrame<'_, '_, H>) {
        let focused = f.focus.current.filter(|k| k.entry == self.entry).map(|k| k.elem);
        let current = focused.and_then(|e| self.index(e));
        let p = f.painter.alpha(f.page_alpha);
        let width = SCR_W - 2.0 * MARGIN_X;
        let heading_w = if self.has_retry() { self.retry_rect(f.measure).x - MARGIN_X - space::LG } else { width };
        let heading = f.measure.fit_line(msg::widgets_player_live_tv(), heading_w, size::LABEL, true);
        Label::new(heading.as_ptr(), size::LABEL, theme::TEXT_SECONDARY).bold()
            .draw(p, Rect::new(MARGIN_X, HEADER, heading_w, 64.0));
        if self.has_retry() {
            let rect = self.retry_rect(f.measure);
            let on = focused == Some(RETRY);
            let scale = if on { widgets::CTRL_FOCUS_SCALE * press_scale(f.press.scale) } else { 1.0 };
            Button::new(msg::settings_retry_c().as_ptr(), size::BODY, rect)
                .palette(self.ground.palette()).focused(on).scale(scale).draw(&Env::inert(), p);
            if f.records_stops() { f.stop(p, Stop { key: self.key(RETRY), rect: rect.scaled(scale), rest_rect: rect,
                clip: Rect::FULL, hover: Hover::Focus, activate: Activate::Press }); }
        }
        if let Some(row) = self.rows.get(current.unwrap_or(0)) {
            let info = readout(&row.channel, self.age_ms());
            let title = f.measure.fit_line(&row.movie.title, width, size::DISPLAY, true);
            Label::new(title.as_ptr(), size::DISPLAY, theme::TEXT_PRIMARY).bold().v(VAlign::CapTop)
                .draw(p, Rect::new(MARGIN_X, TITLE, width, 0.0));
            let line = f.measure.fit_line(&info.meta, width, size::LABEL, false);
            Label::new(line.as_ptr(), size::LABEL, theme::TEXT_SECONDARY)
                .draw(p, Rect::new(MARGIN_X, META, width, 0.0));
            // One line of the programme, then the next one on a line of its own, so a long
            // description never pushes it out of the readout.
            TextView::new(&info.overview, size::BODY, theme::TEXT_READING).with_measure(f.measure)
                .leading(39.0).max_lines(1).draw(p, Rect::new(MARGIN_X, SUMMARY, width, 44.0));
            let next = f.measure.fit_line(&info.next, width, size::LABEL, false);
            Label::new(next.as_ptr(), size::LABEL, theme::TEXT_SECONDARY).v(VAlign::CapTop)
                .draw(p, Rect::new(MARGIN_X, SUMMARY + 56.0, width, 0.0));
        } else {
            TextView::new(self.status(), size::BODY, theme::TEXT_READING).with_measure(f.measure)
                .max_lines(3).draw(p, Rect::new(MARGIN_X, TITLE + space::MD, width, 160.0));
        }
        let _scope = f.clip(p, GRID_CLIP);
        let clipped = p.clipped(GRID_CLIP);
        for i in poster_grid::visible(self.rows.len(), GRID_TOP, self.scroll.pos) {
            if current != Some(i) { self.draw_card(f, clipped, i, false); }
        }
        if let Some(i) = current { self.draw_card(f, clipped, i, true); }
    }
}

impl<H: AppLike> Machine<H> for LiveTvScreen {
    type Ev = ScreenEvent<H>;
    fn step(&mut self, ev: &Self::Ev, cx: &Cx<'_, H>, fx: &mut Effects<'_, H>) -> Handled {
        match ev {
            ScreenEvent::Mount => self.request(fx),
            ScreenEvent::Tick(t) => {
                self.now = t.ms;
                self.poll(fx);
                if self.landed.is_some_and(|at| t.ms.wrapping_sub(at) >= REFRESH_MS) { self.request(fx); }
                let focus = cx.focus.current.filter(|k| k.entry == self.entry).map(|k| k.elem);
                let target = self.scroll_for(focus);
                self.scroll.step(target, STYLE.k_scroll, t.dt());
                if (self.scroll.pos - target).abs() > 0.25 || self.scroll.vel.abs() > 0.5 {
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
            out.push(GroupSpec { id: GRID, kind: GroupKind::Grid { cols: COLS, holes: &[] },
                seat: Seat::Remembered, reachable: AxisMask::BOTH, edge: [EdgeRule::Stop; 4],
                extent: Rect::new(MARGIN_X, GRID_TOP, SCR_W - 2.0 * MARGIN_X, CARD_H),
                len: self.rows.len(), elem: ElemKind::Card });
        }
    }
    fn group_of(&self, key: &u32, _: &Cx<'_, H>) -> Option<GroupId> { self.group(*key) }
    fn neighbour(&self, key: FocusKey<u32>, dir: Dir, _: &Cx<'_, H>) -> Step<u32> {
        self.index(key.elem).and_then(|i| poster_grid::neighbour(i, self.rows.len(), COLS, dir))
            .map_or(Step::Edge, |n| Step::Move(self.key(FIRST + n as u32)))
    }
    fn place(&self, key: &u32, cx: &Cx<'_, H>, at: At) -> Option<Placed> {
        if let Some(index) = self.index(*key) {
            let scroll = if at == At::Drawn { self.scroll.pos }
                else { self.scroll_for(cx.focus.current.filter(|k| k.entry == self.entry).map(|k| k.elem)) };
            let cell = poster_grid::cell(index, GRID_TOP, scroll, &[]);
            Some(Placed { rect: cell.scaled(STYLE.focus_scale), rest_rect: cell, clip: GRID_CLIP, index: Some(index as u32) })
        } else if self.group(*key) == Some(TOOLS) {
            let rect = self.retry_rect(cx.measure);
            Some(Placed { rect, rest_rect: rect, clip: Rect::FULL, index: Some(0) })
        } else { None }
    }
    fn reconcile(&self, want: FocusKey<u32>, cx: &Cx<'_, H>) -> FocusKey<u32> {
        if self.group(want.elem).is_some() { want } else { self.seat_key(cx) }
    }
    fn seat(&self, _: GroupId, _: Placed, cx: &Cx<'_, H>) -> FocusKey<u32> { self.seat_key(cx) }
}

impl<H: AppLike> Screen<H> for LiveTvScreen {
    fn name(&self) -> &'static str { NAME }
    fn strip_reachable(&self) -> bool { true }
    fn links(&self, out: &mut Vec<Link>) {
        use crate::ui::containers::tabs::STRIP;
        let below = if self.rows.is_empty() { TOOLS } else { GRID };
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
        let programme = |c: &mut Canon, p: &Programme| { c.str(&p.name).u64(p.start_ms as u64).u64(p.end_ms as u64); };
        c.u32(u32::from(self.sid.raw())).bool(self.receipt.is_some()).bool(self.failed)
            .option(self.landed.map(|at| self.now.wrapping_sub(at)), |c, age| { c.u32(age); })
            .u32(self.rows.len() as u32);
        for row in &self.rows {
            let ch = &row.channel;
            c.str(&ch.item.id).str(&row.movie.title).str(&ch.number).str(&row.movie.thumb)
                .option(ch.now.as_ref(), programme).option(ch.next.as_ref(), programme);
        }
        c.f32(self.scroll.pos).f32(self.scroll.vel);
    }
    fn probe(&self, out: &mut String) { out.push_str(&format!("livetv channels={}", self.rows.len())); }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn programme(name: &str, start_min: i64, end_min: i64) -> Programme {
        Programme { name: name.into(), overview: format!("About {name}."), start_ms: start_min * 60_000, end_ms: end_min * 60_000 }
    }

    fn channel() -> Channel {
        Channel { number: "7".into(), now: Some(programme("News", -40, 20)), next: Some(programme("Weather", 20, 30)),
            ..Default::default() }
    }

    #[test]
    fn the_readout_names_the_programme_on_now_and_the_next() {
        let _lock = nj_base::testlock::serial();
        let r = readout(&channel(), 0);
        assert_eq!(r.meta, format!("7  ·  News  ·  {}", crate::ui::fmt::time_left(20 * 60_000)));
        assert_eq!(r.overview, "About News.");
        assert_eq!(r.next, msg::jellyfin_livetv_next(20, "Weather"));
    }

    /// The guide ages without a refetch: once the current programme ends, the next one is on.
    #[test]
    fn an_aged_guide_moves_on_to_the_next_programme() {
        let _lock = nj_base::testlock::serial();
        let r = readout(&channel(), 25 * 60_000);
        assert_eq!(r.meta, format!("7  ·  Weather  ·  {}", crate::ui::fmt::time_left(5 * 60_000)));
        assert_eq!((r.overview.as_str(), r.next.as_str()), ("About Weather.", ""));
        let r = readout(&channel(), 31 * 60_000);
        assert_eq!(r.meta, format!("7  ·  {}", msg::jellyfin_livetv_nothing_on()));
        assert_eq!((r.overview.as_str(), r.next.as_str()), ("", ""));
    }
}
