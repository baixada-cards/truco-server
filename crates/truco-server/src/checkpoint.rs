//! Authenticated saves for owned Solution games only. The browser carries
//! opaque bytes. The service never accepts a client-provided game state.
use std::sync::OnceLock;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM, NONCE_LEN};
use serde::{Deserialize, Serialize};
use truco_engine::{Action, Card, MatchState, Player};
use truco_policy_bot::{seed::VillainSampling, ObservedAction};

use crate::{
    bot_host::HostedMatchMode,
    session::{begin_start, commit_start, resume_hosted_match, StartAttempt},
    AppState, HostedBotKind, HostedMatch, MatchMetadataResponse, ServiceError,
};

#[derive(Serialize, Deserialize)]
struct Save {
    state: MatchState,
    metadata: MatchMetadataResponse,
    sampling: Option<VillainSampling>,
    log: Vec<(Player, Action, Option<Card>)>,
}

pub(crate) fn initialize() -> &'static LessSafeKey {
    static KEY: OnceLock<LessSafeKey> = OnceLock::new();
    KEY.get_or_init(|| {
        let bytes: [u8; 32] = match std::env::var("TRUCO_CHECKPOINT_KEY") {
            Ok(value) => URL_SAFE_NO_PAD
                .decode(value)
                .ok()
                .and_then(|v| v.try_into().ok())
                .expect("TRUCO_CHECKPOINT_KEY must encode 32 random bytes as unpadded base64url"),
            Err(std::env::VarError::NotPresent) => rand::random(),
            Err(_) => panic!("invalid TRUCO_CHECKPOINT_KEY"),
        };
        LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &bytes).unwrap())
    })
}

fn context(id: &str, owner: &str) -> Aad<Vec<u8>> {
    Aad::from(serde_json::to_vec(&("solution-v1", id, owner)).unwrap())
}

pub(crate) fn seal(id: &str, hosted: &HostedMatch) -> Result<Option<String>, ServiceError> {
    let Some(owner) = hosted.owner_subject.as_deref() else {
        return Ok(None);
    };
    let metadata = hosted.metadata();
    if !hosted.is_active() || metadata.bot_kind != Some(HostedBotKind::Solver) {
        return Ok(None);
    }
    let save = Save {
        state: hosted.state.clone(),
        metadata,
        sampling: hosted.villain_sampling,
        log: hosted
            .hand_action_log
            .iter()
            .map(|a| (a.player, a.action.clone(), a.card.clone()))
            .collect(),
    };
    let mut bytes = serde_json::to_vec(&save).map_err(|_| ServiceError::InvalidStartRequest)?;
    let nonce: [u8; NONCE_LEN] = rand::random();
    initialize()
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            context(id, owner),
            &mut bytes,
        )
        .map_err(|_| ServiceError::InvalidStartRequest)?;
    Ok(Some(
        URL_SAFE_NO_PAD.encode([nonce.as_slice(), &bytes].concat()),
    ))
}

fn open(id: &str, owner: &str, token: &str) -> Option<Save> {
    if token.len() > 65536 {
        return None;
    }
    let mut bytes = URL_SAFE_NO_PAD.decode(token).ok()?;
    let (nonce, ciphertext) = bytes.split_at_mut_checked(NONCE_LEN)?;
    let plaintext = initialize()
        .open_in_place(
            Nonce::try_assume_unique_for_key(nonce).ok()?,
            context(id, owner),
            ciphertext,
        )
        .ok()?;
    serde_json::from_slice(plaintext).ok()
}

pub(crate) async fn restore(
    state: &AppState,
    id: &str,
    owner: &str,
    token: &str,
) -> Result<HostedMatch, ServiceError> {
    let save = open(id, owner, token).ok_or(ServiceError::MatchExpired)?;
    let StartAttempt::Proceed(permit) = begin_start(state, Some(owner), None, None).await? else {
        unreachable!("no request id")
    };
    // Another resume may have completed while we waited for the owner lock.
    if let Ok(current) = resume_hosted_match(state, id, Some(owner)).await {
        return Ok(current);
    }
    let meta = save.metadata;
    let mut hosted = HostedMatch::human_vs_bot(
        save.state,
        meta.human_player,
        meta.bot_player.ok_or(ServiceError::MatchExpired)?,
        HostedBotKind::Solver,
        meta.bot_profile.unwrap_or_default(),
        meta.bot_model,
        Some(rand::random()),
        Some(owner.to_owned()),
        None,
    )
    .await?;
    hosted.villain_sampling = save.sampling;
    hosted.hand_action_log = save
        .log
        .into_iter()
        .map(|(player, action, card)| ObservedAction {
            player,
            action,
            card,
        })
        .collect();
    if let HostedMatchMode::HumanVsBot(bot) = &mut hosted.mode {
        bot.last_decision = meta.last_bot_decision;
    }
    commit_start(state, id, hosted.clone(), permit).await?;
    Ok(hosted)
}
