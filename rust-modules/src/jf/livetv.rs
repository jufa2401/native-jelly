//! The Live TV guide: every channel in the server's order, each with its programmes from the one on
//! now to [`HORIZON_S`] ahead. Programme times are kept RELATIVE to the moment the answer was read
//! ([`Programme::start_ms`]), so a reader ages them by how long ago it received the guide; the
//! guide also carries that moment ([`Guide::read_unix_s`]) for a reader that labels a time axis.
use super::api::Q;
use super::models::BaseItemDto;
use super::signed_in::{RequestError, SignedIn};
use super::convert::iso_to_unix;
use crate::catalog::ServerId;
use crate::http::Method;
use serde::Deserialize;

/// How far ahead the guide reads: the programmes starting within it.
pub(crate) const HORIZON_S: i64 = 12 * 3600;
/// At most this many programmes a channel within [`HORIZON_S`] (one every quarter hour), so a
/// server with hundreds of channels answers a bounded page; sorted by start, a cut shortens the far
/// end of the guide for every channel alike.
const PER_CHANNEL: i64 = 48;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Programme {
    pub name: String,
    pub overview: String,
    /// When it starts and ends, in milliseconds from the moment the guide was read; a programme
    /// on air now starts at or before 0.
    pub start_ms: i64,
    pub end_ms: i64,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Channel {
    /// The channel item itself, as the server sent it: the catalog row a tile draws and a play
    /// starts from is built from it (`catalog_fetch::jf_row::row`).
    pub item: BaseItemDto,
    /// As the tuner numbers it (`"7"`, `"7.1"`), else as [`super::convert::lineup_numbers`] does.
    pub number: String,
    /// Marked a favourite by the signed-in user ([`set_favourite`]).
    pub favourite: bool,
    /// In start order and never overlapping, from the one on air when the guide was read (if
    /// any); none has ended by then.
    pub programmes: Vec<Programme>,
}

impl Channel {
    /// The programme on air `at_ms` after the guide was read.
    pub(crate) fn on_at(&self, at_ms: i64) -> Option<&Programme> {
        self.programmes.iter().find(|p| p.start_ms <= at_ms && at_ms < p.end_ms)
    }

    /// The first programme to start after `at_ms`.
    pub(crate) fn after(&self, at_ms: i64) -> Option<&Programme> {
        self.programmes.iter().find(|p| p.start_ms > at_ms)
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Guide {
    pub channels: Vec<Channel>,
    /// The moment the guide was read, in Unix seconds: programme time 0.
    pub read_unix_s: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Error {
    /// The sign-in changed or was refused.
    Forbidden,
    Failed,
}

impl From<RequestError> for Error {
    fn from(error: RequestError) -> Self {
        match error {
            RequestError::Changed | RequestError::Refused => Self::Forbidden,
            RequestError::Unavailable => Self::Failed,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Page {
    #[serde(default)]
    items: Vec<BaseItemDto>,
}

/// Read the guide from `sid`'s signed-in user. A server with no Live TV answers no channels.
pub(crate) fn guide(sid: ServerId) -> Result<Guide, Error> {
    let session = SignedIn::capture(sid)?;
    let read = |path: String| -> Result<Vec<BaseItemDto>, Error> {
        let body = session.send(Method::Get, &path, None)?;
        Ok(serde_json::from_slice::<Page>(&body).map_err(|_| Error::Failed)?.items)
    };
    let channels = read(Q::new("/LiveTv/Channels").s("userId", &session.user).b("AddCurrentProgram", true)
        .s("Fields", "Overview").b("EnableUserData", true).i("ImageTypeLimit", 1)
        .s("EnableImageTypes", "Primary").build())?;
    let now_s = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    // The schedule is a nicety: a guide that will not say leaves the programmes out, not the
    // channels, and each keeps the one on now that the channel list carried.
    let upcoming = if channels.is_empty() { Vec::new() } else {
        read(Q::new("/LiveTv/Programs").s("UserId", &session.user)
            .s("MinEndDate", &iso(now_s)).s("MaxStartDate", &iso(now_s + HORIZON_S))
            .s("SortBy", "StartDate").s("Fields", "Overview").b("EnableImages", false)
            .b("EnableUserData", false).i("Limit", PER_CHANNEL * channels.len() as i64).build())
            .unwrap_or_default()
    };
    Ok(Guide { channels: assemble(channels, &upcoming, now_s), read_unix_s: now_s })
}

/// The channels, each with its programmes of `upcoming` and its `CurrentProgram`, in start order:
/// none that has ended by `now_s`, and none overlapping one that starts before it (a guide that
/// lists two at once keeps the earlier).
fn assemble(channels: Vec<BaseItemDto>, upcoming: &[BaseItemDto], now_s: i64) -> Vec<Channel> {
    let programme = |p: &BaseItemDto| -> Option<Programme> {
        let start = iso_to_unix(p.start_date.as_deref()?);
        let end = iso_to_unix(p.end_date.as_deref()?);
        (start > 0 && end > start).then(|| Programme {
            name: p.name.clone(),
            overview: p.overview.clone().unwrap_or_default(),
            start_ms: (start - now_s) * 1000,
            end_ms: (end - now_s) * 1000,
        })
    };
    let numbers = super::convert::lineup_numbers(&channels);
    channels.into_iter().zip(numbers).map(|(mut item, number)| {
        let mut all: Vec<Programme> = item.current_program.take().and_then(|p| programme(&p)).into_iter()
            .chain(upcoming.iter().filter(|p| p.channel_id.as_deref() == Some(item.id.as_str()))
                .filter_map(programme))
            .filter(|p| p.end_ms > 0)
            .collect();
        all.sort_by_key(|p| (p.start_ms, p.end_ms));
        let mut programmes: Vec<Programme> = Vec::with_capacity(all.len());
        for p in all {
            if programmes.last().is_none_or(|last| p.start_ms >= last.end_ms) { programmes.push(p); }
        }
        let favourite = item.user_data.as_ref().is_some_and(|data| data.is_favorite);
        Channel { number, favourite, item, programmes }
    }).collect()
}

/// Mark channel `id` a favourite of `sid`'s signed-in user (`on`), or unmark it:
/// `POST`/`DELETE /UserFavoriteItems/{id}`, the server's own favourites, which every client shares.
pub(crate) fn set_favourite(sid: ServerId, id: &str, on: bool) -> Result<(), Error> {
    let session = SignedIn::capture(sid)?;
    let path = Q::new(format!("/UserFavoriteItems/{}", super::ids::normalize(id))).s("userId", &session.user).build();
    session.send(if on { Method::Post } else { Method::Delete }, &path, None)?;
    Ok(())
}

/// Unix seconds as the UTC timestamp the server's date filters read.
fn iso(unix_s: i64) -> String {
    let days = unix_s.div_euclid(86_400);
    let secs = unix_s.rem_euclid(86_400);
    // civil from days (Howard Hinnant)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", secs / 3600, secs % 3600 / 60, secs % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn programme(channel: &str, name: &str, start: &str, end: &str) -> BaseItemDto {
        BaseItemDto { name: name.into(), channel_id: Some(channel.into()),
            start_date: Some(start.into()), end_date: Some(end.into()), ..Default::default() }
    }

    #[test]
    fn a_timestamp_reads_back_as_the_same_instant() {
        for s in ["2026-12-07T04:30:00Z", "2024-02-29T23:59:59Z", "1999-12-31T00:00:00Z"] {
            assert_eq!(iso(iso_to_unix(s)), s);
        }
    }

    #[test]
    fn each_channel_carries_its_programmes_in_order_from_the_one_on_now() {
        let now = iso_to_unix("2026-12-07T04:40:00Z");
        let mut one = BaseItemDto { id: "c1".into(), name: "One".into(), number: Some("1".into()), ..Default::default() };
        one.current_program = Some(Box::new(programme("c1", "Test Card Hour", "2026-12-07T04:00:00Z", "2026-12-07T05:00:00Z")));
        let two = BaseItemDto { id: "c2".into(), name: "Two".into(), ..Default::default() };
        let upcoming = [
            programme("c2", "Later on two", "2026-12-07T06:00:00Z", "2026-12-07T07:00:00Z"),
            programme("c1", "The Tone Show", "2026-12-07T05:00:00Z", "2026-12-07T05:30:00Z"),
            programme("c1", "Bars After Dark", "2026-12-07T05:30:00Z", "2026-12-07T06:00:00Z"),
            programme("c2", "Sooner on two", "2026-12-07T05:00:00Z", "2026-12-07T06:00:00Z"),
        ];
        let guide = assemble(vec![one, two], &upcoming, now);
        let names = |c: &Channel| c.programmes.iter().map(|p| p.name.clone()).collect::<Vec<_>>();
        assert_eq!(guide.iter().map(|c| c.item.name.as_str()).collect::<Vec<_>>(), ["One", "Two"]);
        assert_eq!(guide[0].number, "1");
        assert_eq!(names(&guide[0]), ["Test Card Hour", "The Tone Show", "Bars After Dark"]);
        assert_eq!(guide[0].on_at(0), Some(&Programme { name: "Test Card Hour".into(), overview: String::new(),
            start_ms: -40 * 60_000, end_ms: 20 * 60_000 }));
        assert_eq!(guide[0].after(0).map(|p| (p.name.as_str(), p.start_ms)), Some(("The Tone Show", 20 * 60_000)));
        // Nothing on air: the next is the soonest to start.
        assert_eq!(guide[1].on_at(0), None);
        assert_eq!(names(&guide[1]), ["Sooner on two", "Later on two"]);
    }

    /// The schedule repeats the programme on now, and a guide may list two at once: each shows once.
    #[test]
    fn a_programme_listed_twice_or_overlapping_shows_once() {
        let now = iso_to_unix("2026-12-07T04:40:00Z");
        let mut one = BaseItemDto { id: "c1".into(), ..Default::default() };
        one.current_program = Some(Box::new(programme("c1", "On now", "2026-12-07T04:00:00Z", "2026-12-07T05:00:00Z")));
        let upcoming = [
            programme("c1", "On now", "2026-12-07T04:00:00Z", "2026-12-07T05:00:00Z"),
            programme("c1", "Clash", "2026-12-07T04:30:00Z", "2026-12-07T05:30:00Z"),
            programme("c1", "After", "2026-12-07T05:00:00Z", "2026-12-07T06:00:00Z"),
        ];
        let guide = assemble(vec![one], &upcoming, now);
        assert_eq!(guide[0].programmes.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["On now", "After"]);
    }

    #[test]
    fn a_programme_that_has_already_ended_is_not_on_now() {
        let now = iso_to_unix("2026-12-07T05:10:00Z");
        let mut one = BaseItemDto { id: "c1".into(), ..Default::default() };
        one.current_program = Some(Box::new(programme("c1", "Over", "2026-12-07T04:00:00Z", "2026-12-07T05:00:00Z")));
        assert!(assemble(vec![one], &[], now)[0].programmes.is_empty());
    }
}
