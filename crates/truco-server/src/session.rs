use std::{
    collections::HashMap,
    sync::{Arc, Weak},
    time::Instant,
};

use axum::http::HeaderMap;
use tokio::sync::{Mutex, OwnedMutexGuard};

use crate::{routes::CapacityMatch, AppState, HostedMatch, ServiceError, SessionPolicy};

pub(crate) const MATCH_OWNER_SUBJECT_HEADER: &str = "x-truco-anonymous-subject";

pub(crate) fn owner_subject_from_headers(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(MATCH_OWNER_SUBJECT_HEADER)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
}

pub(crate) async fn load_authorized_hosted_match(
    state: &AppState,
    id: &str,
    owner_subject: Option<&str>,
) -> Result<HostedMatch, ServiceError> {
    let now = Instant::now();
    let mut guard = state.matches.write().await;
    purge_expired_matches_locked(&mut guard, &state.session_policy, now);

    let hosted = guard.get_mut(id).ok_or(ServiceError::MatchNotFound)?;
    authorize_hosted_match(hosted, owner_subject)?;

    if hosted.is_expired(now, &state.session_policy) {
        hosted.expire(now);
    }

    if hosted.is_marked_expired() {
        return Err(ServiceError::MatchExpired);
    }

    Ok(hosted.clone())
}

fn authorize_hosted_match(
    hosted: &HostedMatch,
    owner_subject: Option<&str>,
) -> Result<(), ServiceError> {
    if let Some(expected_owner) = hosted.owner_subject.as_deref() {
        if owner_subject != Some(expected_owner) {
            return Err(ServiceError::MatchForbidden);
        }
    }

    Ok(())
}

/// Serialize mutations of one match, without holding the shared map lock over
/// bot calls. Reload after waiting so every mutation sees its predecessor.
pub(crate) async fn load_hosted_match_for_mutation(
    state: &AppState,
    id: &str,
    owner_subject: Option<&str>,
) -> Result<(HostedMatch, OwnedMutexGuard<()>), ServiceError> {
    let mutation_lock = {
        let matches = state.matches.read().await;
        let hosted = matches.get(id).ok_or(ServiceError::MatchNotFound)?;
        authorize_hosted_match(hosted, owner_subject)?;
        hosted.mutation_lock.clone()
    };
    let mutation_guard = mutation_lock.clone().lock_owned().await;
    let current = load_authorized_hosted_match(state, id, owner_subject).await?;
    if !Arc::ptr_eq(&mutation_lock, &current.mutation_lock) {
        return Err(ServiceError::MatchNotFound);
    }
    if !current.is_active() {
        return Err(truco_engine::EngineError::MatchAlreadyDecided.into());
    }
    Ok((current, mutation_guard))
}

pub(crate) async fn save_hosted_match(
    state: &AppState,
    id: &str,
    mut hosted_match: HostedMatch,
) -> Result<(), ServiceError> {
    let mut guard = state.matches.write().await;
    let current = guard.get_mut(id).ok_or(ServiceError::MatchNotFound)?;
    if !Arc::ptr_eq(&hosted_match.mutation_lock, &current.mutation_lock) {
        return Err(ServiceError::MatchNotFound);
    }
    let now = Instant::now();
    if current.is_expired(now, &state.session_policy) {
        current.expire(now);
        return Err(ServiceError::MatchExpired);
    }
    hosted_match.revision += 1;
    hosted_match.touch(now);
    hosted_match.complete_if_finished(now);
    *current = hosted_match;
    Ok(())
}

pub(crate) async fn resume_hosted_match(
    state: &AppState,
    id: &str,
    owner_subject: Option<&str>,
) -> Result<HostedMatch, ServiceError> {
    let mut matches = state.matches.write().await;
    let now = Instant::now();
    purge_expired_matches_locked(&mut matches, &state.session_policy, now);
    let hosted = matches.get_mut(id).ok_or(ServiceError::MatchNotFound)?;
    authorize_hosted_match(hosted, owner_subject)?;
    if hosted.is_marked_expired() {
        return Err(ServiceError::MatchExpired);
    }
    eprintln!(
        "truco_session event=resume bot_kind={:?} idle_seconds={}",
        hosted.metadata().bot_kind,
        now.saturating_duration_since(hosted.last_activity_at)
            .as_secs()
    );
    hosted.touch(now);
    Ok(hosted.clone())
}

struct Predecessor {
    id: String,
    revision: u64,
    mutation_lock: Arc<Mutex<()>>,
}

pub(crate) struct StartPermit {
    // The owner lock reserves one start at a time for that browser. Dropping
    // the permit on failure or cancellation automatically releases it.
    _owner_guard: Option<OwnedMutexGuard<()>>,
    predecessor: Option<Predecessor>,
    request_id: Option<String>,
}

pub(crate) enum StartAttempt {
    Replay {
        match_id: String,
        hosted: Box<HostedMatch>,
    },
    Proceed(StartPermit),
}

pub(crate) async fn begin_start(
    state: &AppState,
    owner_subject: Option<&str>,
    request_id: Option<&str>,
    replace_match_id: Option<&str>,
) -> Result<StartAttempt, ServiceError> {
    let owner_guard = if let Some(owner) = owner_subject {
        let lock = {
            let mut locks = state.start_locks.lock().await;
            locks.retain(|_, lock| lock.strong_count() > 0);
            if let Some(lock) = locks.get(owner).and_then(Weak::upgrade) {
                lock
            } else {
                let lock = Arc::new(Mutex::new(()));
                locks.insert(owner.to_owned(), Arc::downgrade(&lock));
                lock
            }
        };
        Some(lock.lock_owned().await)
    } else {
        if request_id.is_some() || replace_match_id.is_some() {
            return Err(ServiceError::InvalidStartRequest);
        }
        None
    };
    let mut history = state.recent_match_creations.write().await;
    let mut matches = state.matches.write().await;
    let now = Instant::now();
    purge_expired_matches_locked(&mut matches, &state.session_policy, now);
    purge_recent_match_creations_locked(&mut history, &state.session_policy, now);

    if let Some(request_id) = request_id {
        if request_id.is_empty() {
            return Err(ServiceError::InvalidStartRequest);
        }
        if let Some((match_id, hosted)) = matches.iter().find(|(_, hosted)| {
            hosted.owner_subject.as_deref() == owner_subject
                && hosted.request_id.as_deref() == Some(request_id)
        }) {
            if hosted.is_marked_expired() {
                return Err(ServiceError::MatchExpired);
            }
            eprintln!(
                "truco_session event=start_retry bot_kind={:?}",
                hosted.metadata().bot_kind
            );
            return Ok(StartAttempt::Replay {
                match_id: match_id.clone(),
                hosted: Box::new(hosted.clone()),
            });
        }
    }

    let predecessor = if let Some(id) = replace_match_id {
        let hosted = matches.get(id).ok_or(ServiceError::MatchNotFound)?;
        if hosted.owner_subject.as_deref() != owner_subject {
            return Err(ServiceError::MatchForbidden);
        }
        if hosted.is_marked_expired() {
            return Err(ServiceError::MatchExpired);
        }
        Some(Predecessor {
            id: id.to_string(),
            revision: hosted.revision,
            mutation_lock: hosted.mutation_lock.clone(),
        })
    } else {
        None
    };
    check_start_limits(
        &matches,
        &history,
        owner_subject,
        replace_match_id,
        &state.session_policy,
        now,
    )?;
    Ok(StartAttempt::Proceed(StartPermit {
        _owner_guard: owner_guard,
        predecessor,
        request_id: request_id.map(str::to_owned),
    }))
}

pub(crate) async fn commit_start(
    state: &AppState,
    id: &str,
    mut hosted: HostedMatch,
    permit: StartPermit,
) -> Result<(), ServiceError> {
    // Wait for any already-running predecessor mutation before rechecking the
    // revision. Never hold the shared match map during bot work or this wait.
    let _predecessor_guard = if let Some(predecessor) = &permit.predecessor {
        Some(predecessor.mutation_lock.clone().lock_owned().await)
    } else {
        None
    };
    let mut history = state.recent_match_creations.write().await;
    let mut matches = state.matches.write().await;
    let now = Instant::now();
    purge_expired_matches_locked(&mut matches, &state.session_policy, now);
    purge_recent_match_creations_locked(&mut history, &state.session_policy, now);
    if let Some(predecessor) = &permit.predecessor {
        let current = matches
            .get(&predecessor.id)
            .ok_or(ServiceError::MatchNotFound)?;
        if current.is_marked_expired() {
            return Err(ServiceError::MatchExpired);
        }
        if current.owner_subject != hosted.owner_subject
            || !Arc::ptr_eq(&current.mutation_lock, &predecessor.mutation_lock)
            || current.revision != predecessor.revision
        {
            return Err(ServiceError::MatchChanged);
        }
    }
    check_start_limits(
        &matches,
        &history,
        hosted.owner_subject.as_deref(),
        permit.predecessor.as_ref().map(|p| p.id.as_str()),
        &state.session_policy,
        now,
    )?;
    // A restore reuses its original ID. Never overwrite a live session, a
    // replacement, a completed game, or a more recent expired position.
    if let Some(existing) = matches.get(id) {
        if !existing.is_marked_expired()
            || existing.owner_subject != hosted.owner_subject
            || existing.state != hosted.state
            || existing.replaced
        {
            return Err(ServiceError::MatchChanged);
        }
    }
    let owner = hosted.owner_subject.clone();
    hosted.request_id = permit.request_id;
    hosted.touch(now);
    hosted.complete_if_finished(now);
    if let Some(predecessor) = permit.predecessor {
        let previous = matches
            .get_mut(&predecessor.id)
            .expect("predecessor checked under map lock");
        if previous.is_active() {
            previous.replaced = true;
            previous.expire(now);
        }
    }
    matches.insert(id.to_string(), hosted);
    if let Some(owner) = owner.filter(|_| state.session_policy.creation_rate_limit().is_some()) {
        history.entry(owner).or_default().push(now);
    }
    Ok(())
}

pub(crate) async fn save_new_hosted_match(
    state: &AppState,
    id: &str,
    hosted: HostedMatch,
) -> Result<(), ServiceError> {
    let StartAttempt::Proceed(permit) =
        begin_start(state, hosted.owner_subject.as_deref(), None, None).await?
    else {
        unreachable!("no request ID to replay");
    };
    commit_start(state, id, hosted, permit).await
}

fn check_start_limits(
    matches: &HashMap<String, HostedMatch>,
    history: &HashMap<String, Vec<Instant>>,
    owner: Option<&str>,
    replace_match_id: Option<&str>,
    policy: &SessionPolicy,
    now: Instant,
) -> Result<(), ServiceError> {
    let Some(owner) = owner else {
        return Ok(());
    };
    if let Some(retry_after_seconds) = creation_retry_seconds(history, owner, policy, now) {
        return Err(ServiceError::SessionCreateRateLimited {
            retry_after_seconds,
        });
    }
    if let Some(max) = policy.max_active_per_subject {
        let mut active = matches.iter().filter(|(_, hosted)| {
            hosted.owner_subject.as_deref() == Some(owner) && hosted.is_active()
        });
        if active
            .clone()
            .filter(|(id, _)| Some(id.as_str()) != replace_match_id)
            .count()
            >= max
        {
            let mut summaries: Vec<_> = active
                .by_ref()
                .map(|(id, hosted)| {
                    let metadata = hosted.metadata();
                    CapacityMatch {
                        match_id: id.clone(),
                        score: hosted.state.score.clone(),
                        human_player: metadata.human_player,
                        bot_kind: metadata.bot_kind,
                        idle_seconds: now
                            .saturating_duration_since(hosted.last_activity_at)
                            .as_secs(),
                    }
                })
                .collect();
            summaries.sort_by_key(|summary| (summary.idle_seconds, summary.match_id.clone()));
            return Err(ServiceError::SessionLimitReached { matches: summaries });
        }
    }
    Ok(())
}

fn creation_retry_seconds(
    history: &HashMap<String, Vec<Instant>>,
    owner: &str,
    policy: &SessionPolicy,
    now: Instant,
) -> Option<u64> {
    let (window, max) = policy.creation_rate_limit()?;
    let timestamps = history.get(owner)?;
    if timestamps.len() < max {
        return None;
    }
    let oldest = timestamps.iter().min()?;
    let remaining = window.saturating_sub(now.saturating_duration_since(*oldest));
    Some(remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0))
}

pub(crate) fn purge_expired_matches_locked(
    matches: &mut HashMap<String, HostedMatch>,
    session_policy: &SessionPolicy,
    now: Instant,
) {
    let mut remove_ids = Vec::new();

    for (match_id, hosted_match) in matches.iter_mut() {
        if hosted_match.is_expired(now, session_policy) {
            hosted_match.expire(now);
        }

        if hosted_match.should_drop_expired_tombstone(now, session_policy) {
            remove_ids.push(match_id.clone());
        }
    }

    for match_id in remove_ids {
        matches.remove(&match_id);
    }
}

pub(crate) fn purge_recent_match_creations_locked(
    recent_match_creations: &mut HashMap<String, Vec<Instant>>,
    session_policy: &SessionPolicy,
    now: Instant,
) {
    let Some((window, _)) = session_policy.creation_rate_limit() else {
        recent_match_creations.clear();
        return;
    };
    recent_match_creations.retain(|_, timestamps| {
        timestamps.retain(|timestamp| now.saturating_duration_since(*timestamp) < window);
        !timestamps.is_empty()
    });
}
