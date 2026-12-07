//! The standing playlist tab and its contents share the library's six-column portrait grid.
//! The detail readout stays in view as the user moves through long lists or duplicate entries.
use std::ffi::CStr;

use super::*;
use crate::ui::card_row::{self, TileLabel};
use crate::ui::consts::{CARD_H, MARGIN_X, SCR_H, SCR_W};
use crate::ui::fmt::{self, RatingScale};
use crate::ui::icons::Icon;
use crate::ui::label::{Label, VAlign};
use crate::ui::poster_grid::{self, COLS, STYLE};
use crate::ui::screen::{Activate, AxisMask, EdgeRule, ElemKind, GroupKind, Hover, Seat, Stop};
use crate::ui::text_view::TextView;
use crate::ui::theme::{self, size, space};
use crate::ui::tile::{TileFacts, TileKind};
use crate::ui::widgets::{self, Art, Button, RatingCell};
use crate::ui::{Env, Painter, View};
use nj_machine::machine::Measure;
use nj_machine::present::PresentEvent;

const TOOLS: GroupId = GroupId(1);
pub(super) const GRID: GroupId = GroupId(2);
pub(super) const EDIT: u32 = 13;
const FIRST: u32 = 32;
const CREATE: u32 = 1;
const RETRY: u32 = 12;
pub(super) const HEADER: f32 = widgets::TOP_BAR_BOTTOM + space::LG;
const TITLE: f32 = HEADER + 62.0;
const META: f32 = TITLE + 80.0;
const SUMMARY: f32 = META + space::LG;
const GRID_TOP: f32 = SUMMARY + 131.0;
const GRID_CLIP: Rect = Rect::new(0.0, GRID_TOP - space::MD, SCR_W, SCR_H - GRID_TOP + space::MD);

enum Card<'a> { List(&'a Playlist, &'a str), Video(&'a Entry) }

impl<'a> Card<'a> {
    fn facts(&self, sid: ServerId) -> TileFacts<'a> {
        let (owner, kind, title, thumb) = match self {
            Self::List(p, thumb) => (*p as *const Playlist as usize, TileKind::Collection, &p.name, *thumb),
            Self::Video(e) => (*e as *const Entry as usize, TileKind::Other, &e.name, e.thumb.as_str()),
        };
        TileFacts { owner, src: sid.raw(), kind, title, thumb, ..Default::default() }
    }

    fn overview(&self) -> &'a str {
        match self { Self::List(p, _) => &p.overview, Self::Video(e) => &e.overview }
    }
}

/// Localized display strings for the selected card, rebuilt when the source rows or focus change.
pub(super) struct Preview {
    key: (Page, usize),
    line: String,
    rating: Option<String>,
}

impl Preview {
    fn new(key: (Page, usize), card: Card<'_>) -> Self {
        let (line, rating) = match card {
            Card::List(p, _) => (p.count.map_or_else(String::new, |n| fmt::item_count(i64::from(n))), None),
            Card::Video(e) => {
                let mut parts = Vec::new();
                if let Some(year) = e.year { parts.push(year.to_string()); }
                if let Some(ms) = e.runtime_ms { parts.push(fmt::dur_short(ms)); }
                if !e.certificate.is_empty() { parts.push(e.certificate.clone()); }
                parts.extend(e.genres.iter().cloned());
                (parts.join("  ·  "), e.rating.map(|v| fmt::rating_score(RatingScale::OutOfTen, v)))
            }
        };
        Self { key, line, rating }
    }
}

fn press_scale(scale: f32) -> f32 { if scale > 0.0 { scale } else { 1.0 } }

impl PlaylistsScreen {
    pub(super) fn browsing(&self) -> bool {
        self.item.is_none() && matches!(self.page, Page::Lists | Page::Entries)
    }

    fn len(&self) -> usize {
        if self.page == Page::Lists { self.lists.len() } else { self.entries.len() }
    }

    fn card(&self, index: usize) -> Option<Card<'_>> {
        if self.page == Page::Lists { self.lists.get(index).map(|p| {
            Card::List(p, self.member_covers.get(&p.id).unwrap_or(&p.thumb))
        }) }
        else { self.entries.get(index).map(Card::Video) }
    }

    fn index(&self, elem: u32) -> Option<usize> {
        let i = elem.checked_sub(FIRST)? as usize;
        (i < self.len()).then_some(i)
    }

    fn key(&self, elem: u32) -> FocusKey<u32> { FocusKey { entry: self.entry, elem } }

    fn primary(&self) -> u32 { if self.page == Page::Lists { CREATE } else { EDIT } }

    fn control_label(&self, elem: u32) -> &'static CStr {
        match elem { CREATE => msg::jellyfin_playlist_new_c(), RETRY => msg::settings_retry_c(),
            _ => msg::jellyfin_playlist_edit_c() }
    }

    fn control_rect(&self, elem: u32, measure: &dyn Measure) -> Rect {
        let width = |key| Button::pill_w_measured(self.control_label(key), size::BODY, key == CREATE, false, measure);
        let end = if elem == RETRY { SCR_W - MARGIN_X - width(self.primary()) - widgets::CONTROL_GAP }
            else { SCR_W - MARGIN_X };
        Rect::new(end - width(elem), HEADER, width(elem), 64.0)
    }

    pub(super) fn grid_group(&self, elem: u32) -> Option<GroupId> {
        if elem == self.primary() || (elem == RETRY && self.notice != Notice::None) { return Some(TOOLS); }
        self.index(elem).map(|_| GRID)
    }

    pub(super) fn grid_groups(&self, measure: &dyn Measure, out: &mut Vec<GroupSpec>) {
        out.push(GroupSpec { id: TOOLS, kind: GroupKind::Row { wrap: false }, seat: Seat::First,
            reachable: AxisMask::BOTH, edge: [EdgeRule::Stop; 4], extent: self.control_rect(self.primary(), measure),
            len: if self.notice == Notice::None { 1 } else { 2 }, elem: ElemKind::Control });
        if self.len() > 0 {
            out.push(GroupSpec { id: GRID, kind: GroupKind::Grid { cols: COLS, holes: &[] },
                seat: Seat::Remembered, reachable: AxisMask::BOTH, edge: [EdgeRule::Stop; 4],
                extent: Rect::new(MARGIN_X, GRID_TOP, SCR_W - 2.0 * MARGIN_X, CARD_H),
                len: self.len(), elem: ElemKind::Card });
        }
    }

    pub(super) fn grid_links(&self, out: &mut Vec<Link>) {
        use crate::ui::containers::tabs::STRIP;
        out.push(Link { from: STRIP, dir: Dir::Down, to: TOOLS });
        out.push(Link { from: TOOLS, dir: Dir::Up, to: STRIP });
        if self.len() > 0 {
            out.push(Link { from: TOOLS, dir: Dir::Down, to: GRID });
            out.push(Link { from: GRID, dir: Dir::Up, to: TOOLS });
        }
    }

    pub(super) fn grid_neighbour(&self, elem: u32, dir: Dir) -> Step<u32> {
        let next = if let Some(i) = self.index(elem) {
            poster_grid::neighbour(i, self.len(), COLS, dir).map(|n| FIRST + n as u32)
        } else if self.notice != Notice::None && elem == self.primary() && dir == Dir::Left { Some(RETRY) }
        else if elem == RETRY && dir == Dir::Right { Some(self.primary()) }
        else { None };
        next.map_or(Step::Edge, |e| Step::Move(self.key(e)))
    }

    pub(super) fn grid_seat<H: AppLike>(&self, group: GroupId, cx: &Cx<'_, H>) -> FocusKey<u32> {
        if group == GRID && self.len() > 0 {
            self.key(cx.focus.remembered(GRID).filter(|e| self.index(*e).is_some()).unwrap_or(FIRST))
        } else { self.key(self.primary()) }
    }

    fn scroll_for(&self, elem: Option<u32>) -> f32 {
        elem.and_then(|e| self.index(e)).map_or(0.0, |index| (index / COLS) as f32 * poster_grid::ROW_PITCH)
    }

    /// The Magic Remote wheel advances rows, keeping the same column until a short last row.
    pub(super) fn wheel_destination(&self, elem: Option<u32>, delta: f32) -> Option<FocusKey<u32>> {
        if self.len() == 0 || !delta.is_finite() || delta.abs() < 0.5 { return None; }
        let Some(i) = elem.and_then(|e| self.index(e)) else {
            return (delta < 0.0).then(|| self.key(FIRST));
        };
        let row = (i / COLS) as f32 - delta.round();
        let target = if row < 0.0 { self.primary() } else {
            let row = row.min(((self.len() - 1) / COLS) as f32) as usize;
            FIRST + (row * COLS + i % COLS).min(self.len() - 1) as u32
        };
        (Some(target) != elem).then(|| self.key(target))
    }

    pub(super) fn tick_grid<H: AppLike>(&mut self, focus: Option<u32>, dt: f32, fx: &mut Effects<'_, H>) {
        let target = self.scroll_for(focus);
        self.scroll.step(target, STYLE.k_scroll, dt);
        if (self.scroll.pos - target).abs() > 0.25 || self.scroll.vel.abs() > 0.5 {
            fx.note(PresentEvent::Motion);
        }
    }

    pub(super) fn grid_place<H: AppLike>(&self, elem: u32, cx: &Cx<'_, H>, at: At) -> Option<Placed> {
        if let Some(index) = self.index(elem) {
            let scroll = if at == At::Drawn { self.scroll.pos }
                else { self.scroll_for(cx.focus.current.filter(|k| k.entry == self.entry).map(|k| k.elem)) };
            let cell = poster_grid::cell(index, GRID_TOP, scroll, &[]);
            Some(Placed { rect: cell.scaled(STYLE.focus_scale), rest_rect: cell, clip: GRID_CLIP, index: Some(index as u32) })
        } else if self.grid_group(elem) == Some(TOOLS) {
            let rect = self.control_rect(elem, cx.measure);
            Some(Placed { rect, rest_rect: rect, clip: Rect::FULL, index: Some(0) })
        } else { None }
    }

    fn draw_card<H: AppLike>(&self, f: &mut DrawFrame<'_, '_, H>, p: Painter, index: usize, focused: bool) {
        let Some(card) = self.card(index) else { return };
        let facts = card.facts(self.sid);
        let cell = poster_grid::cell(index, GRID_TOP, self.scroll.pos, &[]);
        let scale = if focused { STYLE.focus_scale * press_scale(f.press.scale) } else { 1.0 };
        let rect = cell.scaled(scale);
        if !card_row::paint_visible(p, rect, scale, focused) { return; }
        let art = Art::Poster(Some(facts));
        if focused {
            card_row::draw_focused(p, art, rect, scale, &STYLE, None, &TileLabel::default(), f.measure);
        } else { card_row::draw_tile(p, art, rect, scale, &STYLE, None); }
        // The neutral collection widget draws its own multiline name when artwork is absent.
        if facts.kind != TileKind::Collection || !facts.thumb.is_empty() {
            widgets::poster_label(p, rect, STYLE.tile_radius(rect, scale), facts.title, f.measure);
        }
        if f.records_stops() {
            f.stop(p, Stop { key: self.key(FIRST + index as u32), rect, rest_rect: cell, clip: GRID_CLIP,
                hover: Hover::Focus, activate: Activate::Press });
        }
    }

    pub(super) fn draw_grid<H: AppLike>(&mut self, f: &mut DrawFrame<'_, '_, H>) {
        let focused = f.focus.current.filter(|k| k.entry == self.entry).map(|k| k.elem);
        let current = focused.and_then(|e| self.index(e));
        let index = current.unwrap_or(0);
        let key = (self.page, index);
        if self.preview.as_ref().map(|p| p.key) != Some(key) {
            self.preview = self.card(index).map(|card| Preview::new(key, card));
        }
        let p = f.painter.alpha(f.page_alpha);
        let crumb = if self.page == Page::Lists { msg::jellyfin_playlist_title() }
            else { self.list.as_ref().map_or(msg::jellyfin_playlist_title(), |p| p.name.as_str()) };
        let first = if self.notice == Notice::None { self.primary() } else { RETRY };
        let text_w = self.control_rect(first, f.measure).x - MARGIN_X - space::LG;
        let heading = f.measure.fit_line(crumb, text_w, size::LABEL, true);
        Label::new(heading.as_ptr(), size::LABEL, theme::TEXT_SECONDARY).bold()
            .draw(p, Rect::new(MARGIN_X, HEADER, text_w, 64.0));
        for elem in [self.primary(), RETRY] {
            if self.grid_group(elem) != Some(TOOLS) { continue; }
            let rect = self.control_rect(elem, f.measure);
            let on = focused == Some(elem);
            let scale = if on { widgets::CTRL_FOCUS_SCALE * press_scale(f.press.scale) } else { 1.0 };
            let mut button = Button::new(self.control_label(elem).as_ptr(), size::BODY, rect)
                .palette(self.ground.palette()).focused(on).scale(scale);
            if elem == CREATE { button = button.icon(Icon::Plus); }
            button.draw(&Env::inert(), p);
            if f.records_stops() { f.stop(p, Stop { key: self.key(elem), rect: rect.scaled(scale), rest_rect: rect,
                clip: Rect::FULL, hover: Hover::Focus, activate: Activate::Press }); }
        }

        let width = SCR_W - 2.0 * MARGIN_X;
        if let (Some(card), Some(info)) = (self.card(index), &self.preview) {
            let title = f.measure.fit_line(card.facts(self.sid).title, width, size::DISPLAY, true);
            Label::new(title.as_ptr(), size::DISPLAY, theme::TEXT_PRIMARY).bold().v(VAlign::CapTop)
                .draw(p, Rect::new(MARGIN_X, TITLE, width, 0.0));
            let mut x = MARGIN_X;
            if let Some(score) = &info.rating {
                x += widgets::rating_group(p, x, META, msg::jellyfin_playlist_rating(), &[RatingCell {
                    mark: &[], value: score, suffix: fmt::rating_suffix(RatingScale::OutOfTen),
                }], f.measure) + space::MD;
            }
            let meta_w = SCR_W - MARGIN_X - x;
            let line = f.measure.fit_line(&info.line, meta_w, size::LABEL, false);
            Label::new(line.as_ptr(), size::LABEL, theme::TEXT_SECONDARY)
                .draw(p, Rect::new(x, META, meta_w, 0.0));
            let summary = if self.notice == Notice::None { card.overview() } else { self.status() };
            TextView::new(summary, size::BODY, theme::TEXT_READING).with_measure(f.measure)
                .leading(39.0).max_lines(2).draw(p, Rect::new(MARGIN_X, SUMMARY, width, 88.0));
        } else {
            TextView::new(self.status(), size::BODY, theme::TEXT_READING).with_measure(f.measure)
                .max_lines(3).draw(p, Rect::new(MARGIN_X, TITLE + space::MD, width, 160.0));
        }

        let _scope = f.clip(p, GRID_CLIP);
        let clipped = p.clipped(GRID_CLIP);
        for i in poster_grid::visible(self.len(), GRID_TOP, self.scroll.pos) {
            if current != Some(i) { self.draw_card(f, clipped, i, false); }
        }
        if let Some(i) = current { self.draw_card(f, clipped, i, true); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poster_sources_and_visible_names_survive_missing_images() {
        let sid = ServerId::UNSET;
        let p = Playlist { name: "Family night".into(), ..Default::default() };
        let facts = Card::List(&p, &p.thumb).facts(sid);
        assert_eq!(facts.kind, TileKind::Collection);
        assert_eq!(facts.title, "Family night");
        assert_eq!(facts.thumb, "");
        let e = Entry { name: "Pilot".into(), thumb: "/art/series".into(), ..Default::default() };
        let facts = Card::Video(&e).facts(sid);
        assert_eq!(facts.title, "Pilot");
        let (srv, key, w, h) = widgets::card_art_request(&Art::Poster(Some(facts))).unwrap();
        assert_eq!((srv, key), (sid.raw(), "/art/series"));
        assert_eq!((w, h), widgets::POSTER_RES);
    }

    #[test]
    fn the_selected_title_uses_only_available_metadata_and_audience_score() {
        let _lock = nj_base::testlock::serial();
        let key = (Page::Entries, 0);
        let empty = Preview::new(key, Card::Video(&Entry::default()));
        assert!(empty.line.is_empty());
        assert!(empty.rating.is_none());
        let e = Entry { year: Some(2010), runtime_ms: Some(5_400_000),
            certificate: "PG".into(), genres: vec!["Drama".into(), "Family".into()], rating: Some(8.4),
            overview: "An unforgettable trip.".into(), ..Default::default() };
        let info = Preview::new(key, Card::Video(&e));
        assert_eq!(Card::Video(&e).overview(), "An unforgettable trip.");
        for part in ["2010", &fmt::dur_short(5_400_000), "PG", "Drama", "Family"] {
            assert!(info.line.contains(part));
        }
        assert_eq!(info.rating.unwrap(), fmt::rating_score(RatingScale::OutOfTen, 8.4));
    }

    #[test]
    fn a_partial_last_row_is_reachable_and_scrolls_below_the_header() {
        let mut s = PlaylistsScreen::new(EntryId(3), InstanceId(4), ServerId::UNSET, None);
        s.lists.resize(COLS + 1, Playlist::default());
        let last = FIRST + COLS as u32;
        assert!(matches!(s.grid_neighbour(last - 1, Dir::Down), Step::Move(k) if k == s.key(last)));
        assert!(matches!(s.grid_neighbour(last, Dir::Right), Step::Edge));
        assert!(matches!(s.grid_neighbour(last, Dir::Up), Step::Move(k) if k == s.key(FIRST)));
        assert_eq!(s.wheel_destination(Some(last - 1), -1.0), Some(s.key(last)));
        assert_eq!(s.wheel_destination(Some(last), -1.0), None);
        assert_eq!(s.wheel_destination(Some(FIRST), 1.0), Some(s.key(CREATE)));
        let cell = poster_grid::cell(COLS, GRID_TOP, s.scroll_for(Some(last)), &[]);
        assert_eq!(cell.y, GRID_TOP);
        assert!(cell.scaled(STYLE.focus_scale).y >= GRID_CLIP.y);
        assert!(cell.y + CARD_H < SCR_H - crate::ui::consts::MARGIN_Y);
    }
}
