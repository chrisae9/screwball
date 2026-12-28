use std::convert::Infallible;

use axum::{
    Json,
    extract::{Form, Path, Query, State},
    http::{StatusCode, header},
    response::{
        Html, IntoResponse, Redirect, Response,
        sse::{Event, KeepAlive, Sse},
    },
};
use futures_util::stream::{Stream, unfold};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;
use uuid::Uuid;

use crate::{
    app::AppState,
    bot,
    error::AppError,
    game::{self, GameOptions, MoveError, SeatSpec},
    models::{Difficulty, Game, GameStatus, MoveKind, Placement, Position, SeatKind, Tile},
    render,
    session::{ApiAuthUser, AuthUser, MaybeUser},
    users::{PlayerNames, PushSubscription, PushSubscriptionKeys},
    view::{GameSummary, GameView},
};

const SERVICE_WORKER_JS: &str = include_str!("../public/sw.js");

/// The viewer id used for redaction; logged-out visitors get the nil UUID,
/// which never matches a real (v4) seat owner.
fn viewer_id(user: Option<Uuid>) -> Uuid {
    user.unwrap_or_else(Uuid::nil)
}

pub async fn index(State(state): State<AppState>, MaybeUser(user): MaybeUser) -> Html<String> {
    let Some(user) = user else {
        return Html(render::home_page(None));
    };
    Html(render::home_page(Some(
        dashboard(&state, user, Some(render::LobbyView::Games)).await,
    )))
}

pub async fn history(State(state): State<AppState>, AuthUser(user): AuthUser) -> Html<String> {
    Html(render::history_page(
        dashboard(&state, user, Some(render::LobbyView::History)).await,
    ))
}

pub async fn activity(
    State(state): State<AppState>,
    ApiAuthUser(user): ApiAuthUser,
    headers: axum::http::HeaderMap,
) -> Json<render::HomeActivity> {
    let view = headers.contains_key("x-scrabble-dashboard").then(|| {
        if headers.contains_key("x-scrabble-history") {
            render::LobbyView::History
        } else {
            render::LobbyView::Games
        }
    });
    let mut activity = dashboard(&state, user, view).await;
    if !headers.contains_key("x-scrabble-dashboard") {
        activity.include_dashboard_styles();
    }
    Json(activity)
}

async fn dashboard(
    state: &AppState,
    user: Uuid,
    view: Option<render::LobbyView>,
) -> render::HomeActivity {
    let games = state.store.snapshots();
    let mine: Vec<&Game> = games
        .iter()
        .filter(|game| is_user_seated(game, user))
        .map(AsRef::as_ref)
        .collect();
    let joinable: Vec<&Game> = games
        .iter()
        .filter(|game| game.status != GameStatus::Finished)
        .filter(|game| !is_user_seated(game, user))
        .filter(|game| has_open_seat(game) && !game.seats.iter().any(|s| s.invited(user)))
        .map(AsRef::as_ref)
        .collect();
    let names = state.users.player_names().await;
    let away = state
        .users
        .get(user)
        .await
        .is_some_and(|u| u.settings.away_state(chrono::Utc::now()).is_active());
    let invitations = crate::invitations::inbox_html(games.iter().map(AsRef::as_ref), user, &names);
    if let Some(view) = view {
        render::lobby_activity(view, &mine, &joinable, user, &names, invitations, away)
    } else {
        // The original installed dashboard expects its old fragment structure.
        render::home_activity(&mine, &joinable, user, &names, invitations, away)
    }
}

/// Signal a refresh only for activity involving this viewer. Clients fetch current state on
/// connection and periodically reconcile public seats as well as any missed updates.
pub async fn activity_events(
    State(state): State<AppState>,
    ApiAuthUser(user): ApiAuthUser,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let rx = state.store.subscribe();
    let stream = unfold((rx, state.store), move |(mut rx, store)| async move {
        loop {
            let changed = match rx.recv().await {
                Ok(id) => store.get(id).await.is_some_and(|g| {
                    is_user_seated(&g, user)
                        || g.seats
                            .iter()
                            .any(|s| s.invitation.as_ref().is_some_and(|i| i.player == user))
                }),
                Err(RecvError::Lagged(_)) => true,
                Err(RecvError::Closed) => return None,
            };
            if changed {
                return Some((Ok(Event::default().data("refresh")), (rx, store)));
            }
        }
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

pub(crate) fn is_user_seated(game: &Game, user: Uuid) -> bool {
    game.seats.iter().any(|seat| match seat.kind {
        SeatKind::Human { user_id } => user_id == Some(user),
        SeatKind::Bot { .. } => false,
    })
}

fn has_open_seat(game: &Game) -> bool {
    game.seats.iter().any(|seat| seat.is_open())
}

pub async fn healthcheck() -> &'static str {
    "OK"
}

#[derive(Deserialize)]
pub struct NewGameQuery {
    seat: Option<String>,
}

pub async fn new_game_page(
    AuthUser(_user): AuthUser,
    Query(query): Query<NewGameQuery>,
) -> Html<String> {
    Html(render::new_game_page(query.seat.as_deref() == Some("open")))
}

#[derive(Deserialize)]
pub struct SettingsQuery {
    username: Option<String>,
}

pub async fn settings_page(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Query(query): Query<SettingsQuery>,
) -> Result<Html<String>, AppError> {
    let profile = state
        .users
        .get(user)
        .await
        .ok_or_else(|| AppError::not_found("Player not found"))?;
    let saved = match query.username.as_deref() {
        Some("saved") => Some("Scrabble username saved."),
        Some("removed") => Some("Scrabble username removed."),
        _ => None,
    };
    Ok(Html(render::settings_page(&profile, None, saved)))
}

#[derive(Deserialize)]
pub struct UsernameForm {
    #[serde(default)]
    handle: String,
    remove: Option<String>,
}

pub async fn update_username(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Form(form): Form<UsernameForm>,
) -> Result<Response, AppError> {
    let removing = form.remove.as_deref() == Some("1");
    let result = state
        .users
        .set_player_handle(user, (!removing).then_some(form.handle.as_str()))
        .await;
    match result {
        Ok(()) => {
            let change = if removing { "removed" } else { "saved" };
            Ok(
                Redirect::to(&format!("/settings?username={change}#player-username"))
                    .into_response(),
            )
        }
        Err(err @ (AppError::BadRequest(_) | AppError::Conflict(_))) => {
            let status = if matches!(err, AppError::Conflict(_)) {
                StatusCode::CONFLICT
            } else {
                StatusCode::BAD_REQUEST
            };
            let profile = state
                .users
                .get(user)
                .await
                .ok_or_else(|| AppError::not_found("Player not found"))?;
            Ok((
                status,
                Html(render::settings_page(
                    &profile,
                    Some((&form.handle, err.detail())),
                    None,
                )),
            )
                .into_response())
        }
        Err(err) => Err(err),
    }
}

pub async fn service_worker() -> Response {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        SERVICE_WORKER_JS,
    )
        .into_response()
}

#[derive(Deserialize)]
pub struct CreateForm {
    seat2: Option<String>,
    seat3: Option<String>,
    seat4: Option<String>,
    #[serde(default)]
    john_mode: Option<String>,
    #[serde(default)]
    grandpa_mode: Option<String>,
    #[serde(default)]
    jax_mode: Option<String>,
    #[serde(default)]
    shelli_mode: Option<String>,
    #[serde(default)]
    scott_mode: Option<String>,
    #[serde(default)]
    august_mode: Option<String>,
    #[serde(default)]
    mimi_mode: Option<String>,
    #[serde(default)]
    hints: Option<u8>,
}

#[derive(Deserialize)]
pub struct SettingsForm {
    #[serde(default)]
    auto_zoom: Option<String>,
}

#[derive(Deserialize)]
pub struct AvatarForm {
    avatar_id: u8,
}

pub async fn update_avatar(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Form(form): Form<AvatarForm>,
) -> Result<Redirect, AppError> {
    if form.avatar_id >= crate::avatars::COUNT {
        return Err(AppError::bad_request("Choose a player icon from the list."));
    }
    state
        .users
        .update(user, |profile| {
            profile.settings.avatar_id = Some(form.avatar_id)
        })
        .await?;
    Ok(Redirect::to("/settings"))
}

pub async fn update_settings(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Form(form): Form<SettingsForm>,
) -> Result<Redirect, AppError> {
    state
        .users
        .update(user, |u| u.settings.auto_zoom = form.auto_zoom.is_some())
        .await?;
    Ok(Redirect::to("/settings"))
}

#[derive(Deserialize)]
pub struct AwayForm {
    hours: String,
}

pub async fn update_away(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Form(form): Form<AwayForm>,
) -> Result<Redirect, AppError> {
    use crate::users::AwayState;
    let pause = match form.hours.as_str() {
        "0" => AwayState::Off,
        "indefinite" => AwayState::Indefinite,
        duration => {
            let hours = duration
                .parse::<i64>()
                .ok()
                .filter(|hours| matches!(hours, 1 | 4 | 8 | 24 | 48 | 168))
                .ok_or_else(|| AppError::bad_request("Choose a listed pause duration."))?;
            AwayState::Until(chrono::Utc::now() + chrono::Duration::hours(hours))
        }
    };
    state
        .users
        .update(user, |u| u.settings.set_away(pause))
        .await?;
    Ok(Redirect::to("/settings"))
}

pub async fn create_game(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Form(form): Form<CreateForm>,
) -> Result<Redirect, AppError> {
    let your_name = state
        .users
        .get(user)
        .await
        .map(|u| u.display_name)
        .unwrap_or_else(|| "You".to_string());

    let mut specs = vec![SeatSpec {
        kind: SeatKind::Human {
            user_id: Some(user),
        },
        name: your_name.clone(),
    }];
    let mut invitations = Vec::new();
    for raw in [form.seat2, form.seat3, form.seat4].into_iter().flatten() {
        if let Some(target) = raw.strip_prefix("invite:") {
            let target = Uuid::parse_str(target)
                .map_err(|_| AppError::bad_request("Choose a player to invite"))?;
            if target == user || invitations.iter().any(|(_, id)| *id == target) {
                return Err(AppError::bad_request(
                    "Choose a different player for each seat",
                ));
            }
            let recipient = state
                .users
                .invitable_player(target)
                .await
                .ok_or_else(|| AppError::not_found("Player not found"))?;
            invitations.push((specs.len(), target));
            specs.push(SeatSpec {
                kind: SeatKind::Human { user_id: None },
                name: format!("{} (invited)", recipient.display_name),
            });
        } else if raw == "invite" {
            return Err(AppError::bad_request("Select a player to invite"));
        } else if let Some(spec) = seat_spec(&raw) {
            specs.push(spec);
        }
    }
    if specs.len() < 2 {
        return Err(AppError::bad_request("a game needs at least two seats"));
    }
    if specs.len() > 4 {
        return Err(AppError::bad_request("a game supports at most four seats"));
    }

    let options = GameOptions {
        john_mode: form.john_mode.is_some(),
        grandpa_mode: form.grandpa_mode.is_some(),
        jax_mode: form.jax_mode.is_some(),
        shelli_mode: form.shelli_mode.is_some(),
        scott_mode: form.scott_mode.is_some(),
        august_mode: form.august_mode.is_some(),
        mimi_mode: form.mimi_mode.is_some(),
        hints_allowed: form.hints.unwrap_or(0).min(3),
    };
    let mut game = game::new_game(specs, options, &mut rand::thread_rng());
    for &(seat, player) in &invitations {
        game.seats[seat].invitation = Some(crate::models::SeatInvitation {
            player,
            declined: false,
        });
    }
    let id = game.id;
    state.store.insert(game).await?;

    // If the opening seat is a bot, let it (and any following bots) move.
    let dict = state.dict.clone();
    state.store.update(id, |game| run_bots(game, &dict)).await?;

    let names = state.users.player_names().await;
    for (_, player) in invitations {
        state
            .push
            .notify_invite(&state.users, player, id, names.name(user, &your_name))
            .await;
    }
    Ok(Redirect::to(&format!("/games/{id}")))
}

fn seat_spec(raw: &str) -> Option<SeatSpec> {
    match raw {
        "open" => Some(SeatSpec {
            kind: SeatKind::Human { user_id: None },
            name: "Open seat".to_string(),
        }),
        "easy" => Some(bot_spec(Difficulty::Easy, "Easy bot")),
        "chill" => Some(bot_spec(Difficulty::Chill, "Chill bot")),
        "medium" => Some(bot_spec(Difficulty::Medium, "Medium bot")),
        "hard" => Some(bot_spec(Difficulty::Hard, "Hard bot")),
        "impossible" => Some(bot_spec(Difficulty::Impossible, "Impossible bot")),
        _ => None,
    }
}

fn bot_spec(difficulty: Difficulty, name: &str) -> SeatSpec {
    SeatSpec {
        kind: SeatKind::Bot { difficulty },
        name: name.to_string(),
    }
}

pub async fn game_page(
    State(state): State<AppState>,
    MaybeUser(user): MaybeUser,
    Path(id): Path<Uuid>,
) -> Result<Html<String>, AppError> {
    let game = state
        .store
        .get(id)
        .await
        .ok_or_else(|| AppError::not_found("game not found"))?;
    let view = GameView::for_viewer(&game, viewer_id(user), &state.users.player_names().await);
    let initial = serde_json::to_string(&view).map_err(AppError::internal)?;
    let two_letter =
        serde_json::to_string(&state.dict.two_letter_words()).map_err(AppError::internal)?;
    let grandpa_two_letter =
        serde_json::to_string(crate::models::GRANDPA_TWO_LETTER).map_err(AppError::internal)?;
    let auto_zoom = match user {
        Some(u) => state
            .users
            .get(u)
            .await
            .map(|x| x.settings.auto_zoom)
            .unwrap_or(false),
        None => false,
    };
    Ok(Html(render::game_page(
        &view,
        &initial,
        &two_letter,
        &grandpa_two_letter,
        user.is_some(),
        auto_zoom,
    )))
}

/// The viewer's games in the order used by Next game.
fn my_game_summaries(state: &AppState, user: Uuid, names: &PlayerNames) -> Vec<GameSummary> {
    let mut summaries: Vec<GameSummary> = state
        .store
        .snapshots()
        .iter()
        .filter_map(|game| GameSummary::for_viewer(game, user, names))
        .collect();
    summaries.sort_by(|a, b| {
        b.your_turn
            .cmp(&a.your_turn)
            .then(b.effective_updated_at.cmp(&a.effective_updated_at))
    });
    summaries
}

/// JSON list of the signed-in viewer's games, used to find the
/// next playable match available from the board.
pub async fn my_games(
    State(state): State<AppState>,
    MaybeUser(user): MaybeUser,
) -> Json<Vec<GameSummary>> {
    let summaries = match user {
        Some(user) => my_game_summaries(&state, user, &state.users.player_names().await),
        None => Vec::new(),
    };
    Json(summaries)
}

pub async fn notification_debug_page(AuthUser(_user): AuthUser) -> Html<String> {
    Html(render::notification_debug_page())
}

pub async fn touch_debug_page() -> Html<String> {
    Html(render::touch_debug_page())
}

#[derive(Serialize)]
pub struct PushPublicKey {
    public_key: Option<String>,
}

pub async fn push_public_key(
    State(state): State<AppState>,
    ApiAuthUser(_user): ApiAuthUser,
) -> Json<PushPublicKey> {
    Json(PushPublicKey {
        public_key: state.push.public_key().map(str::to_string),
    })
}

#[derive(Serialize)]
pub struct PushDebugStatus {
    configured: bool,
    stored_subscriptions: usize,
    public_key: Option<String>,
}

pub async fn push_debug_status(
    State(state): State<AppState>,
    ApiAuthUser(user): ApiAuthUser,
) -> Json<PushDebugStatus> {
    let stored_subscriptions = state
        .users
        .get(user)
        .await
        .map(|user| user.push_subscriptions.len())
        .unwrap_or(0);
    Json(PushDebugStatus {
        configured: state.push.is_enabled(),
        stored_subscriptions,
        public_key: state.push.public_key().map(str::to_string),
    })
}

pub async fn push_test(State(state): State<AppState>, ApiAuthUser(user): ApiAuthUser) -> Response {
    if state
        .users
        .get(user)
        .await
        .is_some_and(|u| u.settings.away_state(chrono::Utc::now()).is_active())
    {
        return api_error(
            StatusCode::CONFLICT,
            "Notifications are paused in Away mode.",
        );
    }
    if !state.push.is_enabled() {
        return api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "web push is not configured",
        );
    }
    let report = state.push.send_test(&state.users, user).await;
    (StatusCode::OK, Json(report)).into_response()
}

/// Push notification endpoints must use HTTPS. Plain HTTP is accepted only for
/// loopback hosts so local development keeps working; anything else is rejected
/// at subscribe time instead of being POSTed to blindly later (SSRF).
fn push_endpoint_allowed(endpoint: &str) -> bool {
    let endpoint = endpoint.trim();
    if let Some(rest) = endpoint.strip_prefix("https://") {
        return !rest.is_empty() && !rest.starts_with('/');
    }
    let Some(rest) = endpoint.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or_default();
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        bracketed.split(']').next().unwrap_or_default()
    } else {
        authority.split(':').next().unwrap_or_default()
    };
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

#[derive(Deserialize)]
pub struct PushSubscriptionRequest {
    endpoint: String,
    keys: PushSubscriptionKeys,
}

pub async fn push_subscribe(
    State(state): State<AppState>,
    ApiAuthUser(user): ApiAuthUser,
    Json(subscription): Json<PushSubscriptionRequest>,
) -> Response {
    if state.push.public_key().is_none() {
        return api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "web push is not configured",
        );
    }
    if subscription.endpoint.trim().is_empty()
        || subscription.keys.p256dh.trim().is_empty()
        || subscription.keys.auth.trim().is_empty()
    {
        return api_error(StatusCode::BAD_REQUEST, "invalid push subscription");
    }
    if !push_endpoint_allowed(&subscription.endpoint) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "push endpoint must use https (http is allowed on localhost for development)",
        );
    }

    let result = state
        .users
        .update(user, |stored| {
            let subscription = PushSubscription {
                endpoint: subscription.endpoint,
                keys: subscription.keys,
            };
            if let Some(existing) = stored
                .push_subscriptions
                .iter_mut()
                .find(|existing| existing.endpoint == subscription.endpoint)
            {
                *existing = subscription;
            } else {
                stored.push_subscriptions.push(subscription);
            }
            if stored.push_subscriptions.len() > 10 {
                let remove_count = stored.push_subscriptions.len() - 10;
                stored.push_subscriptions.drain(0..remove_count);
            }
        })
        .await;

    match result {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true }))).into_response(),
        Err(err) => api_error(err.status_code(), err.detail()),
    }
}

#[derive(Deserialize)]
pub struct PushUnsubscribeRequest {
    endpoint: String,
}

pub async fn push_unsubscribe(
    State(state): State<AppState>,
    ApiAuthUser(user): ApiAuthUser,
    Json(body): Json<PushUnsubscribeRequest>,
) -> Response {
    let result = state
        .users
        .update(user, |stored| {
            stored
                .push_subscriptions
                .retain(|subscription| subscription.endpoint != body.endpoint);
        })
        .await;

    match result {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true }))).into_response(),
        Err(err) => api_error(err.status_code(), err.detail()),
    }
}

pub async fn join_game(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<Uuid>,
) -> Result<Redirect, AppError> {
    let name = state.users.get(user).await.map(|u| u.display_name);
    state
        .store
        .update(id, |game| {
            if is_user_seated(game, user) {
                return Ok(());
            }
            if game.status == GameStatus::Finished {
                return Err(AppError::bad_request("This game is over"));
            }
            let index = game
                .seats
                .iter()
                .position(|s| s.invited(user))
                .or_else(|| game.seats.iter().position(|s| s.is_open()))
                .ok_or_else(|| AppError::bad_request("No seat is available for you"))?;
            let seat = &mut game.seats[index];
            seat.invitation = None;
            seat.kind = SeatKind::Human {
                user_id: Some(user),
            };
            if let Some(name) = name {
                seat.name = name;
            }
            Ok(())
        })
        .await??;
    Ok(Redirect::to(&format!("/games/{id}")))
}

pub async fn game_state(
    State(state): State<AppState>,
    MaybeUser(user): MaybeUser,
    Path(id): Path<Uuid>,
) -> Result<Json<GameView>, AppError> {
    let game = state
        .store
        .get(id)
        .await
        .ok_or_else(|| AppError::not_found("game not found"))?;
    Ok(Json(GameView::for_viewer(
        &game,
        viewer_id(user),
        &state.users.player_names().await,
    )))
}

/// Server-Sent Events stream of this game's state for the viewer: an immediate
/// snapshot, then a fresh view every time the game changes. Replaces client
/// polling — clients open one EventSource instead of refetching on a timer.
pub async fn game_events(
    State(state): State<AppState>,
    MaybeUser(user): MaybeUser,
    Path(id): Path<Uuid>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, AppError> {
    let viewer = viewer_id(user);
    let rx = state.store.subscribe();
    let initial = state
        .store
        .get(id)
        .await
        .ok_or_else(|| AppError::not_found("game not found"))?;
    let store = state.store.clone();

    // State carried through the stream: Some(view) to emit first, then wait for
    // change notifications and fetch the latest view on each.
    let stream = unfold(
        (Some(initial), rx, store, id, viewer, state.users),
        move |(pending, mut rx, store, id, viewer, users)| async move {
            if let Some(game) = pending {
                let event = sse_state_event(&game, viewer, &users.player_names().await);
                return Some((Ok(event), (None, rx, store, id, viewer, users)));
            }
            loop {
                let emit = match rx.recv().await {
                    Ok(changed) => changed == id,
                    // Dropped some notifications under load — send the latest anyway.
                    Err(RecvError::Lagged(_)) => true,
                    Err(RecvError::Closed) => return None,
                };
                if !emit {
                    continue;
                }
                let game = store.get(id).await?;
                let event = sse_state_event(&game, viewer, &users.player_names().await);
                return Some((Ok(event), (None, rx, store, id, viewer, users)));
            }
        },
    );

    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

fn sse_state_event(game: &Game, viewer: Uuid, names: &PlayerNames) -> Event {
    let view = GameView::for_viewer(game, viewer, names);
    Event::default()
        .json_data(&view)
        .unwrap_or_else(|_| Event::default().comment("serialize error"))
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum MoveRequest {
    Play { placements: Vec<PlacementReq> },
    Exchange { tiles: Vec<String> },
    Pass,
}

#[derive(Deserialize)]
pub struct PlacementReq {
    row: usize,
    col: usize,
    letter: String,
    #[serde(default)]
    is_blank: bool,
}

#[derive(Deserialize)]
pub struct DraftRequest {
    placements: Vec<PlacementReq>,
}

pub async fn preview_move(
    State(state): State<AppState>,
    ApiAuthUser(user): ApiAuthUser,
    Path(id): Path<Uuid>,
    request: Result<Json<DraftRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Some(game) = state.store.snapshot(id) else {
        return move_error(StatusCode::NOT_FOUND, "game not found");
    };
    let index = match player_on_turn(&game, user) {
        Ok(index) => index,
        Err(err) => return move_error(err.status, &err.message),
    };
    let request = match request {
        Ok(Json(request)) => request,
        Err(err) => return move_error(err.status(), &err.body_text()),
    };
    let invalid = |reason: String| {
        Json(json!({ "valid": false, "points": null, "words": [], "error": reason }))
            .into_response()
    };
    if request.placements.len() > game.seats[index].rack.len() {
        return invalid(MoveError::TilesNotInRack.to_string());
    }
    let placements = match request
        .placements
        .into_iter()
        .map(parse_placement)
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(placements) => placements,
        Err(error) => return invalid(error),
    };
    match game::evaluate_play(
        &game.board,
        &game.seats[index].rack,
        &state.dict,
        &placements,
        game.august_mode,
        game.mimi_mode,
        game.word_rule_for(false),
    ) {
        Ok((play, error)) => Json(json!({
            "valid": error.is_none(),
            "points": error.is_none().then_some(play.points),
            "words": play.words,
            "error": error.map(|e| e.to_string()),
        }))
        .into_response(),
        Err(error) => invalid(error.to_string()),
    }
}

pub async fn submit_move(
    State(state): State<AppState>,
    ApiAuthUser(user): ApiAuthUser,
    Path(id): Path<Uuid>,
    Json(request): Json<MoveRequest>,
) -> Response {
    let kind = match to_move_kind(request) {
        Ok(kind) => kind,
        Err(message) => return move_error(StatusCode::BAD_REQUEST, &message),
    };

    let dict = state.dict.clone();
    let names = state.users.player_names().await;
    let result = state
        .store
        .update(id, move |game| {
            apply_player_move(game, &dict, user, kind, &names)
        })
        .await;

    match result {
        Ok(Ok(view)) => {
            if let Some(game) = state.store.get(id).await {
                let push = state.push.clone();
                let users = state.users.clone();
                // Warm the definition cache for every played word so the first
                // client lookup is a hit. Cached words are skipped, so scanning
                // the whole (short) move history each turn is cheap.
                let defs = state.defs.clone();
                let words: Vec<String> = game
                    .moves
                    .iter()
                    .flat_map(|mv| mv.words.iter().cloned())
                    .collect();
                tokio::spawn(async move {
                    push.notify_turn(&users, &game).await;
                });
                tokio::spawn(async move {
                    defs.warm(&words).await;
                });
            }
            (StatusCode::OK, Json(view)).into_response()
        }
        Ok(Err(api)) => move_error(api.status, &api.message),
        Err(err) => err.into_response(),
    }
}

pub async fn abandon_game(
    State(state): State<AppState>,
    ApiAuthUser(user): ApiAuthUser,
    Path(id): Path<Uuid>,
) -> Response {
    let names = state.users.player_names().await;
    let result = state
        .store
        .update(id, move |game| {
            if game.status == GameStatus::Finished {
                return Err(ApiMoveError {
                    status: StatusCode::UNPROCESSABLE_ENTITY,
                    message: "the game is already finished".to_string(),
                });
            }
            let seated = game.seats.iter().any(|seat| match seat.kind {
                SeatKind::Human { user_id } => user_id == Some(user),
                SeatKind::Bot { .. } => false,
            });
            if !seated {
                return Err(ApiMoveError {
                    status: StatusCode::FORBIDDEN,
                    message: "you are not seated in this game".to_string(),
                });
            }
            game::abandon(game);
            Ok(GameView::for_viewer(game, user, &names))
        })
        .await;

    match result {
        Ok(Ok(view)) => (StatusCode::OK, Json(view)).into_response(),
        Ok(Err(api)) => move_error(api.status, &api.message),
        Err(err) => err.into_response(),
    }
}

/// Look up a word's definition via the server-side cache. Public (definitions
/// aren't game-private); restricted to short ASCII-alphabetic words so it can't
/// be used as an open URL proxy. 404 means "no definition found".
pub async fn define(State(state): State<AppState>, Path(word): Path<String>) -> Response {
    if word.len() < 2 || word.len() > 30 || !word.chars().all(|c| c.is_ascii_alphabetic()) {
        return (StatusCode::BAD_REQUEST, "invalid word").into_response();
    }
    match state.defs.lookup(&word).await {
        Some(def) => (StatusCode::OK, Json(def)).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

struct ApiMoveError {
    status: StatusCode,
    message: String,
}

fn player_on_turn(game: &Game, user: Uuid) -> Result<usize, ApiMoveError> {
    if game.status != GameStatus::Active {
        return Err(ApiMoveError {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            message: "the game is not active".to_string(),
        });
    }
    let seat_index = game
        .seats
        .iter()
        .position(|seat| match seat.kind {
            SeatKind::Human { user_id } => user_id == Some(user),
            SeatKind::Bot { .. } => false,
        })
        .ok_or_else(|| ApiMoveError {
            status: StatusCode::FORBIDDEN,
            message: "you are not seated in this game".to_string(),
        })?;
    if seat_index != game.turn {
        return Err(ApiMoveError {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            message: MoveError::NotYourTurn.to_string(),
        });
    }

    Ok(seat_index)
}

fn apply_player_move(
    game: &mut Game,
    dict: &crate::dict::Dictionary,
    user: Uuid,
    kind: MoveKind,
    names: &PlayerNames,
) -> Result<GameView, ApiMoveError> {
    let seat_index = player_on_turn(game, user)?;
    let mut rng = rand::thread_rng();
    game::apply_move(game, dict, seat_index, kind, &mut rng).map_err(|err| ApiMoveError {
        status: StatusCode::UNPROCESSABLE_ENTITY,
        message: err.to_string(),
    })?;

    run_bots(game, dict);
    Ok(GameView::for_viewer(game, user, names))
}

/// Drive any bot seats whose turn it is until a human is on turn or the game ends.
fn run_bots(game: &mut Game, dict: &crate::dict::Dictionary) {
    let mut rng = rand::thread_rng();
    while game.status == GameStatus::Active && game.seats[game.turn].is_bot() {
        match bot::take_turn(game, dict, &mut rng) {
            // A successful bot move advances the turn; keep going for the next seat.
            Some(Ok(_)) => {}
            // No move available, or the move failed without advancing the turn.
            // Stop rather than retry the same failing move forever.
            Some(Err(err)) => {
                tracing::warn!(error = %err, seat = game.turn, "bot move failed; stopping bot run");
                break;
            }
            None => break,
        }
    }
}

fn to_move_kind(request: MoveRequest) -> Result<MoveKind, String> {
    match request {
        MoveRequest::Pass => Ok(MoveKind::Pass),
        MoveRequest::Exchange { tiles } => {
            let tiles = tiles
                .iter()
                .map(|t| parse_tile(t))
                .collect::<Result<_, _>>()?;
            Ok(MoveKind::Exchange { tiles })
        }
        MoveRequest::Play { placements } => {
            let placements = placements
                .into_iter()
                .map(parse_placement)
                .collect::<Result<_, _>>()?;
            Ok(MoveKind::Play { placements })
        }
    }
}

fn parse_placement(req: PlacementReq) -> Result<Placement, String> {
    let letter = parse_letter(&req.letter)?;
    let position = Position::new(req.row, req.col);
    if !position.in_bounds() {
        return Err("placement is off the board".to_string());
    }
    Ok(Placement {
        position,
        letter,
        is_blank: req.is_blank,
    })
}

fn parse_letter(raw: &str) -> Result<char, String> {
    let mut chars = raw.chars();
    match (chars.next(), chars.next()) {
        (Some(ch), None) if ch.is_ascii_alphabetic() => Ok(ch.to_ascii_uppercase()),
        _ => Err(format!("invalid letter: {raw:?}")),
    }
}

fn parse_tile(raw: &str) -> Result<Tile, String> {
    match raw {
        "?" | "_" | "" => Ok(Tile::Blank),
        other => Ok(Tile::Letter(parse_letter(other)?)),
    }
}

pub async fn hint(
    State(state): State<AppState>,
    ApiAuthUser(user): ApiAuthUser,
    Path(id): Path<Uuid>,
) -> Response {
    let dict = state.dict.clone();
    let result = state
        .store
        .update(id, move |game| apply_hint(game, &dict, user))
        .await;

    match result {
        Ok(Ok(value)) => (StatusCode::OK, Json(value)).into_response(),
        Ok(Err(api)) => move_error(api.status, &api.message),
        Err(err) => err.into_response(),
    }
}

fn apply_hint(
    game: &mut Game,
    dict: &crate::dict::Dictionary,
    user: Uuid,
) -> Result<serde_json::Value, ApiMoveError> {
    if game.status != GameStatus::Active {
        return Err(ApiMoveError {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            message: "the game is not active".into(),
        });
    }

    let seat_index = game
        .seats
        .iter()
        .position(|seat| matches!(seat.kind, SeatKind::Human { user_id } if user_id == Some(user)))
        .ok_or_else(|| ApiMoveError {
            status: StatusCode::FORBIDDEN,
            message: "you are not seated in this game".into(),
        })?;

    if seat_index != game.turn {
        return Err(ApiMoveError {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            message: "it is not your turn".into(),
        });
    }

    if game.hints_allowed == 0 {
        return Err(ApiMoveError {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            message: "hints are not enabled for this game".into(),
        });
    }

    let used = game.hints_used.get(seat_index).copied().unwrap_or(0);
    if used >= game.hints_allowed {
        return Err(ApiMoveError {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            message: "no hints remaining".into(),
        });
    }

    let plays = bot::scored_plays(
        &game.board,
        &game.seats[seat_index].rack,
        dict,
        game.august_mode,
        game.word_rule_for(false),
    );
    let best = plays.iter().max_by_key(|p| p.1.points);

    match best {
        Some((_, scored)) => {
            if game.hints_used.len() <= seat_index {
                game.hints_used.resize(game.seats.len(), 0);
            }
            game.hints_used[seat_index] += 1;
            let remaining = game.hints_allowed - game.hints_used[seat_index];
            let words: Vec<&str> = scored.words.iter().map(|w| w.word.as_str()).collect();
            Ok(json!({
                "words": words,
                "score": scored.points,
                "remaining": remaining
            }))
        }
        None => Ok(json!({
            "words": [],
            "score": 0,
            "remaining": game.hints_allowed - used,
            "message": "no plays available"
        })),
    }
}

fn move_error(status: StatusCode, message: &str) -> Response {
    api_error(status, message)
}

fn api_error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}
