//! A Jellyfin video playlist belongs to the signed-in account. The same screen opens as the
//! artwork browser or as the destination picker for a movie or episode.
mod browse;
use std::borrow::Cow;
use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::mpsc::{self, Receiver, TryRecvError};

use crate::catalog::ServerId;
use crate::jf::playlists::{Entry, Error, Playlist, Reply, Request};
use crate::screens::registry::{AppFx, AppLike, ContentArg, ContentReq, HomeTab, BAND};
use crate::ui::form::{Form, FormSection, FormTable, RowKey, RowKind};
use crate::ui::frame::Budget;
use crate::ui::route_screen::{RouteGround, RouteLayout};
use crate::ui::screen::{At, Dir, DrawFrame, Enter, FocusTarget, Focusable, GroupSpec, Link, Part,
    Placed, RenderStrategy, Screen, ScreenEvent, Step};
use crate::ui::table::{Row, Section};
use crate::ui::table_screen::{Header, TableScreen};
use crate::ui::text_buffer::TextBuffer;
use crate::ui::Rect;
use nj_machine::machine::{Canon, Cx, Delivery, Edge, Effects, EntryId, FocusKey, Fx, GroupId,
    Handled, InputKind, InstanceId, Key, LogicalState, Machine, MachineId, NavOp, TextEdit};
use nj_machine::present::Provenance;
use nj_platform::i18n::msg;

pub(crate) const NAME: &str = "playlists";
pub(crate) const ADD_NAME: &str = "playlist_add";
pub(crate) const SHAPE: &str = "Playlists{sid:u32,item:str,page:u8,list:str,entry:str,editing:bool,draft:str,caret:u32,notice:u8,busy:u8,lists:[{id:str,name:str,thumb:str,member_thumb:?str,overview:str,count:?u32}],entries:[{id:str,name:str,rk:str,thumb:str,overview:str,year:?u32,runtime:?u64,rating:?u64,certificate:str,genres:[str]}],sel:u32,scroll:f32,velocity:f32}";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Page { Lists, Entries, Actions, ConfirmRemove, Create, Rename, Added, Edit, QuickRemove }

#[derive(Clone, Debug, PartialEq, Eq)]
enum Action {
    Create, Edit, Rename, Field, Save, Open, Up, Down, Remove, Confirm, Cancel, Retry, Done,
    List(String), Entry(String),
}

type PlaylistForm = Form<Action, (), Infallible>;
type Rows = FormSection<Action, (), Infallible>;

/// Dynamic rows use a position as the focus key and the server's ID as the binding identity.
/// Reordering therefore re-seats the engine on the same occurrence, including duplicate videos.
fn button(rows: Rows, action: Action, key: u32, row: Row) -> Rows {
    rows.item_keyed(action, RowKey(key), RowKind::Button, (), row)
}
fn command(rows: Rows, action: Action, key: u32, label: &str) -> Rows {
    button(rows, action, key, Row::new(label))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Notice { None, Failed, Forbidden, AlreadyPresent }

struct Pending {
    request: Request,
    receipt: Receiver<Result<Reply, Error>>,
    /// The server regenerates position-based occurrence IDs when order changes.
    moved: Option<(usize, String)>,
}

pub(crate) struct PlaylistsScreen {
    entry: EntryId,
    instance: InstanceId,
    sid: ServerId,
    item: Option<String>,
    page: Page,
    lists: Vec<Playlist>,
    member_covers: HashMap<String, String>,
    list: Option<Playlist>,
    entries: Vec<Entry>,
    selected: Option<String>,
    draft: TextBuffer,
    editing: bool,
    notice: Notice,
    pending: Option<Pending>,
    form: FormTable<Action, (), Infallible>,
    ground: RouteGround,
    ground_ready: bool,
    scroll: crate::ui::Spring,
    preview: Option<browse::Preview>,
}

impl PlaylistsScreen {
    pub(crate) fn new(entry: EntryId, instance: InstanceId, sid: ServerId, item: Option<String>) -> Self {
        Self { entry, instance, sid, item, page: Page::Lists, lists: Vec::new(),
            member_covers: HashMap::new(), list: None,
            entries: Vec::new(), selected: None, draft: TextBuffer::new(String::new(), 0),
            editing: false, notice: Notice::None, pending: None,
            form: FormTable::new(BAND), ground: RouteGround::new(), ground_ready: false,
            scroll: crate::ui::Spring::at(0.0), preview: None }
    }

    fn member(&self) -> Option<(usize, &Entry)> {
        let id = self.selected.as_ref()?;
        self.entries.iter().enumerate().find(|(_, e)| &e.id == id)
    }

    fn rows(&self) -> PlaylistForm {
        let mut rows = FormSection::new("");
        let named = |name: &str| FormSection::from_head(Section::new(name).server_header());
        match self.page {
            Page::Lists => {
                rows = command(rows, Action::Create, 1, msg::jellyfin_playlist_new());
                for (i, p) in self.lists.iter().enumerate() {
                    rows = button(rows, Action::List(p.id.clone()), 32 + i as u32,
                        Row::new(&p.name).server_label().chevron(self.item.is_none()));
                }
            }
            Page::Entries | Page::Edit => {
                if let Some(list) = &self.list { rows = named(&list.name); }
                rows = if self.page == Page::Edit {
                    command(rows, Action::Rename, 2, msg::jellyfin_playlist_rename())
                } else { command(rows, Action::Edit, browse::EDIT, msg::jellyfin_playlist_edit()) };
                for (i, e) in self.entries.iter().enumerate() {
                    rows = button(rows, Action::Entry(e.id.clone()), 32 + i as u32,
                        Row::new(&e.name).server_label().chevron(true));
                }
            }
            Page::Actions => {
                if let Some((i, e)) = self.member() {
                    rows = named(&e.name);
                    if !e.rating_key.is_empty() {
                        rows = command(rows, Action::Open, 3, msg::jellyfin_playlist_open());
                    }
                    if i > 0 { rows = command(rows, Action::Up, 4, msg::jellyfin_playlist_up()); }
                    if i + 1 < self.entries.len() {
                        rows = command(rows, Action::Down, 5, msg::jellyfin_playlist_down());
                    }
                    rows = button(rows, Action::Remove, 6, Row::new(msg::jellyfin_playlist_remove()).destructive(true));
                }
            }
            Page::ConfirmRemove | Page::QuickRemove => {
                if let Some((_, e)) = self.member() { rows = named(&e.name); }
                rows = command(rows, Action::Cancel, 7, msg::settings_cancel());
                rows = button(rows, Action::Confirm, 8, Row::new(msg::jellyfin_playlist_remove()).destructive(true));
            }
            Page::Create | Page::Rename => {
                let mut field = Row::new(msg::jellyfin_playlist_name());
                if self.editing {
                    let (before, after) = self.draft.text().split_at(self.draft.caret());
                    field = field.detail(format!("{before}|{after}")).server_detail();
                } else if !self.draft.text().is_empty() {
                    field = field.detail(self.draft.text()).server_detail();
                }
                rows = button(rows, Action::Field, 9, field);
                rows = command(rows, Action::Save, 10, msg::jellyfin_playlist_save()).disabled(self.draft.text().trim().is_empty());
            }
            Page::Added => {
                if let Some(list) = &self.list { rows = named(&list.name); }
                rows = command(rows, Action::Done, 11, msg::settings_done());
            }
        }
        if self.notice != Notice::None && matches!(self.page, Page::Lists | Page::Entries | Page::Edit) {
            rows = command(rows, Action::Retry, 12, msg::settings_retry());
        }
        Form::new().section(rows)
    }

    fn status(&self) -> &'static str {
        match self.pending.as_ref().map(|p| &p.request) {
            Some(Request::List) => msg::jellyfin_playlist_loading(),
            Some(Request::Entries { .. }) => msg::jellyfin_playlist_loading_entries(),
            Some(_) => msg::settings_playback_saving(),
            None => match self.notice {
                Notice::Forbidden => msg::jellyfin_playlist_denied(),
                Notice::Failed => msg::jellyfin_playlist_failed(),
                Notice::AlreadyPresent => msg::jellyfin_playlist_already_present(),
                Notice::None => match self.page {
                    Page::Lists if self.lists.is_empty() => msg::jellyfin_playlist_none(),
                    Page::Lists if self.item.is_some() => msg::jellyfin_playlist_pick(),
                    Page::Entries | Page::Edit if self.entries.is_empty() => msg::jellyfin_playlist_empty(),
                    Page::ConfirmRemove | Page::QuickRemove => msg::jellyfin_playlist_confirm(),
                    Page::Added => msg::jellyfin_playlist_saved(),
                    _ => "",
                },
            }
        }
    }

    /// The two-column route frame for the table pages. As a page the screen sits under the tab
    /// bar, so its frame starts where the poster pages' header does; the destination picker is a
    /// surface without the bar and keeps the full-screen route frame.
    fn layout(&self) -> RouteLayout {
        if self.item.is_some() { RouteLayout::screen() } else { RouteLayout::below_tab_bar() }
    }

    fn view(&self) -> TableScreen<'_> {
        let title = match self.page {
            Page::Create => msg::jellyfin_playlist_new(),
            Page::Rename => msg::jellyfin_playlist_rename(),
            Page::Edit | Page::Actions | Page::ConfirmRemove => msg::jellyfin_playlist_edit(),
            Page::QuickRemove => msg::jellyfin_playlist_remove(),
            _ if self.item.is_some() => msg::jellyfin_playlist_add(),
            _ => msg::jellyfin_playlist_title(),
        };
        TableScreen::new(Header::new(self.layout(), None, title, self.status()),
            &self.form.table, GroupId(0), self.entry).keyed(&self.form).uncommitted(self.editing)
    }

    fn rebuild<H: AppLike>(&mut self, prefer: Option<Action>, fx: &mut Effects<'_, H>) {
        let rows = self.rows();
        self.form.set_or_open(rows, prefer.as_ref());
        self.form.table.list_focused = true;
        if let Some(key) = self.form.selected_key() {
            fx.push(Fx::Deliver(MachineId::Instance(self.instance), Delivery::Screen(
                ScreenEvent::Enter(Enter::Fresh { focus: FocusTarget::Elem(FocusKey { entry: self.entry, elem: key.0 }) }))));
        }
        fx.invalidate(Provenance::Input);
    }

    fn request<H: AppLike>(&mut self, request: Request, fx: &mut Effects<'_, H>) {
        if self.pending.is_some() { return; }
        let (reply, receipt) = mpsc::channel();
        self.pending = Some(Pending { request: request.clone(), receipt, moved: None });
        self.notice = Notice::None;
        fx.push(Fx::App(AppFx::Playlist { sid: self.sid, request, reply }));
        fx.invalidate(Provenance::Input);
    }

    fn load_entries<H: AppLike>(&mut self, fx: &mut Effects<'_, H>) {
        if let Some(p) = &self.list { self.request(Request::Entries { playlist: p.id.clone() }, fx); }
    }

    fn poll<H: AppLike>(&mut self, strip_focused: bool, fx: &mut Effects<'_, H>) {
        let Some(pending) = &self.pending else { return };
        let result = match pending.receipt.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Disconnected) => Err(Error::Failed),
            Err(TryRecvError::Empty) => return,
        };
        let Some(pending) = self.pending.take() else { return };
        self.preview = None;
        let mut seat = self.form.selected_id().cloned();
        match (pending.request, result) {
            (Request::List, Ok(Reply::Lists(lists))) => {
                if self.browsing() { seat = lists.first().map(|p| Action::List(p.id.clone())); }
                self.member_covers.clear();
                self.lists = lists;
            }
            (Request::Entries { .. }, Ok(Reply::Entries(entries))) => {
                if let Some((index, rating_key)) = pending.moved {
                    self.selected = entries.get(index).filter(|e| e.rating_key == rating_key)
                        .map(|e| e.id.clone());
                }
                self.entries = entries;
                if let Some(list) = &mut self.list {
                    list.count = Some(self.entries.len() as u32);
                    if list.thumb.is_empty() {
                        if let Some(e) = self.entries.iter().find(|e| !e.thumb.is_empty()) {
                            self.member_covers.insert(list.id.clone(), e.thumb.clone());
                        } else { self.member_covers.remove(&list.id); }
                    }
                    if let Some(root) = self.lists.iter_mut().find(|p| p.id == list.id) {
                        root.count = list.count;
                    }
                }
                if self.member().is_some() {
                    seat = self.selected.clone().map(Action::Entry);
                } else if self.browsing() {
                    seat = self.entries.first().map(|e| Action::Entry(e.id.clone()));
                }
            }
            (Request::Create { .. }, Ok(Reply::Created(list))) => {
                self.lists.push(list.clone());
                self.list = Some(list);
                self.page = if self.item.is_some() { Page::Added } else { Page::Entries };
                self.entries.clear();
                if self.page == Page::Entries { self.load_entries(fx); }
                seat = None;
            }
            (Request::Add { .. }, Ok(reply @ (Reply::Saved | Reply::AlreadyPresent))) => {
                if reply == Reply::AlreadyPresent { self.notice = Notice::AlreadyPresent; }
                self.page = Page::Added;
                seat = None;
            }
            (Request::Rename { playlist, name }, Ok(Reply::Saved)) => {
                if let Some(p) = self.lists.iter_mut().find(|p| p.id == playlist) { p.name.clone_from(&name); }
                if let Some(p) = &mut self.list { p.name = name; }
                self.page = Page::Edit;
                seat = Some(Action::Rename);
            }
            (request @ (Request::Move { .. } | Request::Remove { .. }), Ok(Reply::Saved)) => {
                // Read the server's order again, including changes made from another client.
                let moved = match request {
                    Request::Move { entry, index, .. } if entry.starts_with('#') =>
                        self.member().map(|(_, e)| (index, e.rating_key.clone())),
                    Request::Remove { .. } if self.page == Page::QuickRemove => {
                        let neighbour = self.member().and_then(|(i, _)| {
                            self.entries.get(i + 1).map(|e| (i, e))
                                .or_else(|| i.checked_sub(1).map(|j| (j, &self.entries[j])))
                        });
                        let moved = neighbour.filter(|(_, e)| e.id.starts_with('#'))
                            .map(|(index, e)| (index, e.rating_key.clone()));
                        self.selected = neighbour.map(|(_, e)| e.id.clone());
                        moved
                    }
                    Request::Remove { .. } => { self.selected = None; None }
                    _ => None,
                };
                self.page = if self.page == Page::QuickRemove { Page::Entries } else { Page::Edit };
                self.entries.clear();
                self.load_entries(fx);
                if let Some(load) = &mut self.pending { load.moved = moved; }
                seat = None;
            }
            (_, Err(Error::Forbidden)) => self.notice = Notice::Forbidden,
            _ => self.notice = Notice::Failed,
        }
        if strip_focused && self.browsing() {
            let rows = self.rows();
            self.form.set_or_open(rows, seat.as_ref());
            fx.invalidate(Provenance::Input);
        } else { self.rebuild(seat, fx); }
    }

    fn keyboard<H: AppLike>(&mut self, up: bool, fx: &mut Effects<'_, H>) {
        self.editing = up;
        fx.push(Fx::Deliver(MachineId::Instance(self.instance), Delivery::Keyboard { up }));
    }

    fn back<H: AppLike>(&mut self, fx: &mut Effects<'_, H>) -> Handled {
        if self.editing {
            self.keyboard(false, fx);
            self.rebuild(Some(Action::Field), fx);
            return Handled::Yes;
        }
        match self.pending.as_ref().map(|pending| &pending.request) {
            Some(Request::List | Request::Entries { .. }) => self.pending = None,
            // Keep this operation's destination and draft until its receipt arrives.
            Some(_) => return Handled::Yes,
            None => {}
        }
        let (page, seat) = match self.page {
            Page::Lists if self.item.is_none() => {
                fx.push(Fx::App(AppFx::Content(ContentReq::Back)));
                return Handled::Yes;
            }
            Page::Lists | Page::Added => return Handled::No,
            Page::Create => (Page::Lists, Some(Action::Create)),
            Page::Entries => (Page::Lists, self.list.as_ref().map(|p| Action::List(p.id.clone()))),
            Page::Edit => (Page::Entries, self.selected.clone().map(Action::Entry).or(Some(Action::Edit))),
            Page::Rename => (Page::Edit, Some(Action::Rename)),
            Page::Actions => (Page::Edit, self.selected.clone().map(Action::Entry)),
            Page::ConfirmRemove => (Page::Actions, Some(Action::Remove)),
            Page::QuickRemove => (Page::Entries, self.selected.clone().map(Action::Entry)),
        };
        self.page = page;
        self.notice = Notice::None;
        self.rebuild(seat, fx);
        Handled::Yes
    }

    fn activate<H: AppLike>(&mut self, elem: u32, fx: &mut Effects<'_, H>) {
        if self.item.is_none() && elem >= crate::ui::dispatch::STRIP_BASE {
            if !self.browsing() { return; }
            let request = match HomeTab::from_strip_elem(elem) {
                Some(HomeTab::Playlists) => {
                    if self.page == Page::Entries {
                        self.back(fx);
                    }
                    return;
                }
                Some(tab) => ContentReq::MainTab(tab),
                None if elem == crate::ui::dispatch::STRIP_BASE + 4 => ContentReq::Account,
                None => return,
            };
            fx.push(Fx::App(AppFx::Content(request)));
            return;
        }
        if self.pending.is_some() { return; }
        let Some(index) = self.form.index_of_key(RowKey(elem)) else { return };
        if self.form.activate(index).is_none() { return; }
        let Some(action) = self.form.id_at(index).cloned() else { return };
        self.notice = Notice::None;
        match action {
            Action::Edit => {
                self.page = Page::Edit;
                self.rebuild(Some(Action::Rename), fx);
            }
            Action::Create | Action::Rename => {
                let name = if action == Action::Create {
                    self.page = Page::Create;
                    String::new()
                } else {
                    let Some(p) = &self.list else { return };
                    self.page = Page::Rename;
                    p.name.clone()
                };
                self.draft = TextBuffer::new(name, usize::MAX);
                self.keyboard(true, fx);
                self.rebuild(Some(Action::Field), fx);
            }
            Action::Field => {
                self.keyboard(true, fx);
                self.rebuild(Some(Action::Field), fx);
            }
            Action::Save => {
                let name = self.draft.text().trim().to_owned();
                if name.is_empty() { return; }
                let request = match (&self.page, &self.list) {
                    (Page::Create, _) => Request::Create { name, item: self.item.clone() },
                    (Page::Rename, Some(list)) => Request::Rename { playlist: list.id.clone(), name },
                    _ => return,
                };
                if self.editing { self.keyboard(false, fx); }
                self.request(request, fx);
            }
            Action::List(id) => {
                let Some(list) = self.lists.iter().find(|p| p.id == id).cloned() else { return };
                self.list = Some(list);
                self.selected = None;
                self.entries.clear();
                if let Some(item) = self.item.clone() {
                    self.request(Request::Add { playlist: id, item }, fx);
                } else {
                    self.page = Page::Entries;
                    self.scroll = crate::ui::Spring::at(0.0);
                    self.load_entries(fx);
                    self.rebuild(None, fx);
                }
            }
            Action::Entry(id) => {
                self.selected = Some(id);
                if self.page == Page::Edit {
                    self.page = Page::Actions;
                    self.rebuild(None, fx);
                } else { self.open_member(fx); }
            }
            Action::Open => self.open_member(fx),
            Action::Up | Action::Down | Action::Confirm => {
                let Some((position, member)) = self.member() else { return };
                let Some(list) = &self.list else { return };
                let playlist = list.id.clone();
                let entry = member.id.clone();
                let request = match action {
                    Action::Up if position > 0 => Request::Move { playlist, entry, index: position - 1 },
                    Action::Down if position + 1 < self.entries.len() =>
                        Request::Move { playlist, entry, index: position + 1 },
                    Action::Confirm => Request::Remove { playlist, entry },
                    _ => return,
                };
                self.request(request, fx);
            }
            Action::Remove => {
                self.page = Page::ConfirmRemove;
                self.rebuild(Some(Action::Cancel), fx);
            }
            Action::Cancel => { self.back(fx); }
            Action::Retry => {
                if matches!(self.page, Page::Edit | Page::Entries) { self.load_entries(fx); } else { self.request(Request::List, fx); }
            }
            Action::Done => fx.push(Fx::Nav(NavOp::Dismiss(self.entry))),
        }
    }

    fn hold_entry<H: AppLike>(&mut self, elem: u32, fx: &mut Effects<'_, H>) {
        if self.page != Page::Entries || !self.browsing() || self.pending.is_some() { return; }
        let Some(Action::Entry(id)) = self.form.index_of_key(RowKey(elem)).and_then(|i| self.form.id_at(i)) else { return };
        self.selected = Some(id.clone());
        self.notice = Notice::None;
        self.page = Page::QuickRemove;
        self.rebuild(Some(Action::Cancel), fx);
    }

    fn open_member<H: AppLike>(&self, fx: &mut Effects<'_, H>) {
        if let Some((_, e)) = self.member().filter(|(_, e)| !e.rating_key.is_empty()) {
            fx.push(Fx::App(AppFx::Content(ContentReq::Present(ContentArg::Detail {
                sid: self.sid, rk: e.rating_key.clone(),
            }))));
        }
    }

    fn edit<H: AppLike>(&mut self, edit: &TextEdit, fx: &mut Effects<'_, H>) {
        self.draft.edit(edit);
        // Repaint the caret, but leave focus owned by the keyboard until it closes.
        let rows = self.rows();
        self.form.set_or_open(rows, Some(&Action::Field));
        fx.invalidate(Provenance::Input);
    }
}

impl<H: AppLike> Machine<H> for PlaylistsScreen {
    type Ev = ScreenEvent<H>;
    fn step(&mut self, ev: &Self::Ev, cx: &Cx<'_, H>, fx: &mut Effects<'_, H>) -> Handled {
        match ev {
            ScreenEvent::Mount => {
                self.request(Request::List, fx);
                self.rebuild(Some(Action::Create), fx);
            }
            ScreenEvent::Tick(t) => {
                let focus = cx.focus.current.filter(|k| k.entry == self.entry).map(|k| k.elem);
                self.poll(focus.is_some_and(|e| e >= crate::ui::dispatch::STRIP_BASE), fx);
                if self.browsing() { self.tick_grid(focus, t.dt(), fx); }
                else { self.form.table.update(t.dt(), self.layout().sectioned_table().h); }
            }
            ScreenEvent::Activate(key) => self.activate(*key, fx),
            ScreenEvent::PressHold(_) if self.page == Page::Entries => {
                if let Some(key) = cx.focus.current.filter(|k| k.entry == self.entry) {
                    self.hold_entry(key.elem, fx);
                }
            }
            ScreenEvent::PressCommit(_) if self.browsing() => {
                if let Some(key) = cx.focus.current.filter(|k| k.entry == self.entry) {
                    self.activate(key.elem, fx);
                }
            }
            ScreenEvent::FocusMoved { to, .. } => {
                super::family::form_focus(&mut self.form, to.elem);
                fx.invalidate(Provenance::Input);
            }
            ScreenEvent::WillLeave(_) | ScreenEvent::Cover | ScreenEvent::Suspend | ScreenEvent::Unmount if self.editing => {
                self.keyboard(false, fx);
            }
            ScreenEvent::Input(input) => match &input.kind {
                InputKind::Wheel { dy } if self.browsing() => {
                    let focus = cx.focus.current.filter(|k| k.entry == self.entry).map(|k| k.elem);
                    if let Some(target) = self.wheel_destination(focus, *dy) {
                        fx.push(Fx::Deliver(MachineId::Instance(self.instance), Delivery::Screen(
                            ScreenEvent::Enter(Enter::Fresh { focus: FocusTarget::Elem(target) }))));
                    }
                }
                InputKind::SystemKeyboard(false) if self.editing => {
                    self.editing = false;
                    self.rebuild(Some(Action::Save), fx);
                }
                InputKind::Text(edit) if self.editing => self.edit(edit, fx),
                InputKind::Key { key, sym, edge, .. } if *edge != Edge::Up && self.editing => {
                    let edit = match (*key, *sym) {
                        (Key::Left, _) => TextEdit::Left,
                        (Key::Right, _) => TextEdit::Right,
                        (_, crate::ui::consts::SDLK_BACKSPACE) => TextEdit::Backspace,
                        (_, crate::ui::consts::SDLK_CLEAR) => TextEdit::Clear,
                        (Key::Ok | Key::Back | Key::Up | Key::Down, _) => {
                            self.keyboard(false, fx);
                            self.rebuild(Some(if *key == Key::Back { Action::Field } else { Action::Save }), fx);
                            return Handled::Yes;
                        }
                        _ => return Handled::No,
                    };
                    self.edit(&edit, fx);
                }
                InputKind::Key { key: Key::Back, edge: Edge::Down, .. } => return self.back(fx),
                InputKind::Key { key: Key::Right, edge: Edge::Down, at_edge: true, .. } if !self.browsing() => {
                    if let Some(key) = cx.focus.current.filter(|k| k.entry == self.entry) {
                        if matches!(self.form.selected_id(), Some(Action::Entry(_)))
                            || (self.item.is_none() && matches!(self.form.selected_id(), Some(Action::List(_)))) {
                            self.activate(key.elem, fx);
                        }
                    }
                }
                _ => return Handled::No,
            }
            _ => return Handled::No,
        }
        Handled::Yes
    }
}

impl<H: AppLike> Focusable<H> for PlaylistsScreen {
    fn groups(&self, cx: &Cx<'_, H>, out: &mut Vec<GroupSpec>) {
        if self.browsing() { self.grid_groups(cx.measure, out); } else { self.view().groups(cx, out); }
    }
    fn group_of(&self, key: &u32, cx: &Cx<'_, H>) -> Option<GroupId> {
        if self.browsing() { self.grid_group(*key) } else { self.view().group_of(key, cx) }
    }
    fn neighbour(&self, key: FocusKey<u32>, dir: Dir, cx: &Cx<'_, H>) -> Step<u32> {
        if self.browsing() { self.grid_neighbour(key.elem, dir) } else { self.view().neighbour(key, dir, cx) }
    }
    fn place(&self, key: &u32, cx: &Cx<'_, H>, at: At) -> Option<Placed> {
        if self.browsing() { self.grid_place(*key, cx, at) } else { self.view().place(key, cx, at) }
    }
    fn reconcile(&self, want: FocusKey<u32>, cx: &Cx<'_, H>) -> FocusKey<u32> {
        if !self.browsing() { return self.view().reconcile(want, cx); }
        if self.grid_group(want.elem).is_some() { want } else { self.grid_seat(browse::GRID, cx) }
    }
    fn seat(&self, group: GroupId, from: Placed, cx: &Cx<'_, H>) -> FocusKey<u32> {
        if self.browsing() { self.grid_seat(group, cx) } else { self.view().seat(group, from, cx) }
    }
}

impl<H: AppLike> Screen<H> for PlaylistsScreen {
    fn name(&self) -> &'static str { if self.item.is_some() { ADD_NAME } else { NAME } }
    fn strip_reachable(&self) -> bool { self.browsing() }
    fn links(&self, out: &mut Vec<Link>) { if self.browsing() { self.grid_links(out); } }
    fn state(&self) -> &dyn LogicalState { self }
    fn crumb(&self, _: &Cx<'_, H>) -> Option<Cow<'_, str>> { None }
    fn prepare(&mut self, _: &mut Budget, _: &Cx<'_, H>) {}
    fn draw(&mut self, f: &mut DrawFrame<'_, '_, H>) {
        if self.item.is_some() { self.ground.draw_host(f.painter); }
        else { self.ground.draw_default(f.painter); }
        self.ground_ready = f.page_alpha >= 0.995;
        if self.browsing() { self.draw_grid(f); } else { self.view().draw(f, Rect::FULL); }
    }
    fn ground_ready(&self) -> bool { self.ground_ready }
    fn render(&self) -> RenderStrategy { RenderStrategy::Page }
}

impl LogicalState for PlaylistsScreen {
    fn write(&self, c: &mut Canon) {
        let busy = match self.pending.as_ref().map(|p| &p.request) {
            None => 0, Some(Request::List) => 1, Some(Request::Entries { .. }) => 2,
            Some(Request::Create { .. }) => 3, Some(Request::Rename { .. }) => 4,
            Some(Request::Add { .. }) => 5, Some(Request::Remove { .. }) => 6, Some(Request::Move { .. }) => 7,
        };
        c.u32(u32::from(self.sid.raw())).str(self.item.as_deref().unwrap_or("")).u8(self.page as u8)
            .str(self.list.as_ref().map_or("", |p| p.id.as_str())).str(self.selected.as_deref().unwrap_or(""))
            .bool(self.editing).str(self.draft.text()).u32(self.draft.caret() as u32).u8(self.notice as u8).u8(busy)
            .u32(self.lists.len() as u32);
        for p in &self.lists {
            c.str(&p.id).str(&p.name).str(&p.thumb)
                .option(self.member_covers.get(&p.id), |c, path| { c.str(path); })
                .str(&p.overview).option(p.count, |c, n| { c.u32(n); });
        }
        c.u32(self.entries.len() as u32);
        for e in &self.entries {
            c.str(&e.id).str(&e.name).str(&e.rating_key).str(&e.thumb).str(&e.overview)
                .option(e.year, |c, n| { c.u32(n as u32); })
                .option(e.runtime_ms, |c, n| { c.u64(n as u64); })
                .option(e.rating, |c, n| { c.u64(n.to_bits()); }).str(&e.certificate).seq(e.genres.len());
            for genre in &e.genres { c.str(genre); }
        }
        c.u32(self.form.selected_key().map_or(0, |k| k.0)).f32(self.scroll.pos).f32(self.scroll.vel);
    }
    fn probe(&self, out: &mut String) { out.push_str(&format!("playlists {:?} entries={}", self.page, self.entries.len())); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::family::InnerHost;

    fn screen() -> PlaylistsScreen {
        let mut s = PlaylistsScreen::new(EntryId(3), InstanceId(4), ServerId::UNSET, None);
        let list = Playlist { id: "p".into(), name: "Family night".into(), ..Default::default() };
        s.lists.push(list.clone());
        s.list = Some(list);
        s.entries = ["a", "b", "c"].map(|id| Entry {
            id: id.into(), name: "Same film".into(), rating_key: "42".into(), ..Default::default()
        }).into();
        s.selected = Some("b".into());
        s
    }

    #[test]
    fn duplicate_add_closes_with_an_already_present_notice() {
        let mut s = screen();
        s.item = Some("movie".into());
        install(&mut s, Page::Lists);
        let commands = press(&mut s, Action::List("p".into()));
        let sender = commands.into_iter().find_map(|fx| match fx {
            Fx::App(AppFx::Playlist { request: Request::Add { .. }, reply, .. }) => Some(reply),
            _ => None,
        }).unwrap();
        sender.send(Ok(Reply::AlreadyPresent)).unwrap();
        effects(&mut s, |s, fx| s.poll(false, fx));
        assert_eq!(s.page, Page::Added);
        assert_eq!(s.status(), msg::jellyfin_playlist_already_present());
    }

    fn effects(s: &mut PlaylistsScreen, step: impl FnOnce(&mut PlaylistsScreen, &mut Effects<'_, InnerHost>))
        -> Vec<Fx<InnerHost>> {
        let mut out = Vec::new();
        let mut present = nj_machine::present::Present::new();
        step(s, &mut Effects::new(&mut out, MachineId::Instance(InstanceId(4)), &mut present));
        out.into_iter().map(|e| e.fx).collect()
    }

    fn install(s: &mut PlaylistsScreen, page: Page) {
        s.page = page;
        let form = s.rows();
        s.form.open(form, None);
    }

    fn press(s: &mut PlaylistsScreen, action: Action) -> Vec<Fx<InnerHost>> {
        let row = s.form.index_of(&action).unwrap();
        let key = s.form.key_at(row).unwrap().0;
        effects(s, |s, fx| s.activate(key, fx))
    }

    #[test]
    fn move_reloads_and_reseats_the_selected_occurrence() {
        let _lock = nj_base::testlock::serial();
        check_move_focus("b", "b", "a");
        // Position-keyed duplicates can acquire a new order fingerprint, or keep the old
        // fingerprint when one identical copy passes another. Both follow the selected copy.
        check_move_focus("#1:old", "#0:new", "a");
        check_move_focus("#1:old", "#0:old", "#1:old");
    }

    fn check_move_focus(before: &str, after: &str, previous_first: &str) {
        let mut s = screen();
        s.entries[1].id = before.into();
        s.selected = Some(before.into());
        install(&mut s, Page::Actions);
        let step = press(&mut s, Action::Up);
        let reply = step.into_iter().find_map(|fx| match fx {
            Fx::App(AppFx::Playlist { request: Request::Move { playlist, entry, index }, reply, .. }) => {
                assert_eq!((playlist.as_str(), entry.as_str(), index), ("p", before, 0));
                Some(reply)
            }
            _ => None,
        }).unwrap();
        assert!(press(&mut s, Action::Up).is_empty(), "a second OK cannot issue a second pending write");
        let mut moved = s.entries.clone();
        moved.swap(0, 1);
        moved[0].id = after.into();
        moved[1].id = previous_first.into();
        reply.send(Ok(Reply::Saved)).unwrap();
        let fetch = effects(&mut s, |s, fx| s.poll(false, fx));
        let reply = fetch.into_iter().find_map(|fx| match fx {
            Fx::App(AppFx::Playlist { request: Request::Entries { playlist }, reply, .. }) if playlist == "p" => Some(reply),
            _ => None,
        }).unwrap();
        reply.send(Ok(Reply::Entries(moved))).unwrap();
        effects(&mut s, |s, fx| s.poll(false, fx));
        assert_eq!(s.form.selected_id(), Some(&Action::Entry(after.into())));
        assert_eq!(s.member().map(|(i, _)| i), Some(0));
    }

    #[test]
    fn holding_a_poster_confirms_the_occurrence_and_returns_to_the_adjacent_entry() {
        let _lock = nj_base::testlock::serial();
        let mut s = screen();
        install(&mut s, Page::Entries);
        let key = s.form.key_at(s.form.index_of(&Action::Entry("b".into())).unwrap()).unwrap().0;
        effects(&mut s, |s, fx| s.hold_entry(key, fx));
        assert_eq!(s.page, Page::QuickRemove);
        assert_eq!(s.form.selected_id(), Some(&Action::Cancel));
        assert!(s.pending.is_none());
        press(&mut s, Action::Cancel);
        assert_eq!(s.page, Page::Entries);
        assert_eq!(s.form.selected_id(), Some(&Action::Entry("b".into())));
        effects(&mut s, |s, fx| s.hold_entry(key, fx));
        let reply = press(&mut s, Action::Confirm).into_iter().find_map(|fx| match fx {
            Fx::App(AppFx::Playlist { request: Request::Remove { playlist, entry }, reply, .. })
                if playlist == "p" && entry == "b" => Some(reply),
            _ => None,
        }).unwrap();
        let remaining = vec![s.entries[0].clone(), s.entries[2].clone()];
        reply.send(Ok(Reply::Saved)).unwrap();
        let reload = effects(&mut s, |s, fx| s.poll(false, fx)).into_iter().find_map(|fx| match fx {
            Fx::App(AppFx::Playlist { request: Request::Entries { .. }, reply, .. }) => Some(reply),
            _ => None,
        }).unwrap();
        reload.send(Ok(Reply::Entries(remaining))).unwrap();
        effects(&mut s, |s, fx| s.poll(false, fx));
        assert_eq!(s.page, Page::Entries);
        assert_eq!(s.form.selected_id(), Some(&Action::Entry("c".into())));
    }

    #[test]
    fn removal_requires_confirmation_and_a_refusal_leaves_the_entry_in_place() {
        let _lock = nj_base::testlock::serial();
        let mut s = screen();
        install(&mut s, Page::Actions);
        press(&mut s, Action::Remove);
        assert_eq!(s.form.selected_id(), Some(&Action::Cancel));
        assert!(s.pending.is_none());
        let step = press(&mut s, Action::Confirm);
        let reply = step.into_iter().find_map(|fx| match fx {
            Fx::App(AppFx::Playlist { request: Request::Remove { entry, .. }, reply, .. }) if entry == "b" => Some(reply),
            _ => None,
        }).unwrap();
        reply.send(Err(Error::Forbidden)).unwrap();
        effects(&mut s, |s, fx| s.poll(false, fx));
        assert_eq!(s.notice, Notice::Forbidden);
        assert_eq!(s.entries.len(), 3);
        assert_eq!(s.page, Page::ConfirmRemove);
    }

    #[test]
    fn create_from_a_video_keeps_the_source_and_requires_a_name() {
        let _lock = nj_base::testlock::serial();
        let mut s = screen();
        s.item = Some("42".into());
        install(&mut s, Page::Lists);
        press(&mut s, Action::Create);
        assert!(s.editing);
        assert!(press(&mut s, Action::Save).is_empty());
        effects(&mut s, |s, fx| s.edit(&TextEdit::Commit("  Family night  ".into()), fx));
        let step = press(&mut s, Action::Save);
        assert!(step.iter().any(|fx| matches!(fx, Fx::App(AppFx::Playlist {
            request: Request::Create { name, item: Some(key) }, ..
        }) if name == "Family night" && key == "42")));
    }

    #[test]
    fn renaming_retains_the_draft_until_the_server_accepts_it() {
        let _lock = nj_base::testlock::serial();
        let mut s = screen();
        install(&mut s, Page::Edit);
        press(&mut s, Action::Rename);
        assert_eq!(s.draft.text(), "Family night");
        effects(&mut s, |s, fx| s.edit(&TextEdit::Clear, fx));
        effects(&mut s, |s, fx| s.edit(&TextEdit::Commit("For Saturday".into()), fx));
        let step = press(&mut s, Action::Save);
        let reply = step.into_iter().find_map(|fx| match fx {
            Fx::App(AppFx::Playlist { request: Request::Rename { name, playlist }, reply, .. })
                if name == "For Saturday" && playlist == "p" => Some(reply),
            _ => None,
        }).unwrap();
        assert_eq!(s.lists[0].name, "Family night");
        reply.send(Ok(Reply::Saved)).unwrap();
        effects(&mut s, |s, fx| s.poll(false, fx));
        assert_eq!(s.page, Page::Edit);
        assert_eq!(s.lists[0].name, "For Saturday");
        assert_eq!(s.entries.len(), 3);
    }

    #[test]
    fn details_use_the_media_key_while_edits_target_the_playlist_occurrence() {
        let _lock = nj_base::testlock::serial();
        let mut s = screen();
        install(&mut s, Page::Entries);
        let detail = press(&mut s, Action::Entry("b".into()));
        assert_eq!(s.page, Page::Entries);
        assert!(detail.iter().any(|fx| matches!(fx,
            Fx::App(AppFx::Content(ContentReq::Present(ContentArg::Detail { rk, .. }))) if rk == "42")));
        assert_eq!(s.selected.as_deref(), Some("b"));
        press(&mut s, Action::Edit);
        assert_eq!(s.page, Page::Edit);
        assert_eq!(s.form.selected_id(), Some(&Action::Rename));
        press(&mut s, Action::Entry("c".into()));
        assert_eq!(s.page, Page::Actions);
        assert_eq!(s.selected.as_deref(), Some("c"));
        effects(&mut s, |s, fx| { s.back(fx); });
        assert_eq!(s.page, Page::Edit);
        assert_eq!(s.form.selected_id(), Some(&Action::Entry("c".into())));
        effects(&mut s, |s, fx| { s.back(fx); });
        assert_eq!(s.page, Page::Entries);
        assert_eq!(s.form.selected_id(), Some(&Action::Entry("c".into())));
    }

    #[test]
    fn loading_contents_updates_the_count_and_fills_an_absent_playlist_cover() {
        let _lock = nj_base::testlock::serial();
        let mut s = screen();
        install(&mut s, Page::Lists);
        let request = press(&mut s, Action::List("p".into()));
        let reply = request.into_iter().find_map(|fx| match fx {
            Fx::App(AppFx::Playlist { request: Request::Entries { .. }, reply, .. }) => Some(reply), _ => None,
        }).unwrap();
        let rows = vec![
            Entry { id: "x".into(), name: "No poster".into(), ..Default::default() },
            Entry { id: "y".into(), name: "Portrait".into(), thumb: "/art".into(), ..Default::default() },
        ];
        reply.send(Ok(Reply::Entries(rows))).unwrap();
        effects(&mut s, |s, fx| s.poll(false, fx));
        assert_eq!(s.lists[0].count, Some(2));
        assert_eq!(s.member_covers["p"], "/art");
        assert_eq!(s.form.selected_id(), Some(&Action::Entry("x".into())));
        let request = effects(&mut s, |s, fx| s.load_entries(fx));
        let reply = request.into_iter().find_map(|fx| match fx {
            Fx::App(AppFx::Playlist { reply, .. }) => Some(reply), _ => None,
        }).unwrap();
        reply.send(Ok(Reply::Entries(Vec::new()))).unwrap();
        effects(&mut s, |s, fx| s.poll(false, fx));
        assert_eq!(s.lists[0].count, Some(0));
        assert!(!s.member_covers.contains_key("p"));
        effects(&mut s, |s, fx| { s.back(fx); });
        assert_eq!(s.form.selected_id(), Some(&Action::List("p".into())));
    }

    #[test]
    fn arriving_playlists_leave_the_active_top_strip_in_control() {
        let _lock = nj_base::testlock::serial();
        let mut s = screen();
        let step = effects(&mut s, |s, fx| s.request(Request::List, fx));
        let reply = step.into_iter().find_map(|fx| match fx {
            Fx::App(AppFx::Playlist { reply, .. }) => Some(reply), _ => None,
        }).unwrap();
        reply.send(Ok(Reply::Lists(s.lists.clone()))).unwrap();
        let out = effects(&mut s, |s, fx| s.poll(true, fx));
        assert!(!out.iter().any(|fx| matches!(fx, Fx::Deliver(_, Delivery::Screen(ScreenEvent::Enter(_))))));
        assert_eq!(s.form.selected_id(), Some(&Action::List("p".into())));
    }

    #[test]
    fn table_pages_start_below_the_tab_bar_where_the_poster_pages_do() {
        let mut s = screen();
        let page = s.layout();
        assert_eq!(page.narrative_top(false), browse::HEADER, "title on the poster header's anchor");
        assert_eq!(page.sectioned_table().y + crate::ui::table::FIRST_HEADER_CAP_OFFSET, browse::HEADER,
            "first section label on the same anchor");
        assert!(page.narrative_top(false) >= crate::ui::widgets::TOP_BAR_BOTTOM + crate::ui::theme::space::LG);
        s.item = Some("movie".into());
        assert_eq!(s.layout().narrative_top(false), RouteLayout::screen().narrative_top(false),
            "the picker has no tab bar and keeps the route frame");
    }

    #[test]
    fn playlist_rows_fit_in_every_shipped_language() {
        let _lock = nj_base::testlock::serial();
        let mut s = screen();
        s.notice = Notice::Failed;
        for language in nj_platform::i18n::SHIPPED {
            let _lang = nj_platform::i18n::language_on_this_thread_for_test(language);
            for page in [Page::Lists, Page::Entries, Page::Edit, Page::Actions, Page::ConfirmRemove, Page::QuickRemove, Page::Create, Page::Rename, Page::Added] {
                install(&mut s, page);
                let issues = s.form.table.app_fit_failures(s.layout().sectioned_table().w, language.tag());
                crate::ui::table::assert_no_fit_failures(&issues);
            }
        }
    }
}
