use crate::jf::subtitles::{Action, Error, Outcome, Session, Target, TrackUpdate};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};

pub(crate) struct Command {
    pub action: Action,
    pub reply: Sender<Result<Outcome, Error>>,
}

pub(crate) struct Pending {
    target: Target,
    publishes: bool,
    reply: Sender<Result<Outcome, Error>>,
    finished: Receiver<Completed>,
}

struct Completed {
    session: Session,
    result: Result<Outcome, Error>,
    tracks: Option<TrackUpdate>,
}

pub(crate) fn execute(command: Command, pending: &mut Vec<Pending>) {
    let target = command.action.target().clone();
    let publishes = matches!(command.action, Action::Refresh(_) | Action::Download(..));
    if publishes && pending.iter().any(|p| p.publishes && p.target == target) {
        let _ = command.reply.send(Err(Error::Busy));
        return;
    }
    let session = match Session::capture(&target) {
        Ok(session) => session,
        Err(e) => {
            let _ = command.reply.send(Err(e));
            return;
        }
    };
    // The store owns track delivery even when the viewer leaves the download menu early.
    let (tx, finished) = mpsc::channel();
    let progress = command.reply.clone();
    pending.push(Pending {
        target,
        publishes,
        finished,
        reply: command.reply,
    });
    nj_base::task::spawn_small("subtitle provider", move || {
        let mut tracks = None;
        let result = session.run(
            command.action,
            || {
                let _ = progress.send(Ok(Outcome::Indexing));
                nj_machine::idle::invalidate();
            },
            |rows| tracks = Some(rows),
        );
        let _ = tx.send(Completed {
            session,
            result,
            tracks,
        });
        nj_machine::idle::invalidate();
    });
}

pub(crate) fn pump(pending: &mut Vec<Pending>, state: &mut super::MetadataState) -> bool {
    let mut changed = false;
    pending.retain(|p| match p.finished.try_recv() {
        Ok(done) => {
            if done.session.is_current() {
                if let Some(rows) = done.tracks {
                    changed |= publish(&p.target, &rows, state);
                }
                let _ = p.reply.send(done.result);
            } else {
                let _ = p.reply.send(Err(Error::Changed));
            }
            false
        }
        Err(TryRecvError::Disconnected) => {
            let _ = p.reply.send(Err(Error::Unavailable));
            false
        }
        Err(TryRecvError::Empty) => true,
    });
    changed
}

fn publish(target: &Target, update: &TrackUpdate, state: &mut super::MetadataState) -> bool {
    let subs = super::convert_streams(&update.rows).subs;
    let mut changed = false;
    if let Some(d) = &mut state.current {
        if d.sid == target.sid && d.rk == target.rk {
            if let Some(v) = d.versions.iter_mut().find(|v| v.facts.part == target.part) {
                v.facts.subs = subs.clone();
                changed = true;
            }
            if d.part == target.part {
                if let Some(id) = d
                    .tracks
                    .subtitle
                    .filter(|&id| d.subs.iter().any(|s| s.id == id && s.external))
                {
                    // An earlier sidecar can change index when Jellyfin sorts in the new file.
                    // Drop an unidentifiable choice rather than selecting a different file occupying that index.
                    let mut listed = d.subs.iter().filter(|s| s.external);
                    let same_baseline = listed.clone().count() == update.remap.len()
                        && listed.all(|s| update.remap.iter().any(|(old, _)| *old == s.id));
                    d.tracks.subtitle = if same_baseline {
                        update
                            .remap
                            .iter()
                            .find(|(old, _)| *old == id)
                            .and_then(|(_, next)| *next)
                    } else {
                        None
                    };
                }
                d.tracks = d.tracks.valid_for(&d.audio, &subs);
                d.subs = subs.clone();
                changed = true;
            }
        }
    }
    if let Some(item) = &mut state.playing {
        if item.sid == target.sid && item.rk == target.rk && item.part == target.part {
            item.subs = subs;
            changed = true;
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{ServerId, Stream};
    use crate::metadata::{MetadataState, PlayingItem};

    #[test]
    fn an_existing_explicit_choice_follows_its_sidecar_across_reindexing() {
        let target = Target {
            sid: ServerId::UNSET,
            rk: "movie".into(),
            part: "file".into(),
        };
        let mut state = MetadataState::default();
        state.current = Some(crate::metadata::Detail {
            sid: target.sid,
            rk: target.rk.clone(),
            part: target.part.clone(),
            subs: vec![crate::metadata::Stream {
                id: 1,
                external: true,
                ..Default::default()
            }],
            tracks: crate::metadata::TrackChoice {
                audio: None,
                subtitle: Some(1),
            },
            ..Default::default()
        });
        let row = |id| Stream {
            id,
            index: id - 1,
            stream_type: 3,
            key: format!("/sub/{id}"),
            ..Default::default()
        };
        let update = TrackUpdate {
            rows: vec![row(1), row(2)],
            remap: vec![(1, Some(2))],
        };
        assert!(publish(&target, &update, &mut state));
        assert_eq!(state.current.as_ref().unwrap().tracks.subtitle, Some(2));
    }

    #[test]
    fn a_finished_download_updates_only_the_same_playing_file() {
        let target = Target {
            sid: ServerId::from_raw(0),
            rk: "movie".into(),
            part: "version-a".into(),
        };
        let mut state = MetadataState::default();
        state.playing = Some(PlayingItem {
            rk: target.rk.clone(),
            part: "version-b".into(),
            ..PlayingItem::with_subs(Vec::new())
        });
        let deliver = |state: &mut MetadataState| {
            publish(
                &target,
                &TrackUpdate {
                    rows: vec![Stream {
                        id: 2,
                        index: 1,
                        stream_type: 3,
                        ..Default::default()
                    }],
                    remap: vec![],
                },
                state,
            )
        };
        assert!(!deliver(&mut state));
        assert!(state.playing.as_ref().unwrap().subs.is_empty());
        state.playing.as_mut().unwrap().part = target.part.clone();
        assert!(deliver(&mut state));
        assert_eq!(state.playing.as_ref().unwrap().subs[0].id, 2);
    }
}
