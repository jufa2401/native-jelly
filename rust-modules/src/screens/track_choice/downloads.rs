use super::{Form, FormSection, Pick, Row, RowKey, RowKind};
use crate::jf::preferences::Culture;
use crate::jf::subtitles::{same_language, Action, Candidate, Error, Outcome, Receipt, Subject, Target};
use crate::metadata::subtitle_download::Command;
use crate::screens::registry::{AppFx, AppLike};
use nj_machine::machine::{Canon, Effects, Fx};
use nj_platform::i18n::msg;
use std::convert::Infallible;
use std::sync::mpsc::{channel, Receiver, TryRecvError};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Button {
    Open,
    Languages,
    Language(usize),
    Search,
    Result(usize),
    Refresh,
    Back,
    AllLanguages,
    Group(usize),
    Use,
}

impl Button {
    pub(super) fn key(self) -> u32 {
        match self {
            Self::Open => 0x10000,
            Self::Languages => 0x10001,
            Self::Search => 0x10002,
            Self::Refresh => 0x10003,
            Self::Back => 0x10004,
            Self::AllLanguages => 0x10005,
            Self::Use => 0x10006,
            Self::Language(i) => 0x100000 + i as u32,
            Self::Result(i) => 0x200000 + i as u32,
            Self::Group(i) => 0x300000 + i as u32,
        }
    }
}

// At most ten alphabetized ranges (or ten individual languages) at each level.
const PAGE: usize = 10;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum LanguageMenu {
    #[default]
    Closed,
    Quick,
    Index { start: usize, span: usize },
}

#[derive(Default)]
pub(super) struct Downloads {
    subject: Option<Subject>,
    languages: Vec<Culture>,
    selected: usize,
    preferred: Option<usize>,
    menu: LanguageMenu,
    results: Vec<Candidate>,
    pending: Option<Receiver<Result<Outcome, Error>>>,
    status: Option<&'static str>,
    receipt: Option<Receipt>,
    pub(super) available: Option<i64>,
    pub(super) usable: bool,
    tracks_changed: bool,
}

impl Downloads {
    pub(super) fn write(&self, c: &mut Canon) {
        c.u32(self.selected as u32)
            .option(self.preferred, |c, i| { c.u32(i as u32); });
        match self.menu {
            LanguageMenu::Closed => { c.u8(0); }
            LanguageMenu::Quick => { c.u8(1); }
            LanguageMenu::Index { start, span } => { c.u8(2).u32(start as u32).u32(span as u32); }
        }
        c
            .bool(self.pending.is_some())
            .bool(self.receipt.is_some())
            .option(self.available, |c, id| { c.u64(id as u64); })
            .bool(self.usable)
            .bool(self.tracks_changed)
            .str(self.status.unwrap_or(""));
        c.seq(self.languages.len());
        for l in &self.languages {
            c.str(&l.code).str(&l.name);
        }
        c.seq(self.results.len());
        for r in &self.results {
            c.str(r.id.as_deref().unwrap_or(""))
                .str(r.name.as_deref().unwrap_or(""))
                .str(r.provider_name.as_deref().unwrap_or(""))
                .str(r.format.as_deref().unwrap_or(""))
                .str(r.language.as_deref().unwrap_or(""))
                .option(r.forced, |c, b| { c.bool(b); })
                .bool(r.is_hash_match == Some(true))
                .bool(r.hearing_impaired == Some(true));
        }
    }

    pub(super) fn target(&self) -> Option<&Target> {
        self.subject.as_ref().map(|s| &s.target)
    }

    fn language_index(&self, code: &str) -> Option<usize> {
        self.languages.iter().position(|l| same_language(&l.code, code))
    }

    fn quick_languages(&self) -> Vec<usize> {
        let mut quick = Vec::new();
        let common = ["eng", "spa", "fra", "deu", "ita", "por"];
        for i in self.preferred.into_iter().chain(common.into_iter().filter_map(|c| self.language_index(c)))
            .chain([self.selected]) {
            if i < self.languages.len() && !quick.contains(&i) { quick.push(i); }
        }
        quick
    }

    fn root_span(&self) -> usize {
        let mut span = PAGE;
        while span < self.languages.len() { span *= PAGE; }
        span
    }

    /// The opener to restore when a nested language page is dismissed.
    pub(super) fn back(&mut self) -> Option<Pick> {
        let (menu, button) = match self.menu {
            LanguageMenu::Closed => return None,
            LanguageMenu::Quick => (LanguageMenu::Closed, Button::Languages),
            LanguageMenu::Index { span, .. } if span == self.root_span() =>
                (LanguageMenu::Quick, Button::AllLanguages),
            LanguageMenu::Index { start, span } => {
                let parent = span * PAGE;
                (LanguageMenu::Index { start: start / parent * parent, span: parent }, Button::Group(start))
            }
        };
        self.menu = menu;
        Some(Pick::Remote(button))
    }

    fn issue<H: AppLike>(&mut self, action: Action, status: &'static str, fx: &mut Effects<'_, H>) {
        let (reply, rx) = channel();
        self.pending = Some(rx);
        self.status = Some(status);
        fx.push(Fx::App(AppFx::RemoteSubtitle(Command { action, reply })));
    }

    pub(super) fn open<H: AppLike>(&mut self, target: Target, fx: &mut Effects<'_, H>) {
        self.issue(Action::Open(target), msg::jellyfin_subtitles_loading(), fx);
    }

    fn search<H: AppLike>(&mut self, fx: &mut Effects<'_, H>) {
        if let (Some(s), Some(l)) = (&self.subject, self.languages.get(self.selected)) {
            self.results.clear();
            self.receipt = None;
            self.available = None;
            self.usable = false;
            self.tracks_changed = false;
            self.issue(
                Action::Search(s.clone(), l.code.clone()),
                msg::jellyfin_subtitles_searching(),
                fx,
            );
        }
    }

    pub(super) fn press<H: AppLike>(&mut self, button: Button, target: Target, fx: &mut Effects<'_, H>) {
        if self.pending.is_some() {
            return;
        }
        match button {
            Button::Open => self.open(target, fx),
            Button::Languages => self.menu = LanguageMenu::Quick,
            Button::AllLanguages => self.menu = LanguageMenu::Index { start: 0, span: self.root_span() },
            Button::Group(start) => {
                if let LanguageMenu::Index { span, .. } = self.menu {
                    self.menu = LanguageMenu::Index { start, span: span / PAGE };
                }
            }
            Button::Language(i) if i < self.languages.len() => {
                self.selected = i;
                self.menu = LanguageMenu::Closed;
                self.search(fx);
            }
            Button::Search => self.search(fx),
            Button::Result(i) => {
                if let (Some(s), Some(l), Some(candidate)) = (
                    &self.subject,
                    self.languages.get(self.selected),
                    self.results.get(i).filter(|r| r.id.is_some()),
                ) {
                    self.issue(
                        Action::Download(s.clone(), l.code.clone(), candidate.clone()),
                        msg::jellyfin_subtitles_downloading(),
                        fx,
                    );
                }
            }
            Button::Refresh => {
                if let Some(r) = &self.receipt {
                    self.issue(Action::Refresh(r.clone()), msg::jellyfin_subtitles_loading(), fx);
                }
            }
            _ => {}
        }
    }

    pub(super) fn poll<H: AppLike>(&mut self, fx: &mut Effects<'_, H>) -> bool {
        let Some(rx) = &self.pending else { return false };
        let outcome = match rx.try_recv() {
            Ok(r) => r,
            Err(TryRecvError::Disconnected) => Err(Error::Unavailable),
            Err(TryRecvError::Empty) => return false,
        };
        if !matches!(&outcome, Ok(Outcome::Indexing)) {
            self.pending = None;
        }
        self.status = None;
        match outcome {
            Ok(Outcome::Opened {
                subject,
                languages,
                preferred,
            }) => {
                self.subject = Some(subject);
                self.languages = languages;
                if self.language_index("eng").is_none() {
                    self.languages.push(Culture { code: "eng".into(), name: "English".into() });
                }
                self.languages.sort_by_cached_key(|l| l.name.to_lowercase());
                self.preferred = preferred.and_then(|code| self.language_index(&code));
                self.selected = self.preferred.or_else(|| self.language_index("eng")).unwrap_or(0);
                self.search(fx);
            }
            Ok(Outcome::Results(results)) => {
                self.status = results.is_empty().then(msg::jellyfin_subtitles_empty);
                self.results = results;
            }
            Ok(Outcome::Awaiting(receipt)) => {
                self.results.clear();
                self.receipt = Some(receipt);
                self.status = Some(msg::jellyfin_subtitles_pending());
            }
            Ok(Outcome::Available { track_id }) => {
                self.results.clear();
                self.receipt = None;
                self.available = Some(track_id);
                self.status = Some(msg::jellyfin_subtitles_ready());
            }
            Ok(Outcome::TracksChanged) => {
                self.results.clear();
                self.receipt = None;
                self.tracks_changed = true;
                self.status = Some(msg::jellyfin_subtitles_refreshed());
            }
            Ok(Outcome::Indexing) => {
                self.results.clear();
                self.status = Some(msg::jellyfin_subtitles_indexing());
            }
            Err(e) => self.status = Some(e.message()),
        }
        true
    }

    pub(super) fn selection(&self) -> Option<Pick> {
        let button = match self.menu {
            LanguageMenu::Quick => Button::Language(self.selected),
            LanguageMenu::Index { start, span } if (start..start + span).contains(&self.selected) =>
                if span == PAGE { Button::Language(self.selected) } else {
                    let width = span / PAGE;
                    Button::Group(self.selected / width * width)
                },
            LanguageMenu::Closed if self.pending.is_some() => Button::Back,
            LanguageMenu::Closed if self.usable => Button::Use,
            LanguageMenu::Closed if self.receipt.is_some() => Button::Refresh,
            LanguageMenu::Closed if self.available.is_some() || self.tracks_changed => Button::Back,
            LanguageMenu::Closed if !self.results.is_empty() => Button::Result(0),
            _ => return None,
        };
        Some(Pick::Remote(button))
    }

    pub(super) fn form(&self) -> Form<Pick, Pick, Infallible> {
        let item = |section: FormSection<Pick, Pick, Infallible>, b: Button, row: Row| {
            section.item_keyed(
                Pick::Remote(b),
                RowKey(b.key()),
                RowKind::Button,
                Pick::Remote(b),
                row,
            )
        };
        let mut section = FormSection::new(if self.menu != LanguageMenu::Closed {
            msg::jellyfin_subtitles_language()
        } else {
            msg::jellyfin_subtitles_title()
        });
        if self.menu != LanguageMenu::Closed {
            let language = |section, i: usize| item(section, Button::Language(i),
                Row::new(&self.languages[i].name).server_label().checked(i == self.selected));
            match self.menu {
                LanguageMenu::Quick => {
                    let quick = self.quick_languages();
                    let has_more = quick.len() < self.languages.len();
                    for i in quick { section = language(section, i); }
                    if has_more {
                        section = item(section, Button::AllLanguages, Row::new(msg::jellyfin_subtitles_all_languages()));
                    }
                }
                LanguageMenu::Index { start, span } => {
                    let end = self.languages.len().min(start + span);
                    if span == PAGE {
                        for i in start..end { section = language(section, i); }
                    } else {
                        let width = span / PAGE;
                        for i in (start..end).step_by(width) {
                            let last = (i + width).min(end) - 1;
                            let first = &self.languages[i].name;
                            let end = &self.languages[last].name;
                            let label = if first == end { first.clone() } else {
                                format!("{} – {}", first.split(';').next().unwrap_or(first), end.split(';').next().unwrap_or(end))
                            };
                            section = item(section, Button::Group(i), Row::new(label).server_label());
                        }
                    }
                }
                LanguageMenu::Closed => {}
            }
            section = item(section, Button::Back, Row::new(msg::settings_back()));
        } else {
            if let Some(status) = self.status {
                section = section.note(status);
            }
            if self.pending.is_none() {
                if self.usable {
                    section = item(section, Button::Use, Row::new(msg::jellyfin_subtitles_use()));
                }
                if self.receipt.is_some() {
                    section = item(section, Button::Refresh, Row::new(msg::jellyfin_subtitles_refresh()));
                }
                if let Some(l) = self.languages.get(self.selected) {
                    section = item(
                        section,
                        Button::Languages,
                        Row::new(msg::jellyfin_subtitles_language())
                            .value(&l.name)
                            .server_value(),
                    );
                }
                for (i, r) in self.results.iter().enumerate() {
                    let label = r
                        .name
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .or(r.provider_name.as_deref())
                        .unwrap_or(msg::widgets_tracks_subtitles());
                    let info = [
                        r.provider_name.as_deref().filter(|s| *s != label),
                        r.format.as_deref(),
                        (r.is_hash_match == Some(true)).then(msg::jellyfin_subtitles_match),
                        (r.hearing_impaired == Some(true)).then(msg::widgets_badge_sdh),
                    ];
                    let detail = info
                        .into_iter()
                        .flatten()
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" · ");
                    section = item(
                        section,
                        Button::Result(i),
                        Row::new(label).server_label().detail(detail).server_detail(),
                    );
                }
                if self.results.is_empty() {
                    let b = if self.subject.is_some() {
                        Button::Search
                    } else {
                        Button::Open
                    };
                    section = item(
                        section,
                        b,
                        Row::new(if self.receipt.is_some() || self.available.is_some() || self.tracks_changed {
                            msg::jellyfin_subtitles_search_again()
                        } else {
                            msg::browse_action_retry()
                        }),
                    );
                }
            }
            section = item(section, Button::Back, Row::new(msg::jellyfin_subtitles_back()));
        }
        Form::new().section(section)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nj_platform::i18n::{language_on_this_thread_for_test, SHIPPED};

    #[test]
    fn fit_report() {
        let mut failures = Vec::new();
        for language in SHIPPED {
            let _guard = language_on_this_thread_for_test(language);
            let mut page = Downloads {
                languages: vec![Culture { code: "eng".into(), name: "English".into() }],
                results: vec![serde_json::from_value(serde_json::json!({
                    "Id": "opaque", "Name": "Release", "Format": "srt", "ProviderName": "Provider", "IsHashMatch": true, "HearingImpaired": true
                })).unwrap()],
                ..Default::default()
            };
            let mut table = super::super::FormTable::new(crate::ui::table_screen::BAND_BASE);
            table.table.compact = false;
            let mut check = |page: &Downloads| {
                table.set(page.form(), None);
                failures.extend(
                    table
                        .table
                        .app_fit_failures(crate::ui::table::MENU_MAX_W, language.tag()),
                );
                failures.extend(table.table.app_fit_failures_hugged(language.tag()));
            };
            check(&page);
            page.results.clear();
            page.receipt = Some(Receipt::fixture(Subject::fixture(Target {
                sid: crate::catalog::ServerId::from_raw(0), rk: "film".into(), part: "version".into(),
            }), "eng"));
            for message in [
                msg::jellyfin_subtitles_empty(),
                msg::jellyfin_subtitles_pending(),
                msg::jellyfin_subtitles_ready(),
                msg::jellyfin_subtitles_refused(),
                msg::jellyfin_subtitles_refreshed(),
                msg::jellyfin_subtitles_loading(),
                msg::jellyfin_subtitles_searching(),
                msg::jellyfin_subtitles_downloading(),
                msg::jellyfin_subtitles_indexing(),
                msg::jellyfin_subtitles_unavailable(),
            ] {
                page.status = Some(message);
                check(&page);
            }
            page.receipt = None;
            page.available = Some(42);
            page.usable = true;
            page.status = Some(msg::jellyfin_subtitles_ready());
            check(&page);
            page.languages.push(Culture { code: "zun".into(), name: "Zuni".into() });
            page.menu = LanguageMenu::Quick;
            check(&page);
            page.menu = LanguageMenu::Index { start: 0, span: PAGE };
            check(&page);
        }
        crate::ui::table::assert_no_fit_failures(&failures);
    }
}
