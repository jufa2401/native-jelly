//! Custom Jellyfin video playlists. The media ID opens a title; PlaylistItemId identifies
//! one occurrence for move/remove, even when the same title appears twice.
use super::{api::Q, ids, images, models::BaseItemDto, ticks};
use super::signed_in::{RequestError, SignedIn};
use crate::catalog::{self, ServerId};
use crate::http::Method;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Playlist {
    pub id: String,
    pub name: String,
    pub thumb: String,
    pub overview: String,
    pub count: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Entry {
    pub id: String,
    pub name: String,
    pub rating_key: String,
    pub thumb: String,
    pub overview: String,
    pub year: Option<i32>,
    pub runtime_ms: Option<i64>,
    pub rating: Option<f64>,
    pub certificate: String,
    pub genres: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Request {
    List,
    Entries {
        playlist: String,
    },
    Create {
        name: String,
        item: Option<String>,
    },
    Rename {
        playlist: String,
        name: String,
    },
    Add {
        playlist: String,
        item: String,
    },
    Remove {
        playlist: String,
        entry: String,
    },
    Move {
        playlist: String,
        entry: String,
        index: usize,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Reply {
    Lists(Vec<Playlist>),
    Entries(Vec<Entry>),
    Created(Playlist),
    AlreadyPresent,
    Saved,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Error {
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

pub(crate) struct Session(SignedIn);

impl Session {
    pub fn capture(sid: ServerId) -> Result<Self, Error> {
        Ok(Self(SignedIn::capture(sid)?))
    }

    pub fn execute(self, request: Request) -> Result<Reply, Error> {
        request.run(&self.0.user, &mut |method, path, payload| {
            let bytes = payload.map(|json| json.to_string());
            Ok(self.0.send(method, path, bytes.as_deref().map(str::as_bytes))?)
        })
    }
}

type SendRequest<'a> = dyn FnMut(Method, &str, Option<Value>) -> Result<Vec<u8>, Error> + 'a;

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Page<T> {
    items: Vec<T>,
    total_record_count: usize,
}

/// Convert each 100-item page before fetching the next. Full server DTOs include fields for
/// every media kind and are much larger than the cards we retain on the TV.
fn read_pages<T>(
    path: &str,
    user: &str,
    fields: &str,
    project: impl Fn(BaseItemDto) -> Option<T>,
    send: &mut SendRequest<'_>,
) -> Result<Vec<T>, Error> {
    let mut rows = Vec::new();
    let mut offset = 0;
    loop {
        let query = Q::new(path)
            .s("userId", user)
            .s("Fields", fields)
            .b("EnableImages", true)
            .s("EnableImageTypes", "Primary")
            .i("ImageTypeLimit", 1)
            .b("EnableUserData", false)
            .i("StartIndex", offset as i64)
            .i("Limit", 100)
            .build();
        let body = send(Method::Get, &query, None)?;
        let page: Page<BaseItemDto> = serde_json::from_slice(&body).map_err(|_| Error::Failed)?;
        if page.items.iter().any(|item| item.id.is_empty()) {
            return Err(Error::Failed);
        }
        if page.items.is_empty() {
            return Ok(rows);
        }
        offset += page.items.len();
        rows.extend(page.items.into_iter().filter_map(&project));
        if offset >= page.total_record_count {
            return Ok(rows);
        }
    }
}

impl From<BaseItemDto> for Playlist {
    fn from(item: BaseItemDto) -> Self {
        Self {
            thumb: images::primary(&item),
            count: item.child_count.and_then(|n| u32::try_from(n).ok()),
            overview: item.overview.unwrap_or_default(),
            id: item.id,
            name: item.name,
        }
    }
}

impl From<BaseItemDto> for Entry {
    fn from(item: BaseItemDto) -> Self {
        let (thumb, _) = images::poster_and_still(&item);
        let name = match (
            item.series_name,
            item.parent_index_number,
            item.index_number,
        ) {
            (Some(series), Some(s), Some(e)) => {
                format!("{series} · S{s:02}E{e:02} · {}", item.name)
            }
            _ => item.name,
        };
        let rating_key = if item.media_type.as_deref() == Some("Audio") {
            String::new()
        } else {
            ids::rating_key(&item.id)
        };
        Self {
            id: item.playlist_item_id.unwrap_or_default(),
            name,
            rating_key,
            thumb,
            overview: item.overview.unwrap_or_default(),
            year: item.production_year.and_then(|n| i32::try_from(n).ok()).filter(|n| *n > 0),
            runtime_ms: item.run_time_ticks.map(ticks::to_ms).filter(|n| *n > 0),
            rating: item.community_rating.filter(|n| (0.0..=10.0).contains(n)),
            certificate: item.official_rating.unwrap_or_default(),
            genres: item.genres,
        }
    }
}

/// Some Jellyfin versions give duplicate videos identical PlaylistItemIds. Only those
/// occurrences use positional keys; the order fingerprint ties a key to what the viewer saw.
fn entries(items: Vec<(String, Entry)>) -> Vec<Entry> {
    let mut counts = HashMap::<String, usize>::new();
    for (_, entry) in &items {
        *counts.entry(entry.id.clone()).or_default() += 1;
    }
    let stamp = order_stamp(items.iter().map(|(guid, _)| guid.as_str()));
    items
        .into_iter()
        .enumerate()
        .map(|(index, (_, mut entry))| {
            if entry.id.is_empty() || counts[&entry.id] > 1 {
                // Jellyfin wire IDs are GUIDs. A '#' prefix is local to this editor.
                entry.id = format!("#{index}:{stamp}");
            }
            entry
        })
        .collect()
}

fn order_stamp<'a>(ids: impl Iterator<Item = &'a str>) -> String {
    let joined = ids.map(ids::normalize).collect::<Vec<_>>().join(",");
    nj_base::sha256::sha256(joined.as_bytes())[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn membership(path: &str, send: &mut SendRequest<'_>) -> Result<Vec<String>, Error> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Membership {
        item_ids: Vec<String>,
    }
    let bytes = send(Method::Get, path, None)?;
    let membership: Membership = serde_json::from_slice(&bytes).map_err(|_| Error::Failed)?;
    Ok(membership.item_ids)
}

/// Jellyfin's ID-based delete can remove both copies, and its move can pick the first.
/// Re-read the full, unfiltered membership before replacing only Ids. If another client
/// changed the order or a parent control hid a row, require the viewer to reload.
fn edit_position(
    path: &str,
    key: &str,
    destination: Option<usize>,
    send: &mut SendRequest<'_>,
) -> Result<Reply, Error> {
    let (index, stamp) = key.split_once(':').ok_or(Error::Failed)?;
    let index: usize = index.parse().map_err(|_| Error::Failed)?;
    let mut item_ids = membership(path, send)?;
    if index >= item_ids.len()
        || destination.is_some_and(|i| i >= item_ids.len())
        || order_stamp(item_ids.iter().map(String::as_str)) != stamp
    {
        return Err(Error::Failed);
    }
    let selected = item_ids.remove(index);
    if let Some(i) = destination {
        item_ids.insert(i, selected);
    }
    send(Method::Post, path, Some(json!({"Ids":item_ids})))?;
    Ok(Reply::Saved)
}

fn segment(id: &str) -> Result<String, Error> {
    if matches!(id, "" | "." | "..") {
        return Err(Error::Failed);
    }
    Ok(catalog::urlenc_str(id))
}

fn playlist_path(playlist: &str) -> Result<String, Error> {
    Ok(format!("/Playlists/{}", segment(playlist)?))
}

fn playlist_name(name: &str) -> Result<&str, Error> {
    let name = name.trim();
    if name.is_empty() {
        Err(Error::Failed)
    } else {
        Ok(name)
    }
}

// Overlapping pages can appear if another client edits a playlist during the read. An
// ambiguous occurrence must be reloaded before the editor can issue moves by index.
fn unique_ids<'a>(ids: impl Iterator<Item = &'a str>) -> Result<(), Error> {
    let mut seen = HashSet::new();
    for id in ids {
        if id.is_empty() || !seen.insert(id) {
            return Err(Error::Failed);
        }
    }
    Ok(())
}

impl Request {
    fn run(self, user: &str, send: &mut SendRequest<'_>) -> Result<Reply, Error> {
        match self {
            Self::List => {
                let path = Q::new("/Items")
                    .b("Recursive", true)
                    .s("IncludeItemTypes", "Playlist")
                    .s("SortBy", "SortName")
                    .s("SortOrder", "Ascending")
                    .build();
                let lists = read_pages(&path, user, "ChildCount,Overview", |item| {
                    (item.media_type.as_deref() != Some("Audio")).then(|| Playlist::from(item))
                }, send)?;
                unique_ids(lists.iter().map(|p| p.id.as_str()))?;
                Ok(Reply::Lists(lists))
            }
            Self::Entries { playlist } => {
                let path = format!("{}/Items", playlist_path(&playlist)?);
                let rows = read_pages(&path, user, "Overview,Genres", |item| {
                    Some((item.id.clone(), Entry::from(item)))
                }, send)?;
                Ok(Reply::Entries(entries(rows)))
            }
            Self::Create { name, item } => {
                #[derive(Deserialize)]
                #[serde(rename_all = "PascalCase")]
                struct Created {
                    id: String,
                }
                let name = playlist_name(&name)?;
                let ids: Vec<_> = item
                    .map(|key| ids::guid_of_key(&key).ok_or(Error::Failed))
                    .transpose()?
                    .into_iter()
                    .collect();
                let data = json!({"Name": name, "Ids": ids, "MediaType": "Video", "UserId": user, "IsPublic": false});
                let bytes = send(Method::Post, "/Playlists", Some(data))?;
                let created: Created = serde_json::from_slice(&bytes).map_err(|_| Error::Failed)?;
                if created.id.is_empty() {
                    return Err(Error::Failed);
                }
                Ok(Reply::Created(Playlist {
                    id: created.id,
                    name: name.into(),
                    count: Some(ids.len() as u32),
                    ..Default::default()
                }))
            }
            Self::Rename { playlist, name } => {
                // Omitted fields preserve membership, existing shares and public visibility.
                send(
                    Method::Post,
                    &playlist_path(&playlist)?,
                    Some(json!({"Name": playlist_name(&name)?})),
                )?;
                Ok(Reply::Saved)
            }
            Self::Add { playlist, item } => {
                let guid = ids::guid_of_key(&item).ok_or(Error::Failed)?;
                let playlist = playlist_path(&playlist)?;
                if membership(&playlist, send)?.iter().any(|id| ids::normalize(id) == guid) {
                    return Ok(Reply::AlreadyPresent);
                }
                let path = Q::new(format!("{playlist}/Items"))
                    .s("ids", &guid)
                    .build();
                send(Method::Post, &path, None)?;
                Ok(Reply::Saved)
            }
            Self::Remove { playlist, entry } => {
                if let Some(key) = entry.strip_prefix('#') {
                    return edit_position(&playlist_path(&playlist)?, key, None, send);
                }
                if entry.is_empty() {
                    return Err(Error::Failed);
                }
                let path = Q::new(format!("{}/Items", playlist_path(&playlist)?))
                    .s("entryIds", &entry)
                    .build();
                send(Method::Delete, &path, None)?;
                Ok(Reply::Saved)
            }
            Self::Move {
                playlist,
                entry,
                index,
            } => {
                if let Some(key) = entry.strip_prefix('#') {
                    return edit_position(&playlist_path(&playlist)?, key, Some(index), send);
                }
                let path = format!(
                    "{}/Items/{}/Move/{index}",
                    playlist_path(&playlist)?,
                    segment(&entry)?
                );
                send(Method::Post, &path, None)?;
                Ok(Reply::Saved)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_pages_remain_scoped_to_the_viewer_and_filter_audio() {
        let result = Request::List.run("viewer", &mut |method, path, _| {
            assert_eq!(method, Method::Get);
            assert_eq!(path.matches('?').count(), 1);
            assert!(path.contains("IncludeItemTypes=Playlist"));
            assert!(path.contains("&userId=viewer&"));
            assert!(path.contains("EnableImages=true"));
            assert!(path.contains("ChildCount"));
            let (id, kind) = if path.contains("StartIndex=0") {
                ("a", "Audio")
            } else {
                ("v", "Video")
            };
            Ok(
                json!({"TotalRecordCount":2,"Items":[{"Id":id,"Name":id,"MediaType":kind}]})
                    .to_string()
                    .into_bytes(),
            )
        });
        assert_eq!(
            result,
            Ok(Reply::Lists(vec![Playlist {
                id: "v".into(),
                name: "v".into(),
                ..Default::default()
            }]))
        );
        assert_eq!(unique_ids(["a", "a"].into_iter()), Err(Error::Failed));
        assert_eq!(unique_ids([""].into_iter()), Err(Error::Failed));
    }

    #[test]
    fn creating_with_a_title_is_one_private_video_playlist_request() {
        let item = "22222222222222222222222222222222";
        let key = ids::rating_key(item);
        let request = Request::Create {
            name: " Family & friends ".into(),
            item: Some(key),
        };
        let result = request.run("viewer", &mut |method, path, body| {
            assert_eq!((method, path), (Method::Post, "/Playlists"));
            assert_eq!(
                body,
                Some(json!({"Name":"Family & friends", "UserId":"viewer",
                "MediaType":"Video", "IsPublic":false, "Ids":[item]}))
            );
            Ok(br#"{"Id":"p"}"#.to_vec())
        });
        assert_eq!(
            result,
            Ok(Reply::Created(Playlist {
                id: "p".into(),
                name: "Family & friends".into(),
                count: Some(1),
                ..Default::default()
            }))
        );
        let invalid = Request::Create {
            name: "  ".into(),
            item: None,
        };
        assert_eq!(
            invalid.run("viewer", &mut |_, _, _| unreachable!()),
            Err(Error::Failed)
        );
    }

    #[test]
    fn a_rename_changes_only_the_name() {
        let result = Request::Rename {
            playlist: "p".into(),
            name: "New name".into(),
        }
        .run("viewer", &mut |method, path, body| {
            assert_eq!((method, path), (Method::Post, "/Playlists/p"));
            assert_eq!(body, Some(json!({"Name":"New name"})));
            Ok(vec![])
        });
        assert_eq!(result, Ok(Reply::Saved));
    }

    #[test]
    fn adding_an_existing_title_performs_no_write() {
        let guid = "abcdef01-2345-6789-abcd-0123456789ab";
        let req = Request::Add { playlist: "p".into(), item: ids::rating_key(guid) };
        let mut calls = Vec::new();
        let result = req.run("viewer", &mut |method, path, _| {
            calls.push((method, path.to_owned()));
            Ok(json!({"ItemIds":[guid.to_uppercase()]}).to_string().into_bytes())
        });
        assert_eq!(calls, [(Method::Get, "/Playlists/p".to_string())]);
        assert_eq!(result, Ok(Reply::AlreadyPresent));
    }

    #[test]
    fn adding_a_new_title_posts_once_to_the_selected_playlist() {
        let guid = "abcdef0123456789abcd0123456789ab";
        let req = Request::Add { playlist: "p".into(), item: ids::rating_key(guid) };
        let mut calls = Vec::new();
        let result = req.run("viewer", &mut |method, path, _| {
            calls.push((method, path.to_owned()));
            Ok(br#"{"ItemIds":[]}"#.to_vec())
        });
        assert_eq!(calls, [
            (Method::Get, "/Playlists/p".to_owned()),
            (Method::Post, format!("/Playlists/p/Items?ids={guid}")),
        ]);
        assert_eq!(result, Ok(Reply::Saved));
    }

    #[test]
    fn duplicate_titles_keep_the_entry_id_across_pages_and_edits() {
        let media_id = "11111111111111111111111111111111";
        let mut page = 0;
        let result = Request::Entries { playlist:"p".into() }.run("viewer", &mut |method, path, _| {
            assert_eq!(method, Method::Get);
            assert!(path.starts_with("/Playlists/p/Items?"));
            assert!(path.contains(&format!("StartIndex={page}")));
            let id = format!("occurrence-{page}");
            page += 1;
            Ok(json!({"TotalRecordCount":2,"Items":[{"Id":media_id,"Name":"Pilot","Type":"Episode",
                "PlaylistItemId":id,"SeriesName":"Show","ParentIndexNumber":1,"IndexNumber":1}]}).to_string().into_bytes())
        }).unwrap();
        let Reply::Entries(rows) = result else {
            panic!("expected entries")
        };
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].rating_key, rows[1].rating_key);
        assert_eq!(rows[0].name, "Show · S01E01 · Pilot");
        assert_ne!(rows[0].id, rows[1].id);
        let entry = rows[1].id.clone();
        for (req, method, path) in [
            (
                Request::Move {
                    playlist: "p".into(),
                    entry: entry.clone(),
                    index: 0,
                },
                Method::Post,
                "/Playlists/p/Items/occurrence-1/Move/0",
            ),
            (
                Request::Remove {
                    playlist: "p".into(),
                    entry,
                },
                Method::Delete,
                "/Playlists/p/Items?entryIds=occurrence-1",
            ),
        ] {
            assert_eq!(
                req.run("viewer", &mut |m, p, body| {
                    assert_eq!((m, p, body), (method, path, None));
                    Ok(vec![])
                }),
                Ok(Reply::Saved)
            );
        }
    }

    #[test]
    fn playlist_covers_and_movie_details_use_the_library_image_paths() {
        let film = "12222222222222222222222222222222";
        let entry_rows = Request::Entries { playlist: "p".into() }.run("viewer", &mut |_, path, _| {
            assert!(path.contains("EnableImages=true") && path.contains("Genres") && path.contains("Overview"));
            Ok(json!({"TotalRecordCount":1,"Items":[{"Id":film,"Name":"Dusk","Type":"Movie",
                "PlaylistItemId":"occurrence","ImageTags":{"Primary":"p1"},"ProductionYear":2024,
                "Overview":"Across the mountains.","RunTimeTicks":54000000000i64,
                "CommunityRating":7.7,"OfficialRating":"PG","Genres":["Drama","Mystery"]}]}).to_string().into_bytes())
        });
        let Reply::Entries(rows) = entry_rows.unwrap() else { panic!("expected entries") };
        let movie = &rows[0];
        assert_eq!(movie.id, "occurrence");
        assert_eq!(movie.rating_key, ids::rating_key(film));
        assert_eq!(movie.thumb, images::art_path(film, "thumb", Some("p1")));
        assert_eq!(movie.overview, "Across the mountains.");
        assert_eq!((movie.year, movie.runtime_ms, movie.rating), (Some(2024), Some(5_400_000), Some(7.7)));
        assert_eq!(movie.certificate, "PG");
        assert_eq!(movie.genres, ["Drama", "Mystery"]);

        let dto: BaseItemDto = serde_json::from_value(json!({"Id":film,"Name":"Weekend","ChildCount":2,
            "Overview":"Our favourites","ImageTags":{"Primary":"cover"}})).unwrap();
        let playlist = Playlist::from(dto);
        assert_eq!(playlist.thumb, images::art_path(film, "thumb", Some("cover")));
        assert_eq!(playlist.count, Some(2));
        assert_eq!(playlist.overview, "Our favourites");
    }

    #[test]
    fn episodes_use_show_posters_and_missing_movie_facts_remain_absent() {
        let series = "33333333333333333333333333333333";
        let it: BaseItemDto = serde_json::from_value(json!({"Id":"21111111111111111111111111111111",
            "Name":"Pilot","Type":"Episode","SeriesId":series,"SeriesPrimaryImageTag":"portrait",
            "ImageTags":{"Primary":"still"},"RunTimeTicks":0})).unwrap();
        let entry = Entry::from(it);
        assert_eq!(entry.thumb, images::art_path(series, "thumb", Some("portrait")));
        assert_eq!((entry.year, entry.runtime_ms, entry.rating), (None, None, None));
        assert!(entry.genres.is_empty());
        assert!(entry.certificate.is_empty());
        assert!(entry.overview.is_empty());
    }

    #[test]
    fn repeated_ids_on_jellyfin_12_edit_only_the_selected_occurrence() {
        let a = "123456789abcdef00123456789abcdef";
        let b = "abcdef0123456789abcdef0123456789";
        let rows = [a, b, a].map(|id| json!({"Id":id,"PlaylistItemId":id,"Name":id}));
        let items: Vec<BaseItemDto> = serde_json::from_value(json!(rows)).unwrap();
        let rows = entries(items.into_iter().map(|item| (item.id.clone(), Entry::from(item))).collect());
        assert_ne!(rows[0].id, rows[2].id);
        assert_eq!(rows[1].id, b);
        let playlist = "p".to_owned();
        let entry = rows[2].id.clone();
        for (req, expected) in [
            (
                Request::Move {
                    playlist: playlist.clone(),
                    entry: entry.clone(),
                    index: 0,
                },
                json!([a, a, b]),
            ),
            (
                Request::Remove {
                    playlist: playlist.clone(),
                    entry: entry.clone(),
                },
                json!([a, b]),
            ),
        ] {
            let mut calls = 0;
            assert_eq!(
                req.run("viewer", &mut |method, path, payload| {
                    assert_eq!(path, "/Playlists/p");
                    calls += 1;
                    if calls == 1 {
                        assert_eq!(method, Method::Get);
                        return Ok(json!({"ItemIds":[a,b,a]}).to_string().into_bytes());
                    }
                    assert_eq!(method, Method::Post);
                    assert_eq!(payload, Some(json!({"Ids":expected})));
                    Ok(Vec::new())
                }),
                Ok(Reply::Saved)
            );
            assert_eq!(calls, 2);
        }
        let result = Request::Remove { playlist, entry }.run("viewer", &mut |method, _, _| {
            assert_eq!(
                method,
                Method::Get,
                "a concurrent edit requires another read before writing"
            );
            Ok(json!({"ItemIds":[b,a,a]}).to_string().into_bytes())
        });
        assert_eq!(result, Err(Error::Failed));
    }
}
