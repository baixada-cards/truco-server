//! Isolated process so the empty solver fixture cannot affect other route tests.
//! It exercises the real policy host and its fallback, not policy quality.
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
    Router,
};
use serde_json::{json, Value};
use tower::ServiceExt;
use truco_server::{app, AppState};

async fn request(
    app: &Router,
    path: &str,
    owner: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .uri(path)
        .header("x-truco-anonymous-subject", owner)
        .header("x-truco-session-snapshot", "true");
    let body = if let Some(data) = body {
        req = req
            .method("POST")
            .header("content-type", "application/json");
        Body::from(data.to_string())
    } else {
        Body::empty()
    };
    let res = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    (
        res.status(),
        serde_json::from_slice(&to_bytes(res.into_body(), usize::MAX).await.unwrap()).unwrap(),
    )
}

#[tokio::test]
async fn solution_checkpoint_recovers_after_idle_or_eviction_without_rewinding_live_play() {
    std::env::set_var(
        "SOLVER_POLICY_DIR",
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/empty-policy"),
    );
    std::env::set_var("TRUCO_SESSION_IDLE_TTL_SECONDS", "1");
    std::env::set_var("TRUCO_SESSION_MAX_ACTIVE_PER_SUBJECT", "1");
    let live = app(AppState::default());
    let start = json!({"starting_dealer":1,"score":{"0":10,"1":10},"human_player":0,
        "bot_kind":"solver","seed":42,"owner_subject":"player","start_hand":true});
    let (status, created) = request(&live, "/bot-matches", "player", Some(start.clone())).await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let base = format!("/matches/{}", created["match_id"].as_str().unwrap());
    let resume = format!("{base}/resume");
    let (_, initial) = request(&live, &format!("{base}/session"), "player", None).await;
    let play = initial["legal_actions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["type"] == "play_face_up")
        .unwrap()
        .clone();
    let (status, moved) = request(&live, &format!("{base}/actions"), "player", Some(play)).await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    assert!(moved["checkpoint"].is_string());
    let token = Some(json!({"checkpoint": moved["checkpoint"]}));
    let older = Some(json!({"checkpoint": initial["checkpoint"]}));
    let (_, current) = request(&live, &resume, "player", older.clone()).await;
    assert_eq!(current["state"], moved["state"]);
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    assert_eq!(
        request(&live, &resume, "player", Some(json!({}))).await.0,
        StatusCode::GONE
    );
    assert_eq!(
        request(&live, &resume, "player", older).await.0,
        StatusCode::CONFLICT
    );
    let fresh = app(AppState::default());
    assert_eq!(
        request(&fresh, &resume, "other", token.clone()).await.0,
        StatusCode::GONE
    );
    assert_eq!(
        request(&fresh, "/matches/other/resume", "player", token.clone())
            .await
            .0,
        StatusCode::GONE
    );
    assert_eq!(
        request(
            &fresh,
            &resume,
            "player",
            Some(json!({"checkpoint":"broken"}))
        )
        .await
        .0,
        StatusCode::GONE
    );
    for service in [&live, &fresh] {
        let (status, restored) = request(service, &resume, "player", token.clone()).await;
        assert_eq!(status, StatusCode::OK, "{restored}");
        for field in [
            "state",
            "public_view",
            "player_view",
            "legal_actions",
            "metadata",
        ] {
            assert_eq!(restored[field], moved[field], "{field}");
        }
    }
    let mut next = start;
    next["replace_match_id"] = created["match_id"].clone();
    assert_eq!(
        request(&fresh, "/bot-matches", "player", Some(next))
            .await
            .0,
        StatusCode::OK
    );
    assert_ne!(
        request(&fresh, &resume, "player", token).await.0,
        StatusCode::OK
    );
}
