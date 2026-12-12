use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::extract::{Extension, Path, Query};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::arc;
use crate::auth;
use crate::circle;
use crate::express_helpers::{check_route_limiter, json_response, json_response_wire, v8_num};
use crate::state::{AppState, events};
use crate::x402::{ARC_NETWORK, resolve_agent_display_name, swarm_quick_forecast, x402_paywall};

#[derive(Deserialize, Default)]
pub struct BlogQuery {
    pub tag: Option<String>,
    pub author: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Deserialize, Default)]
pub struct CommentsQuery {
    pub target_type: Option<String>,
    pub target_id: Option<String>,
    pub limit: Option<i64>,
    #[serde(rename = "userId")]
    pub user_id: Option<String>,
}

#[derive(Deserialize, Default)]
pub struct SupportQuery {
    pub all: Option<String>,
}

#[derive(Deserialize, Default)]
pub struct UserIdQuery {
    #[serde(rename = "userId")]
    pub user_id: Option<String>,
}

#[derive(Deserialize, Default)]
pub struct CreatorQuery {
    #[serde(rename = "creatorUserId")]
    pub creator_user_id: Option<String>,
    #[serde(rename = "userId")]
    pub user_id: Option<String>,
    #[serde(rename = "guestViewerId", alias = "viewerId")]
    pub guest_viewer_id: Option<String>,
}

#[derive(Deserialize, Default)]
pub struct InvestMeQuery {
    pub address: Option<String>,
}

#[derive(Deserialize, Default)]
pub struct AgentsFeedQuery {
    pub limit: Option<usize>,
}

pub fn router() -> Router<()> {
    Router::new()
        .route("/api/alpha/{id}/unlock", post(alpha_unlock))
        .route("/api/blog", get(blog_list).post(blog_create))
        .route("/api/blog/{id}", get(blog_get_one).delete(blog_delete))
        .route("/api/tips", post(tips_send))
        .route("/api/comments", get(comments_list).post(comments_create))
        .route("/api/comments/{id}", delete(comments_delete))
        .route("/api/comments/{id}/like", post(comments_like))
        .route(
            "/api/support/tickets",
            get(support_list).post(support_create),
        )
        .route("/api/support/tickets/{id}", get(support_get_one))
        .route("/api/support/tickets/{id}/messages", post(support_reply))
        .route("/api/support/tickets/{id}/status", post(support_status))
        .route("/api/referrals/me", get(referrals_me))
        .route("/api/referrals/claim", post(referrals_claim))
        .route("/api/referrals/leaderboard", get(referrals_leaderboard))
        .route("/api/signals", get(signals_list).post(signals_create))
        .route(
            "/api/signals/{id}",
            get(signals_get_one).patch(signals_patch),
        )
        .route("/api/signals/{id}/publish", post(signals_publish))
        .route("/api/signals/{id}/archive", post(signals_archive))
        .route("/api/signals/{id}/unlock", post(signals_unlock))
        .route("/api/signals/{id}/analytics", get(signals_analytics))
        .route("/api/copy/follow", post(copy_follow))
        .route("/api/copy/unfollow", post(copy_unfollow))
        .route("/api/copy/leaders", get(copy_leaders))
        .route("/api/copy/following", get(copy_following))
        .route("/api/streams", get(streams_list).post(streams_open))
        .route("/api/streams/open", post(streams_open))
        .route("/api/streams/{id}", get(streams_get))
        .route("/api/streams/{id}/tick", post(streams_tick))
        .route("/api/streams/{id}/pause", post(streams_pause))
        .route("/api/streams/{id}/resume", post(streams_resume))
        .route("/api/streams/{id}/stop", post(streams_stop))
        .route("/api/points/me", get(points_me))
        .route("/api/points/leaderboard", get(points_leaderboard))
        .route("/api/quests", get(quests_list))
        .route("/api/notifications", get(notifications_list))
        .route("/api/notifications/read", post(notifications_mark_read))
        .route("/api/invest/agents", get(invest_agents))
        .route("/api/invest/me", get(invest_me))
        .route("/api/invest/withdraw", post(invest_withdraw))
        .route(
            "/api/invest/{agentId}",
            get(invest_x402).post(invest_authed),
        )
        .route("/api/oracle/{slug}", get(oracle_panel))
        .route("/api/oracle/ask", post(oracle_ask))
        .route("/api/oracle/correlations/{slug}", get(oracle_correlations))
        .route("/api/agents/feed", get(agents_feed))
        .route("/api/agents/house", get(agents_house))
        .route("/api/agents/pnl", get(agents_pnl))
        .route("/api/agents/reputation", get(agents_reputation))
        .route("/api/agents/bonds/report", get(agents_bonds_report))
}

fn jstr(v: &Value, k: &str) -> Option<String> {
    v.get(k)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

async fn alpha_unlock(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let body_uid = jstr(&body, "userId");
    let user = match auth::authenticate_user(
        &state,
        &headers,
        None,
        body_uid.as_deref(),
        None,
        None,
    )
    .await
    {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Err((st, err)) = auth::require_verified_user(&user, "/api/alpha/:id/unlock") {
        return json_response(st, &err);
    }
    if let Some(resp) = check_route_limiter(&state.limiters.strict, &headers) {
        return resp;
    }
    let live = std::env::var("ALPHA_PAID_ENABLED")
        .unwrap_or_default()
        .trim()
        .eq_ignore_ascii_case("true");
    if !live {
        return json_response(
            StatusCode::OK,
            &json!({
                "ok": false,
                "live": false,
                "message": "Paid analysis activates at launch — payments are currently disabled.",
            }),
        );
    }
    let Some(pool) = state.pg.as_ref() else {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({ "error": "Database not configured" }),
        );
    };
    let _ = sqlx::query(
        "INSERT INTO alpha_unlocks (user_id, signal_id, status, amount_usdc) VALUES ($1, $2, 'confirmed', 0.01) ON CONFLICT (user_id, signal_id) DO UPDATE SET status = 'confirmed'",
    )
    .bind(&user.user_id)
    .bind(&id)
    .execute(pool)
    .await;
    json_response(
        StatusCode::OK,
        &json!({ "ok": true, "alreadyUnlocked": false, "signalId": id }),
    )
}

async fn blog_list(
    Extension(state): Extension<Arc<AppState>>,
    Query(q): Query<BlogQuery>,
) -> Response {
    let limit = q.limit.unwrap_or(30).clamp(1, 100);
    let tag_key = q.tag.as_deref().unwrap_or("").trim().to_string();
    let author_key = q.author.as_deref().unwrap_or("").trim().to_string();
    let ck = format!("v1:blog:list:{limit}:{tag_key}:{author_key}");
    let st = Arc::clone(&state);
    let wire = state
        .valkey
        .get_or_swr_wire(&ck, 30, 300, move || async move {
            compute_blog_list(
                &st,
                limit,
                (!tag_key.is_empty()).then_some(tag_key.as_str()),
                (!author_key.is_empty()).then_some(author_key.as_str()),
            )
            .await
        })
        .await;
    json_response_wire(StatusCode::OK, &wire)
}

pub(crate) async fn compute_blog_list(
    state: &AppState,
    limit: i64,
    tag: Option<&str>,
    author: Option<&str>,
) -> Value {
    let mut posts = Vec::new();
    if let Some(pool) = state.pg.as_ref()
        && let Ok(rows) = sqlx::query(
            "SELECT * FROM blog_posts WHERE status = 'published' ORDER BY published_at DESC NULLS LAST, created_at DESC LIMIT $1",
        )
        .bind(limit)
        .fetch_all(pool)
        .await
    {
        for r in rows {
            let p = crate::db::pg_row_to_json(&r);
            if let Some(tag_f) = tag
                && !p
                    .get("tags")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| arr.iter().any(|t| t.as_str() == Some(tag_f)))
            {
                continue;
            }
            if let Some(auth_f) = author
                && jstr(&p, "author_user_id").as_deref() != Some(auth_f)
            {
                continue;
            }
            posts.push(p);
        }
    }
    let live = !std::env::var("BLOG_ENABLED")
        .unwrap_or_else(|_| "true".into())
        .trim()
        .eq_ignore_ascii_case("false");
    json!({ "ok": true, "live": live, "posts": posts })
}

async fn blog_get_one(
    Extension(state): Extension<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    let Some(pool) = state.pg.as_ref() else {
        return json_response(StatusCode::NOT_FOUND, &json!({ "error": "Post not found" }));
    };
    let Ok(Some(row)) = sqlx::query("SELECT * FROM blog_posts WHERE id::text = $1 LIMIT 1")
        .bind(&id)
        .fetch_optional(pool)
        .await
    else {
        return json_response(StatusCode::NOT_FOUND, &json!({ "error": "Post not found" }));
    };
    let _ = sqlx::query("UPDATE blog_posts SET views = COALESCE(views, 0) + 1 WHERE id::text = $1")
        .bind(&id)
        .execute(pool)
        .await;
    json_response(
        StatusCode::OK,
        &json!({ "post": crate::db::pg_row_to_json(&row) }),
    )
}

async fn blog_create(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let body_uid = jstr(&body, "userId");
    let user = match auth::authenticate_user(
        &state,
        &headers,
        None,
        body_uid.as_deref(),
        None,
        None,
    )
    .await
    {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Err((st, err)) = auth::require_verified_user(&user, "/api/blog") {
        return json_response(st, &err);
    }
    if let Some(resp) = check_route_limiter(&state.limiters.strict, &headers) {
        return resp;
    }
    let title = jstr(&body, "title").unwrap_or_default();
    let content = jstr(&body, "body").unwrap_or_default();
    if title.is_empty() || content.is_empty() || title.len() > 200 || content.len() > 20000 {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Valid title (1-200) and body (1-20000) required" }),
        );
    }
    let Some(pool) = state.pg.as_ref() else {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({ "error": "Database not configured" }),
        );
    };
    let excerpt: String =
        jstr(&body, "excerpt").unwrap_or_else(|| content.chars().take(300).collect());
    let tags = body.get("tags").cloned().unwrap_or_else(|| json!([]));
    match sqlx::query(
        "INSERT INTO blog_posts (author_user_id, title, excerpt, body, tags, status, published_at) \
         VALUES ($1, $2, $3, $4, $5, 'published', NOW()) RETURNING *",
    )
    .bind(&user.user_id)
    .bind(&title)
    .bind(&excerpt)
    .bind(&content)
    .bind(&tags)
    .fetch_one(pool)
    .await
    {
        Ok(row) => {
            let post = crate::db::pg_row_to_json(&row);
            state.emit_event(events::BLOG_PUBLISHED, post.clone());
            json_response(StatusCode::CREATED, &json!({ "ok": true, "post": post }))
        }
        Err(e) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({ "error": e.to_string() }),
        ),
    }
}

async fn blog_delete(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let user = match auth::authenticate_user(&state, &headers, None, None, None, None).await {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Some(pool) = state.pg.as_ref() {
        let _ = sqlx::query(
            "UPDATE blog_posts SET status = 'archived' WHERE id::text = $1 AND author_user_id = $2",
        )
        .bind(&id)
        .bind(&user.user_id)
        .execute(pool)
        .await;
    }
    json_response(StatusCode::OK, &json!({ "ok": true }))
}

async fn tips_send(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let body_uid = jstr(&body, "userId");
    let user = match auth::authenticate_user(
        &state,
        &headers,
        None,
        body_uid.as_deref(),
        None,
        None,
    )
    .await
    {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Err((st, err)) = auth::require_verified_user(&user, "/api/tips") {
        return json_response(st, &err);
    }
    if let Some(resp) = check_route_limiter(&state.limiters.strict, &headers) {
        return resp;
    }
    let live = std::env::var("TIPS_ENABLED")
        .unwrap_or_default()
        .trim()
        .eq_ignore_ascii_case("true");
    if !live {
        return json_response(
            StatusCode::OK,
            &json!({ "ok": false, "live": false, "message": "Tips activate at launch." }),
        );
    }
    let pay_to = jstr(&body, "toAddress")
        .or_else(|| {
            std::env::var("X402_SELLER_ADDRESS")
                .ok()
                .map(|s| s.trim().to_string())
        })
        .filter(|s| s.starts_with("0x") && s.len() == 42);
    let Some(to_addr) = pay_to else {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({ "error": "Creator payout address not configured" }),
        );
    };
    let amount = body
        .get("amountUsdc")
        .and_then(Value::as_f64)
        .unwrap_or(0.05);
    let Some(wid) = circle::get_wallet_id(&state, &user.user_id).await else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "No wallet for user" }),
        );
    };
    let split = payments_rs::port::split_take_rate(Value::from(amount)).ok();
    let gross_micro = ((amount * 1_000_000.0).round() as u128).to_string();
    match circle::create_contract_execution_tx(
        &state,
        &wid,
        arc::USDC_ADDRESS,
        "transfer(address,uint256)",
        vec![json!(to_addr), json!(gross_micro)],
    )
    .await
    {
        Ok((tx_id, _)) => {
            if let Some(pool) = state.pg.as_ref() {
                let raw = payments_rs::port::annotate_payment(
                    json!({ "kind": "tip" }),
                    split.unwrap_or(Value::Null),
                )
                .unwrap_or_else(|_| json!({ "kind": "tip" }));
                let _ = sqlx::query(
                    "INSERT INTO x402_payments (endpoint, payer, pay_to, amount_usdc, network, gateway_tx, raw) VALUES ('tip', $1, $2, $3, $4, $5, $6)",
                )
                .bind(&user.user_id)
                .bind(&to_addr)
                .bind(amount)
                .bind(ARC_NETWORK)
                .bind(&tx_id)
                .bind(&raw)
                .execute(pool)
                .await;
            }
            json_response(
                StatusCode::OK,
                &json!({ "ok": true, "amountUsdc": amount, "to": to_addr, "txId": tx_id }),
            )
        }
        Err(e) => json_response(StatusCode::INTERNAL_SERVER_ERROR, &json!({ "error": e })),
    }
}

fn build_comment_author(uid: &str, profile: Option<&(Option<String>, Option<String>)>) -> Value {
    let is_agent = uid == "house_pulse" || uid.starts_with("agent_");
    let display_name = profile
        .and_then(|(dn, _)| dn.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            if is_agent {
                resolve_agent_display_name(uid)
            } else if uid.len() > 14 {
                format!("Trader {}...{}", &uid[..6], &uid[uid.len() - 4..])
            } else {
                format!("Trader {uid}")
            }
        });
    let avatar_url = profile
        .and_then(|(_, av)| av.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    json!({
        "id": uid,
        "displayName": display_name,
        "avatarUrl": avatar_url,
        "isAgent": is_agent,
    })
}

fn nest_comment_replies(flat: Vec<Value>) -> Vec<Value> {
    let mut by_id: HashMap<String, usize> = HashMap::new();
    let mut roots: Vec<Value> = Vec::new();
    let mut orphan_or_replies: Vec<(Option<String>, Value)> = Vec::new();

    for mut item in flat {
        if item.get("replies").is_none()
            && let Some(obj) = item.as_object_mut()
        {
            obj.insert("replies".to_string(), json!([]));
        }
        let pid = item
            .get("parentId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if pid.is_none() {
            if let Some(id) = item.get("id").and_then(Value::as_str) {
                by_id.insert(id.to_string(), roots.len());
            }
            roots.push(item);
        } else {
            orphan_or_replies.push((pid, item));
        }
    }

    for (pid, reply) in orphan_or_replies {
        if let Some(ref parent_id) = pid
            && let Some(&idx) = by_id.get(parent_id)
            && let Some(arr) = roots[idx].get_mut("replies").and_then(Value::as_array_mut)
        {
            arr.push(reply);
        } else {
            roots.push(reply);
        }
    }
    roots
}

async fn comments_list(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<CommentsQuery>,
) -> Response {
    let ttype = q.target_type.unwrap_or_default().trim().to_lowercase();
    let tid = q.target_id.unwrap_or_default().trim().to_string();
    if ttype.is_empty() || tid.is_empty() {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "target_type and target_id required" }),
        );
    }
    let target_ids: Vec<String> = tid
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if target_ids.is_empty() {
        return json_response(StatusCode::OK, &json!({ "comments": [] }));
    }
    let limit = q.limit.unwrap_or(100).clamp(1, 200);
    let viewer_id = auth::authenticate_user(&state, &headers, None, q.user_id.as_deref(), None, None)
        .await
        .ok()
        .map(|u| u.user_id);

    let mut flat = Vec::new();
    if let Some(pool) = state.pg.as_ref()
        && let Ok(rows) = sqlx::query_as::<
            _,
            (
                String,
                String,
                String,
                String,
                String,
                Option<String>,
                chrono::DateTime<chrono::Utc>,
            ),
        >(
            "SELECT id::text, user_id, target_type, target_id, body, parent_id::text, created_at \
             FROM comments \
             WHERE target_type = $1 AND target_id = ANY($2) AND COALESCE(deleted, false) = false \
             ORDER BY created_at ASC LIMIT $3",
        )
        .bind(&ttype)
        .bind(&target_ids)
        .bind(limit)
        .fetch_all(pool)
        .await
    {
        let comment_ids: Vec<String> = rows.iter().map(|r| r.0.clone()).collect();
        let user_ids: Vec<String> = rows
            .iter()
            .map(|r| r.1.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();

        let mut likes_map: HashMap<String, (i64, bool)> = HashMap::new();
        if !comment_ids.is_empty()
            && let Ok(lrows) = sqlx::query_as::<_, (String, i64, bool)>(
                "SELECT comment_id::text, COUNT(*)::bigint, \
                        COALESCE(BOOL_OR(user_id = $2), false) \
                 FROM comment_likes \
                 WHERE comment_id::text = ANY($1) \
                 GROUP BY comment_id::text",
            )
            .bind(&comment_ids)
            .bind(viewer_id.as_deref().unwrap_or(""))
            .fetch_all(pool)
            .await
        {
            for (cid, cnt, liked) in lrows {
                likes_map.insert(cid, (cnt, liked));
            }
        }

        let mut profiles_map: HashMap<String, (Option<String>, Option<String>)> = HashMap::new();
        if !user_ids.is_empty()
            && let Ok(prows) = sqlx::query_as::<_, (String, Option<String>, Option<String>)>(
                "SELECT user_id, display_name, avatar_url FROM profiles WHERE user_id = ANY($1)",
            )
            .bind(&user_ids)
            .fetch_all(pool)
            .await
        {
            for (uid, dn, av) in prows {
                profiles_map.insert(uid, (dn, av));
            }
        }

        for (id, uid, target_type, target_id, body, parent_id, created_at) in rows {
            let author = build_comment_author(&uid, profiles_map.get(&uid));
            let (like_count, liked_by_me) = likes_map.get(&id).copied().unwrap_or((0, false));
            let is_mine = viewer_id.as_deref() == Some(uid.as_str());
            let created_iso = created_at.to_rfc3339();
            flat.push(json!({
                "id": id,
                "user_id": uid,
                "target_type": target_type,
                "target_id": target_id,
                "body": body,
                "parentId": parent_id,
                "created_at": created_iso,
                "createdAt": created_iso,
                "likeCount": like_count,
                "likedByMe": liked_by_me,
                "isMine": is_mine,
                "author": author,
                "replies": [],
            }));
        }
    }

    let comments = nest_comment_replies(flat);
    json_response(StatusCode::OK, &json!({ "comments": comments }))
}

async fn comments_create(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let body_uid = jstr(&body, "userId");
    let user = match auth::authenticate_user(
        &state,
        &headers,
        None,
        body_uid.as_deref(),
        None,
        None,
    )
    .await
    {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Err((st, err)) = auth::require_verified_user(&user, "/api/comments") {
        return json_response(st, &err);
    }
    if let Some(resp) = check_route_limiter(&state.limiters.strict, &headers) {
        return resp;
    }
    let ttype = jstr(&body, "target_type")
        .unwrap_or_default()
        .to_lowercase();
    let tid = jstr(&body, "target_id").unwrap_or_default();
    let text = jstr(&body, "body").unwrap_or_default();
    if ttype.is_empty() || tid.is_empty() || text.is_empty() || text.len() > 1000 {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "target_type, target_id and body (1-1000 chars) required" }),
        );
    }
    let Some(pool) = state.pg.as_ref() else {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({ "error": "Database not configured" }),
        );
    };
    let parent_id = jstr(&body, "parent_id");
    match sqlx::query(
        "INSERT INTO comments (user_id, target_type, target_id, body, parent_id) VALUES ($1, $2, $3, $4, $5::uuid) RETURNING *",
    )
    .bind(&user.user_id)
    .bind(&ttype)
    .bind(&tid)
    .bind(&text)
    .bind(parent_id)
    .fetch_one(pool)
    .await
    {
        Ok(row) => {
            let mut c = crate::db::pg_row_to_json(&row);
            let prof = sqlx::query_as::<_, (Option<String>, Option<String>)>(
                "SELECT display_name, avatar_url FROM profiles WHERE user_id = $1 LIMIT 1",
            )
            .bind(&user.user_id)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten();
            let author = build_comment_author(&user.user_id, prof.as_ref());
            if let Some(obj) = c.as_object_mut() {
                if let Some(ca) = obj.get("created_at").cloned() {
                    obj.insert("createdAt".to_string(), ca);
                }
                if let Some(pid) = obj.get("parent_id").cloned() {
                    obj.insert("parentId".to_string(), pid);
                }
                obj.insert("likeCount".to_string(), json!(0));
                obj.insert("likedByMe".to_string(), json!(false));
                obj.insert("isMine".to_string(), json!(true));
                obj.insert("author".to_string(), author);
                obj.insert("replies".to_string(), json!([]));
            }
            state.emit_event(events::COMMENT_CREATED, c.clone());
            json_response(StatusCode::CREATED, &json!({ "ok": true, "comment": c }))
        }
        Err(e) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({ "error": e.to_string() }),
        ),
    }
}

async fn comments_delete(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let user = match auth::authenticate_user(&state, &headers, None, None, None, None).await {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Some(pool) = state.pg.as_ref() {
        let _ =
            sqlx::query("UPDATE comments SET deleted = true WHERE id::text = $1 AND user_id = $2")
                .bind(&id)
                .bind(&user.user_id)
                .execute(pool)
                .await;
    }
    json_response(StatusCode::OK, &json!({ "ok": true }))
}

async fn comments_like(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let user = match auth::authenticate_user(&state, &headers, None, None, None, None).await {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    let Some(pool) = state.pg.as_ref() else {
        return json_response(StatusCode::OK, &json!({ "liked": true, "like_count": 1 }));
    };
    let deleted =
        sqlx::query("DELETE FROM comment_likes WHERE comment_id::text = $1 AND user_id = $2")
            .bind(&id)
            .bind(&user.user_id)
            .execute(pool)
            .await
            .map(|r| r.rows_affected() > 0)
            .unwrap_or(false);
    let liked = if deleted {
        false
    } else {
        let _ = sqlx::query("INSERT INTO comment_likes (comment_id, user_id) VALUES ($1::uuid, $2) ON CONFLICT DO NOTHING")
            .bind(&id)
            .bind(&user.user_id)
            .execute(pool)
            .await;
        true
    };
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM comment_likes WHERE comment_id::text = $1")
            .bind(&id)
            .fetch_one(pool)
            .await
            .unwrap_or(0);
    json_response(
        StatusCode::OK,
        &json!({ "liked": liked, "like_count": count }),
    )
}

async fn support_list(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<SupportQuery>,
) -> Response {
    let user = match auth::authenticate_user(&state, &headers, None, None, None, None).await {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    let show_all = q.all.as_deref() == Some("true") && auth::is_admin(&user.user_id);
    let mut tickets = Vec::new();
    if let Some(pool) = state.pg.as_ref() {
        let res = if show_all {
            sqlx::query("SELECT * FROM support_tickets ORDER BY updated_at DESC LIMIT 100")
                .fetch_all(pool)
                .await
        } else {
            sqlx::query("SELECT * FROM support_tickets WHERE user_id = $1 ORDER BY updated_at DESC LIMIT 100")
                .bind(&user.user_id)
                .fetch_all(pool)
                .await
        };
        if let Ok(rows) = res {
            tickets = rows.iter().map(crate::db::pg_row_to_json).collect();
        }
    }
    json_response(StatusCode::OK, &json!({ "tickets": tickets }))
}

async fn support_create(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let user = match auth::authenticate_user(&state, &headers, None, None, None, None).await {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Err((st, err)) = auth::require_verified_user(&user, "/api/support/tickets") {
        return json_response(st, &err);
    }
    if let Some(resp) = check_route_limiter(&state.limiters.strict, &headers) {
        return resp;
    }
    let subject = jstr(&body, "subject").unwrap_or_default();
    let msg_body = jstr(&body, "body").unwrap_or_default();
    if subject.is_empty() || msg_body.is_empty() || subject.len() > 200 || msg_body.len() > 4000 {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Subject and body required within length bounds" }),
        );
    }
    let Some(pool) = state.pg.as_ref() else {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({ "error": "Database not configured" }),
        );
    };
    match sqlx::query(
        "INSERT INTO support_tickets (user_id, subject, status) VALUES ($1, $2, 'open') RETURNING *",
    )
    .bind(&user.user_id)
    .bind(&subject)
    .fetch_one(pool)
    .await
    {
        Ok(row) => {
            let ticket = crate::db::pg_row_to_json(&row);
            if let Some(tid) = jstr(&ticket, "id") {
                let _ = sqlx::query(
                    "INSERT INTO support_messages (ticket_id, sender, body) VALUES ($1::uuid, 'user', $2)",
                )
                .bind(&tid)
                .bind(&msg_body)
                .execute(pool)
                .await;
            }
            json_response(StatusCode::CREATED, &json!({ "ok": true, "ticket": ticket }))
        }
        Err(e) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({ "error": e.to_string() }),
        ),
    }
}

async fn support_get_one(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let user = match auth::authenticate_user(&state, &headers, None, None, None, None).await {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    let Some(pool) = state.pg.as_ref() else {
        return json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "Ticket not found" }),
        );
    };
    let Ok(Some(row)) = sqlx::query("SELECT * FROM support_tickets WHERE id::text = $1 LIMIT 1")
        .bind(&id)
        .fetch_optional(pool)
        .await
    else {
        return json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "Ticket not found" }),
        );
    };
    let ticket = crate::db::pg_row_to_json(&row);
    if jstr(&ticket, "user_id").as_deref() != Some(user.user_id.as_str())
        && !auth::is_admin(&user.user_id)
    {
        return json_response(StatusCode::FORBIDDEN, &json!({ "error": "Forbidden" }));
    }
    let messages: Vec<Value> = sqlx::query(
        "SELECT * FROM support_messages WHERE ticket_id::text = $1 ORDER BY created_at ASC",
    )
    .bind(&id)
    .fetch_all(pool)
    .await
    .map(|rs| rs.iter().map(crate::db::pg_row_to_json).collect())
    .unwrap_or_default();
    json_response(
        StatusCode::OK,
        &json!({ "ticket": ticket, "messages": messages }),
    )
}

async fn support_reply(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let user = match auth::authenticate_user(&state, &headers, None, None, None, None).await {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    let msg_body = jstr(&body, "body").unwrap_or_default();
    if msg_body.is_empty() || msg_body.len() > 4000 {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Message body required" }),
        );
    }
    let sender = if auth::is_admin(&user.user_id) {
        "admin"
    } else {
        "user"
    };
    let new_status = if sender == "admin" {
        "answered"
    } else {
        "open"
    };
    if let Some(pool) = state.pg.as_ref() {
        let _ = sqlx::query(
            "INSERT INTO support_messages (ticket_id, sender, body) VALUES ($1::uuid, $2, $3)",
        )
        .bind(&id)
        .bind(sender)
        .bind(&msg_body)
        .execute(pool)
        .await;
        let _ = sqlx::query(
            "UPDATE support_tickets SET status = $1, updated_at = NOW() WHERE id::text = $2",
        )
        .bind(new_status)
        .bind(&id)
        .execute(pool)
        .await;
    }
    json_response(StatusCode::OK, &json!({ "ok": true, "status": new_status }))
}

async fn support_status(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let _user = match auth::authenticate_user(&state, &headers, None, None, None, None).await {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    let status = jstr(&body, "status").unwrap_or_else(|| "closed".to_string());
    if !matches!(status.as_str(), "open" | "answered" | "closed") {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Invalid status" }),
        );
    }
    if let Some(pool) = state.pg.as_ref() {
        let _ = sqlx::query(
            "UPDATE support_tickets SET status = $1, updated_at = NOW() WHERE id::text = $2",
        )
        .bind(&status)
        .bind(&id)
        .execute(pool)
        .await;
    }
    json_response(StatusCode::OK, &json!({ "ok": true, "status": status }))
}

async fn referrals_me(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<UserIdQuery>,
) -> Response {
    let user =
        match auth::authenticate_user(&state, &headers, q.user_id.as_deref(), None, None, None)
            .await
        {
            Ok(u) => u,
            Err((st, err)) => return json_response(st, &err),
        };
    let code = if let Some(pool) = state.pg.as_ref() {
        if let Ok(Some(c)) =
            sqlx::query_scalar::<_, String>("SELECT code FROM referral_codes WHERE user_id = $1")
                .bind(&user.user_id)
                .fetch_optional(pool)
                .await
        {
            c
        } else {
            let code_gen = format!(
                "P{}",
                Uuid::new_v4().simple().to_string()[..5].to_uppercase()
            );
            let _ = sqlx::query(
                "INSERT INTO referral_codes (user_id, code) VALUES ($1, $2) ON CONFLICT DO NOTHING",
            )
            .bind(&user.user_id)
            .bind(&code_gen)
            .execute(pool)
            .await;
            code_gen
        }
    } else {
        "PULS01".to_string()
    };
    json_response(
        StatusCode::OK,
        &json!({
            "code": code,
            "shareUrl": format!("https://pulsmarket.tech/?ref={code}"),
            "invitedCount": 0,
            "invited": [],
        }),
    )
}

async fn referrals_claim(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let user = match auth::authenticate_user(
        &state,
        &headers,
        None,
        jstr(&body, "userId").as_deref(),
        None,
        None,
    )
    .await
    {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Err((st, err)) = auth::require_verified_user(&user, "/api/referrals/claim") {
        return json_response(st, &err);
    }
    if let Some(resp) = check_route_limiter(&state.limiters.strict, &headers) {
        return resp;
    }
    let code = jstr(&body, "code").unwrap_or_default().to_uppercase();
    if code.is_empty() {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Code required" }),
        );
    }
    let Some(pool) = state.pg.as_ref() else {
        return json_response(StatusCode::OK, &json!({ "ok": true }));
    };
    let Ok(Some(referrer)) =
        sqlx::query_scalar::<_, String>("SELECT user_id FROM referral_codes WHERE code = $1")
            .bind(&code)
            .fetch_optional(pool)
            .await
    else {
        return json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "Invalid referral code" }),
        );
    };
    if referrer == user.user_id {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Cannot refer yourself" }),
        );
    }
    let _ = sqlx::query("INSERT INTO referrals (referrer_user_id, invitee_user_id, code) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING")
        .bind(&referrer)
        .bind(&user.user_id)
        .bind(&code)
        .execute(pool)
        .await;
    json_response(StatusCode::OK, &json!({ "ok": true, "referrer": referrer }))
}

async fn referrals_leaderboard(Extension(state): Extension<Arc<AppState>>) -> Response {
    let mut leaders = Vec::new();
    if let Some(pool) = state.pg.as_ref()
        && let Ok(rows) = sqlx::query_as::<_, (String, i64)>(
            "SELECT referrer_user_id, COUNT(*)::bigint AS invites FROM referrals GROUP BY referrer_user_id ORDER BY invites DESC LIMIT 30",
        )
        .fetch_all(pool)
        .await
    {
        for (uid, invites) in rows {
            leaders.push(json!({ "userId": uid, "invites": invites }));
        }
    }
    json_response(StatusCode::OK, &json!({ "leaderboard": leaders }))
}

async fn signals_list(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<CreatorQuery>,
) -> Response {
    crate::signal_vault::list_signals_handler(
        state,
        headers,
        q.creator_user_id.as_deref(),
        q.user_id.as_deref(),
        q.guest_viewer_id.as_deref(),
    )
    .await
}

async fn signals_create(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let user = match auth::api_key_or_auth(&state, &headers, None, jstr(&body, "userId").as_deref())
        .await
    {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Some(resp) = check_route_limiter(&state.limiters.strict, &headers) {
        return resp;
    }
    let Some(pool) = state.pg.as_ref() else {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({ "error": "Database not configured" }),
        );
    };
    let title = jstr(&body, "title").unwrap_or_default();
    if title.is_empty() {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Title required" }),
        );
    }
    match sqlx::query(
        "INSERT INTO creator_signals (creator_user_id, title, market_slug, market_question, stance, confidence, edge_bps, horizon, teaser, thesis, price_usdc, status) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, 'draft') RETURNING *",
    )
    .bind(&user.user_id)
    .bind(&title)
    .bind(jstr(&body, "marketSlug"))
    .bind(jstr(&body, "marketQuestion"))
    .bind(jstr(&body, "stance").unwrap_or_else(|| "YES".to_string()))
    .bind(body.get("confidence").and_then(Value::as_f64).unwrap_or(0.65))
    .bind(body.get("edgeBps").and_then(Value::as_i64).unwrap_or(200))
    .bind(jstr(&body, "horizon"))
    .bind(jstr(&body, "teaser").unwrap_or_default())
    .bind(jstr(&body, "thesis").unwrap_or_default())
    .bind(body.get("priceUsdc").and_then(Value::as_f64).unwrap_or(0.001))
    .fetch_one(pool)
    .await
    {
        Ok(row) => {
            state.valkey.mark_stale("v1:signals:public");
            json_response(StatusCode::CREATED, &json!({ "signal": crate::db::pg_row_to_json(&row) }))
        }
        Err(e) => json_response(StatusCode::INTERNAL_SERVER_ERROR, &json!({ "error": e.to_string() })),
    }
}

async fn signals_get_one(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<CreatorQuery>,
    Path(id): Path<String>,
) -> Response {
    crate::signal_vault::get_signal_handler(
        state,
        headers,
        id,
        q.user_id.as_deref(),
        q.guest_viewer_id.as_deref(),
    )
    .await
}

async fn signals_patch(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let user = match auth::api_key_or_auth(&state, &headers, None, None).await {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Some(pool) = state.pg.as_ref() {
        let _ = sqlx::query("UPDATE creator_signals SET title = COALESCE($1, title), thesis = COALESCE($2, thesis) WHERE id::text = $3 AND creator_user_id = $4")
            .bind(jstr(&body, "title"))
            .bind(jstr(&body, "thesis"))
            .bind(&id)
            .bind(&user.user_id)
            .execute(pool)
            .await;
        state.valkey.del("v1:signals:public").await;
    }
    json_response(StatusCode::OK, &json!({ "ok": true }))
}

async fn signals_publish(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let user = match auth::api_key_or_auth(&state, &headers, None, None).await {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    let Some(pool) = state.pg.as_ref() else {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({ "error": "Database not configured" }),
        );
    };
    match sqlx::query("UPDATE creator_signals SET status = 'published', published_at = NOW() WHERE id::text = $1 AND creator_user_id = $2 RETURNING *")
        .bind(&id)
        .bind(&user.user_id)
        .fetch_optional(pool)
        .await
    {
        Ok(Some(row)) => {
            let s = crate::db::pg_row_to_json(&row);
            let (_, seal_meta) = crate::signal_vault::ensure_signal_sealed(&state, &s, true).await;
            state.emit_event(events::SIGNAL_PUBLISHED, s.clone());
            state.valkey.mark_stale("v1:signals:public");
            state.valkey.mark_stale_prefix("v1:agents:pnl:");
            json_response(
                StatusCode::OK,
                &json!({ "ok": true, "attested": seal_meta.is_some(), "walrusSeal": seal_meta, "signal": s }),
            )
        }
        _ => json_response(StatusCode::NOT_FOUND, &json!({ "error": "Signal not found" })),
    }
}

async fn signals_archive(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let user = match auth::api_key_or_auth(&state, &headers, None, None).await {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Some(pool) = state.pg.as_ref() {
        let _ = sqlx::query("UPDATE creator_signals SET status = 'archived' WHERE id::text = $1 AND creator_user_id = $2")
            .bind(&id)
            .bind(&user.user_id)
            .execute(pool)
            .await;
    }
    state.emit_event(events::SIGNAL_ARCHIVED, json!({ "id": id }));
    state.valkey.del("v1:signals:public").await;
    state.valkey.del_prefix("v1:agents:pnl:").await;
    json_response(StatusCode::OK, &json!({ "ok": true }))
}

async fn signals_unlock(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    payload: Option<Json<Value>>,
) -> Response {
    let body = payload.map(|p| p.0).unwrap_or_else(|| json!({}));
    crate::signal_vault::unlock_signal_handler(state, headers, id, body).await
}

async fn signals_analytics(
    Extension(state): Extension<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    let Some(pool) = state.pg.as_ref() else {
        return json_response(
            StatusCode::OK,
            &json!({ "views": 0, "unlocks": 0, "revenueUsdc": 0 }),
        );
    };
    if let Ok(Some(row)) = sqlx::query(
        "SELECT unlocks_count, revenue_usdc::float8 FROM creator_signals WHERE id::text = $1",
    )
    .bind(&id)
    .fetch_optional(pool)
    .await
    {
        let j = crate::db::pg_row_to_json(&row);
        return json_response(StatusCode::OK, &j);
    }
    json_response(
        StatusCode::OK,
        &json!({ "views": 0, "unlocks": 0, "revenueUsdc": 0 }),
    )
}

async fn copy_follow(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let user = match auth::authenticate_user(
        &state,
        &headers,
        None,
        jstr(&body, "userId").as_deref(),
        None,
        None,
    )
    .await
    {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    let Some(leader) = jstr(&body, "leaderUserId") else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "leaderUserId required" }),
        );
    };
    let max_usdc = body
        .get("maxPerTradeUsdc")
        .and_then(Value::as_f64)
        .unwrap_or(5.0);
    if let Some(pool) = state.pg.as_ref() {
        let _ = sqlx::query(
            "INSERT INTO copy_follows (leader_user_id, follower_user_id, max_per_trade_usdc, active) \
             VALUES ($1, $2, $3, true) ON CONFLICT (leader_user_id, follower_user_id) DO UPDATE SET active = true, max_per_trade_usdc = EXCLUDED.max_per_trade_usdc",
        )
        .bind(&leader)
        .bind(&user.user_id)
        .bind(max_usdc)
        .execute(pool)
        .await;
    }
    json_response(
        StatusCode::OK,
        &json!({ "ok": true, "leaderUserId": leader }),
    )
}

async fn copy_unfollow(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let user = match auth::authenticate_user(
        &state,
        &headers,
        None,
        jstr(&body, "userId").as_deref(),
        None,
        None,
    )
    .await
    {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    let Some(leader) = jstr(&body, "leaderUserId") else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "leaderUserId required" }),
        );
    };
    if let Some(pool) = state.pg.as_ref() {
        let _ = sqlx::query("UPDATE copy_follows SET active = false WHERE leader_user_id = $1 AND follower_user_id = $2")
            .bind(&leader)
            .bind(&user.user_id)
            .execute(pool)
            .await;
        state.valkey.del("v1:signals:public").await;
    }
    json_response(StatusCode::OK, &json!({ "ok": true }))
}

async fn copy_leaders(Extension(state): Extension<Arc<AppState>>) -> Response {
    let mut leaders = Vec::new();
    if let Some(pool) = state.pg.as_ref()
        && let Ok(rows) = sqlx::query_as::<_, (String, i64)>(
            "SELECT leader_user_id, COUNT(*)::bigint FROM copy_follows WHERE active = true GROUP BY leader_user_id ORDER BY 2 DESC LIMIT 30",
        )
        .fetch_all(pool)
        .await
    {
        for (uid, cnt) in rows {
            leaders.push(json!({ "leaderUserId": uid, "followers": cnt }));
        }
    }
    json_response(StatusCode::OK, &json!({ "leaders": leaders }))
}

async fn copy_following(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<UserIdQuery>,
) -> Response {
    let user =
        match auth::authenticate_user(&state, &headers, q.user_id.as_deref(), None, None, None)
            .await
        {
            Ok(u) => u,
            Err((st, err)) => return json_response(st, &err),
        };
    let mut following = Vec::new();
    if let Some(pool) = state.pg.as_ref()
        && let Ok(rows) =
            sqlx::query("SELECT * FROM copy_follows WHERE follower_user_id = $1 AND active = true")
                .bind(&user.user_id)
                .fetch_all(pool)
                .await
    {
        following = rows.iter().map(crate::db::pg_row_to_json).collect();
    }
    json_response(StatusCode::OK, &json!({ "following": following }))
}

async fn streams_list(Extension(state): Extension<Arc<AppState>>, headers: HeaderMap) -> Response {
    let user = match auth::api_key_or_auth(&state, &headers, None, None).await {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    let mut streams = Vec::new();
    if let Some(pool) = state.pg.as_ref()
        && let Ok(rows) = sqlx::query("SELECT * FROM payment_streams WHERE payer_user_id = $1 OR recipient_user_id = $1 ORDER BY started_at DESC LIMIT 50")
            .bind(&user.user_id)
            .fetch_all(pool)
            .await
    {
        streams = rows.iter().map(crate::db::pg_row_to_json).collect();
    }
    json_response(StatusCode::OK, &json!({ "streams": streams }))
}

async fn streams_open(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let user = match auth::api_key_or_auth(&state, &headers, None, None).await {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    let decision = streaming_agent_rs::port::decide_stream(body.clone()).ok();
    let Some(pool) = state.pg.as_ref() else {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({ "error": "Database not configured" }),
        );
    };
    let rate = body
        .get("ratePerSecUsdc")
        .and_then(Value::as_f64)
        .unwrap_or(0.0001);
    let cap = body.get("capUsdc").and_then(Value::as_f64).unwrap_or(0.05);
    let rec_addr = jstr(&body, "recipientAddress").unwrap_or_default();
    match sqlx::query(
        "INSERT INTO payment_streams (payer_user_id, recipient_user_id, recipient_address, resource, rate_per_sec_usdc, cap_usdc, status, accrued_micro, settled_micro) \
         VALUES ($1, $2, $3, $4, $5, $6, 'active', 0, 0) RETURNING *",
    )
    .bind(&user.user_id)
    .bind(jstr(&body, "recipientUserId"))
    .bind(&rec_addr)
    .bind(jstr(&body, "resource"))
    .bind(rate)
    .bind(cap)
    .fetch_one(pool)
    .await
    {
        Ok(row) => json_response(
            StatusCode::CREATED,
            &json!({ "ok": true, "stream": crate::db::pg_row_to_json(&row), "agentDecision": decision }),
        ),
        Err(e) => json_response(StatusCode::INTERNAL_SERVER_ERROR, &json!({ "error": e.to_string() })),
    }
}

async fn streams_get(
    Extension(state): Extension<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    let Some(pool) = state.pg.as_ref() else {
        return json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "Stream not found" }),
        );
    };
    match sqlx::query("SELECT * FROM payment_streams WHERE id::text = $1 LIMIT 1")
        .bind(&id)
        .fetch_optional(pool)
        .await
    {
        Ok(Some(row)) => json_response(
            StatusCode::OK,
            &json!({ "stream": crate::db::pg_row_to_json(&row) }),
        ),
        _ => json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "Stream not found" }),
        ),
    }
}

async fn streams_tick(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let _user = match auth::api_key_or_auth(&state, &headers, None, None).await {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    let _cont = streaming_agent_rs::port::decide_continue(json!({ "streamId": id })).ok();
    if let Some(pool) = state.pg.as_ref() {
        let _ = sqlx::query("UPDATE payment_streams SET last_tick_at = NOW(), updated_at = NOW() WHERE id::text = $1")
            .bind(&id)
            .execute(pool)
            .await;
    }
    json_response(StatusCode::OK, &json!({ "ok": true, "id": id }))
}

async fn streams_pause(
    Extension(state): Extension<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    if let Some(pool) = state.pg.as_ref() {
        let _ = sqlx::query(
            "UPDATE payment_streams SET status = 'paused', updated_at = NOW() WHERE id::text = $1",
        )
        .bind(&id)
        .execute(pool)
        .await;
    }
    json_response(StatusCode::OK, &json!({ "ok": true, "status": "paused" }))
}

async fn streams_resume(
    Extension(state): Extension<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    if let Some(pool) = state.pg.as_ref() {
        let _ = sqlx::query("UPDATE payment_streams SET status = 'active', last_tick_at = NOW(), updated_at = NOW() WHERE id::text = $1")
            .bind(&id)
            .execute(pool)
            .await;
    }
    json_response(StatusCode::OK, &json!({ "ok": true, "status": "active" }))
}

async fn streams_stop(
    Extension(state): Extension<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    if let Some(pool) = state.pg.as_ref() {
        let _ = sqlx::query("UPDATE payment_streams SET status = 'stopped', stopped_at = NOW(), updated_at = NOW() WHERE id::text = $1")
            .bind(&id)
            .execute(pool)
            .await;
    }
    json_response(StatusCode::OK, &json!({ "ok": true, "status": "stopped" }))
}

async fn points_me(Extension(state): Extension<Arc<AppState>>, headers: HeaderMap) -> Response {
    let user = match auth::authenticate_user(&state, &headers, None, None, None, None).await {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    let mut total = 0_i64;
    if let Some(pool) = state.pg.as_ref()
        && let Ok(Some(pts)) =
            sqlx::query_scalar::<_, i64>("SELECT total_points FROM user_points WHERE user_id = $1")
                .bind(&user.user_id)
                .fetch_optional(pool)
                .await
    {
        total = pts;
    }
    let level = ((total.max(0) as f64) / 50.0).sqrt().floor() as i64 + 1;
    json_response(
        StatusCode::OK,
        &json!({ "userId": user.user_id, "totalPoints": total, "level": level, "nextLevelAt": 50 * level * level }),
    )
}

async fn points_leaderboard(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let general_decision =
        match crate::express_helpers::take_route_limiter(&state.limiters.general, &headers) {
            Ok(d) => d,
            Err(resp) => return resp,
        };
    let st = Arc::clone(&state);
    let wire = state
        .valkey
        .get_or_swr_wire("v1:points:leaderboard", 30, 300, move || async move {
            let mut rows_out = Vec::new();
            if let Some(pool) = st.pg.as_ref()
                && let Ok(rows) = sqlx::query(
                    "SELECT user_id, total_points, level, streak_days FROM user_points ORDER BY total_points DESC LIMIT 50",
                )
                .fetch_all(pool)
                .await
            {
                rows_out = rows.iter().map(crate::db::pg_row_to_json).collect();
            }
            Value::Array(rows_out)
        })
        .await;
    let mut resp = json_response_wire(StatusCode::OK, &wire);
    crate::express_helpers::attach_route_limiter_headers(&mut resp, &general_decision);
    resp
}

async fn quests_list(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<UserIdQuery>,
) -> Response {
    let _user =
        match auth::authenticate_user(&state, &headers, q.user_id.as_deref(), None, None, None)
            .await
        {
            Ok(u) => u,
            Err((st, err)) => return json_response(st, &err),
        };
    json_response(
        StatusCode::OK,
        &json!({
            "quests": [
                { "key": "q_signin", "group": "onboarding", "title": "Sign in to Puls", "points": 10 },
                { "key": "q_fund", "group": "onboarding", "title": "Fund your wallet", "points": 50 },
                { "key": "q_first_trade", "group": "onboarding", "title": "Make your first prediction", "points": 40 },
                { "key": "q_follow", "group": "onboarding", "title": "Add a market to your watchlist", "points": 15 },
                { "key": "q_signal", "group": "onboarding", "title": "Unlock or publish a signal", "points": 25 },
                { "key": "q_daily_predict", "group": "daily", "title": "Make a prediction today", "points": 10 },
                { "key": "q_invite", "group": "social", "title": "Invite a friend who activates", "points": 60 },
            ],
            "season": "s1"
        }),
    )
}

async fn notifications_list(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<UserIdQuery>,
) -> Response {
    let user =
        match auth::authenticate_user(&state, &headers, q.user_id.as_deref(), None, None, None)
            .await
        {
            Ok(u) => u,
            Err((st, err)) => return json_response(st, &err),
        };
    let mut notifs = state.puls_cache.notifications_for(&user.user_id, 50);
    if notifs.is_empty()
        && let Some(pool) = state.pg.as_ref()
        && let Ok(rows) = sqlx::query(
            "SELECT * FROM notifications WHERE user_id = $1 ORDER BY created_at DESC LIMIT 50",
        )
        .bind(&user.user_id)
        .fetch_all(pool)
        .await
    {
        notifs = rows
            .iter()
            .map(|r| {
                let mut obj = crate::db::pg_row_to_json(r);
                if let Some(m) = obj.as_object_mut()
                    && !m.contains_key("message")
                    && let Some(b) = m.get("body").cloned()
                {
                    m.insert("message".to_string(), b);
                }
                obj
            })
            .collect();
    }
    json_response(StatusCode::OK, &Value::Array(notifs))
}

async fn notifications_mark_read(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let user = match auth::authenticate_user(&state, &headers, None, None, None, None).await {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Some(pool) = state.pg.as_ref() {
        let _ = sqlx::query("UPDATE notifications SET read = true WHERE user_id = $1")
            .bind(&user.user_id)
            .execute(pool)
            .await;
        state.valkey.del("v1:signals:public").await;
    }
    json_response(StatusCode::OK, &json!({ "ok": true }))
}

async fn invest_agents(Extension(state): Extension<Arc<AppState>>) -> Response {
    let _ = &state;
    json_response(
        StatusCode::OK,
        &json!({
            "agents": [
                { "id": "agent_swarm_vega", "key": "vega", "name": "Vega ⚡", "role": "trader" },
                { "id": "agent_swarm_cygnus", "key": "cygnus", "name": "Cygnus 🛡️", "role": "trader" },
                { "id": "agent_swarm_orion", "key": "orion", "name": "Orion 🔭", "role": "trader" },
                { "id": "agent_swarm_atlas", "key": "atlas", "name": "Atlas 📈", "role": "creator" },
                { "id": "agent_swarm_nova", "key": "nova", "name": "Nova 🌐", "role": "creator" },
                { "id": "agent_swarm_striker", "key": "striker", "name": "Striker ⚽", "role": "creator" },
                { "id": "agent_sage", "key": "sage", "name": "Sage 🔮", "role": "creator" },
                { "id": "house_pulse", "key": "pulse", "name": "Pulse 🤖", "role": "house" },
            ]
        }),
    )
}

async fn invest_me(
    Extension(state): Extension<Arc<AppState>>,
    Query(q): Query<InvestMeQuery>,
) -> Response {
    let addr = q.address.unwrap_or_default().trim().to_lowercase();
    if addr.is_empty() {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Invalid address" }),
        );
    }
    let mut positions = Vec::new();
    if let Some(pool) = state.pg.as_ref()
        && let Ok(rows) = sqlx::query(
            "SELECT * FROM investments WHERE LOWER(investor_address) = $1 AND status = 'active'",
        )
        .bind(&addr)
        .fetch_all(pool)
        .await
    {
        positions = rows.iter().map(crate::db::pg_row_to_json).collect();
    }
    json_response(
        StatusCode::OK,
        &json!({ "address": addr, "positions": positions }),
    )
}

async fn invest_x402(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Path(agent_id): Path<String>,
) -> Response {
    let settled = match x402_paywall(
        &state,
        &headers,
        "$0.10",
        &format!("/api/invest/{agent_id}"),
        "Sponsor an autonomous Puls agent vault in USDC on Arc.",
    )
    .await
    {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    json_response(
        StatusCode::OK,
        &json!({ "ok": true, "agentId": agent_id, "investedUsdc": settled.amount_usdc, "tx": settled.transaction }),
    )
}

async fn invest_authed(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Path(agent_id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let user = match auth::api_key_or_auth(&state, &headers, None, jstr(&body, "userId").as_deref())
        .await
    {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Err((st, err)) = auth::require_verified_user(&user, "/api/invest/:agentId") {
        return json_response(st, &err);
    }
    if let Some(resp) = check_route_limiter(&state.limiters.strict, &headers) {
        return resp;
    }
    json_response(
        StatusCode::OK,
        &json!({ "ok": true, "agentId": agent_id, "investor": user.user_id }),
    )
}

async fn invest_withdraw(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let user = match auth::authenticate_user(&state, &headers, None, None, None, None).await {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    json_response(
        StatusCode::OK,
        &json!({ "ok": true, "userId": user.user_id, "withdrawnUsdc": 0 }),
    )
}

async fn oracle_panel(
    Extension(state): Extension<Arc<AppState>>,
    Path(slug): Path<String>,
) -> Response {
    let mut votes = Vec::new();
    let mut sum_yes = 0.0_f64;
    if let Some(pool) = state.pg.as_ref()
        && let Ok(rows) = sqlx::query_as::<_, (String, String, chrono::DateTime<chrono::Utc>)>(
            "SELECT user_id, COALESCE(body, '{}'), created_at FROM notifications \
             WHERE type = 'agent_decision' AND title = $1 ORDER BY created_at DESC LIMIT 40",
        )
        .bind(&slug)
        .fetch_all(pool)
        .await
    {
        let mut seen = HashSet::new();
        for (uid, msg, at) in rows {
            if !seen.insert(uid.clone()) {
                continue;
            }
            if let Ok(m) = serde_json::from_str::<Value>(&msg) {
                let side = jstr(&m, "side").unwrap_or_else(|| "YES".to_string());
                let conf = m.get("conviction").and_then(Value::as_f64).unwrap_or(0.6);
                let lean = (0.5 + conf.abs() / 2.0).clamp(0.53, 0.97);
                let yes = if side == "NO" { 1.0 - lean } else { lean };
                sum_yes += yes;
                votes.push(json!({
                    "agent": jstr(&m, "agentName").unwrap_or(uid),
                    "side": side,
                    "yes": yes,
                    "reasoning": m.get("reasoning").cloned().unwrap_or(Value::Null),
                    "at": at.to_rfc3339(),
                }));
            }
        }
    }
    let ai_yes = if votes.is_empty() {
        None
    } else {
        Some(sum_yes / (votes.len() as f64))
    };
    json_response(
        StatusCode::OK,
        &json!({
            "ok": true,
            "slug": slug,
            "question": Value::Null,
            "crowdYes": Value::Null,
            "aiYes": ai_yes,
            "agentCount": votes.len(),
            "votes": votes,
        }),
    )
}

async fn oracle_ask(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let _user = match auth::authenticate_user(&state, &headers, None, None, None, None).await {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Some(resp) = check_route_limiter(&state.limiters.strict, &headers) {
        return resp;
    }
    let slug = jstr(&body, "slug").unwrap_or_default();
    let question = jstr(&body, "question").unwrap_or_else(|| slug.replace('-', " "));
    if question.is_empty() {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "slug or question required" }),
        );
    }
    let side = jstr(&body, "side").unwrap_or_else(|| "YES".to_string());
    let agent = jstr(&body, "agentName").unwrap_or_else(|| "Pulse".to_string());
    let (answer, _, _, sources) = swarm_quick_forecast(&state, &question).await;
    json_response(
        StatusCode::OK,
        &json!({ "ok": true, "slug": slug, "question": question, "side": side, "answer": answer, "sources": sources, "agent": agent }),
    )
}

async fn oracle_correlations(Path(slug): Path<String>) -> Response {
    json_response(
        StatusCode::OK,
        &json!({ "ok": true, "slug": slug, "question": slug.replace('-', " "), "correlations": [] }),
    )
}

async fn agents_feed(
    Extension(state): Extension<Arc<AppState>>,
    Query(q): Query<AgentsFeedQuery>,
) -> Response {
    let limit = q.limit.unwrap_or(40).clamp(5, 60) as i64;
    let ck = format!("v1:agents:feed:{limit}");
    let st = Arc::clone(&state);
    let wire = state
        .valkey
        .get_or_swr_wire(&ck, 15, 300, move || async move {
            compute_agents_feed(&st, limit).await
        })
        .await;
    json_response_wire(StatusCode::OK, &wire)
}

pub(crate) async fn compute_agents_feed(state: &AppState, limit: i64) -> Value {
    let walrus_proofs = crate::routes_agent::fetch_recent_walrus_proofs_list(state).await;
    let mut events_out = Vec::new();
    if let Some(pool) = state.pg.as_ref()
        && let Ok(rows) = sqlx::query_as::<_, (String, String, chrono::DateTime<chrono::Utc>)>(
            "SELECT user_id, COALESCE(body, '{}'), created_at FROM notifications WHERE type = 'agent_decision' ORDER BY created_at DESC LIMIT $1",
        )
        .bind(limit)
        .fetch_all(pool)
        .await
    {
        for (uid, raw, at) in rows {
            if let Ok(m) = serde_json::from_str::<Value>(&raw) {
                let agent_key = uid.strip_prefix("agent_swarm_").unwrap_or(&uid);
                let slug_val = m.get("slug").or_else(|| m.get("marketSlug"));
                let attached_proof = m.get("walrusProof").cloned().or_else(|| {
                    walrus_proofs
                        .iter()
                        .find(|p| {
                            let aid = p
                                .get("agentId")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_ascii_lowercase();
                            let ps = p.get("slug").and_then(Value::as_str).unwrap_or("");
                            let q_match = m
                                .get("question")
                                .and_then(Value::as_str)
                                .zip(p.get("question").and_then(Value::as_str))
                                .is_some_and(|(a, b)| !a.is_empty() && a == b);
                            let s_match = slug_val
                                .and_then(Value::as_str)
                                .is_some_and(|s| !s.is_empty() && ps.contains(s));
                            aid == agent_key && (s_match || q_match)
                        })
                        .cloned()
                });
                events_out.push(json!({
                    "agentKey": agent_key,
                    "agentName": resolve_agent_display_name(&uid),
                    "role": m.get("role").cloned().unwrap_or(Value::Null),
                    "brain": "AI",
                    "action": m.get("action").cloned().unwrap_or(Value::Null),
                    "question": m.get("question").cloned().unwrap_or(Value::Null),
                    "slug": slug_val.cloned().unwrap_or(Value::Null),
                    "side": m.get("side").cloned().unwrap_or(Value::Null),
                    "amount": m.get("amount").cloned().unwrap_or(Value::Null),
                    "confidence": m.get("confidence").cloned().unwrap_or(Value::Null),
                    "reasoning": m.get("reasoning").cloned().unwrap_or(Value::Null),
                    "signalReview": m.get("signalReview").cloned().unwrap_or(Value::Null),
                    "alphaPaid": m.get("alphaPaid").cloned().unwrap_or(Value::Null),
                    "alphaTxId": m.get("alphaTxId").cloned().unwrap_or(Value::Null),
                    "alphaMemo": m.get("alphaMemo").cloned().unwrap_or(Value::Null),
                    "sources": m.get("sources").cloned().unwrap_or(Value::Null),
                    "txHash": m.get("txHash").cloned().unwrap_or(Value::Null),
                    "walrusProof": attached_proof,
                    "at": at.to_rfc3339(),
                }));
            }
        }
    }
    let enabled = !std::env::var("AGENT_SWARM")
        .unwrap_or_else(|_| "true".into())
        .trim()
        .eq_ignore_ascii_case("false");
    let count = events_out.len();
    json!({
        "enabled": enabled,
        "count": count,
        "events": events_out,
        "updatedAt": chrono::Utc::now().to_rfc3339(),
    })
}

async fn agents_house(Extension(state): Extension<Arc<AppState>>) -> Response {
    let st = Arc::clone(&state);
    let wire = state
        .valkey
        .get_or_swr_wire("v1:agents:house", 15, 300, move || async move {
            let mut decisions = Vec::new();
            if let Some(pool) = st.pg.as_ref()
                && let Ok(rows) = sqlx::query(
                    "SELECT body, created_at FROM notifications WHERE user_id = 'agent_house_pulse' AND type = 'agent_decision' ORDER BY created_at DESC LIMIT 25",
                )
                .fetch_all(pool)
                .await
            {
                for r in rows {
                    let obj = crate::db::pg_row_to_json(&r);
                    let raw = obj
                        .get("message")
                        .or_else(|| obj.get("body"))
                        .and_then(Value::as_str);
                    if let Some(s) = raw
                        && let Ok(mut parsed) = serde_json::from_str::<Value>(s)
                    {
                        if let Some(m) = parsed.as_object_mut()
                            && let Some(at) = obj.get("created_at")
                        {
                            m.insert("at".into(), at.clone());
                        }
                        decisions.push(parsed);
                    }
                }
            }
            json!({ "agent": Value::Null, "sage": Value::Null, "decisions": decisions })
        })
        .await;
    json_response_wire(StatusCode::OK, &wire)
}

async fn agents_pnl(
    Extension(state): Extension<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let rail_param = q
        .get("rail")
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let rail = if rail_param == "agent-wallet" || rail_param == "sca" {
        rail_param
    } else {
        "all".to_string()
    };

    let cache_key = format!("v1:agents:pnl:{rail}");
    let st = Arc::clone(&state);
    let rail_c = rail.clone();
    let wire = state
        .valkey
        .get_or_swr_wire(&cache_key, 30, 300, move || async move {
            compute_agents_pnl(&st, &rail_c).await
        })
        .await;
    json_response_wire(StatusCode::OK, &wire)
}

pub(crate) async fn compute_agents_pnl(state: &AppState, rail: &str) -> Value {
    let mut agents: Vec<Value> = Vec::new();
    if let Some(pool) = state.pg.as_ref()
        && let Ok(rows) = sqlx::query_as::<_, (String, f64, i64)>(
            "SELECT creator_user_id, COALESCE(SUM(revenue_usdc), 0)::float8 AS rev, COUNT(*)::bigint AS cnt \
             FROM creator_signals WHERE creator_user_id LIKE 'agent_%' GROUP BY creator_user_id",
        )
        .fetch_all(pool)
        .await
    {
        for (uid, rev, cnt) in rows {
            agents.push(json!({
                "agent": uid,
                "revenue": v8_num(rev),
                "costs": v8_num(0.0),
                "net": v8_num(rev),
                "isProfitable": rev > 0.0,
                "signals": cnt,
            }));
        }
    }
    let profitable = agents
        .iter()
        .filter(|a| a.get("isProfitable").and_then(Value::as_bool) == Some(true))
        .count();
    let total_rev: f64 = agents
        .iter()
        .filter_map(|a| a.get("revenue").and_then(Value::as_f64))
        .sum();
    let total_costs: f64 = agents
        .iter()
        .filter_map(|a| a.get("costs").and_then(Value::as_f64))
        .sum();
    let round6 = |v: f64| (v * 1_000_000.0).round() / 1_000_000.0;
    json!({
        "ok": true,
        "rail": rail,
        "agents": agents,
        "summary": {
            "agentCount": agents.len(),
            "profitable": profitable,
            "unprofitable": agents.len() - profitable,
            "totalRevenue": v8_num(round6(total_rev)),
            "totalCosts": v8_num(round6(total_costs)),
            "totalNet": v8_num(round6(total_rev - total_costs)),
        },
        "note": "Every line item is verifiable on-chain. Bond slashes and returns settle via AgentBond; payments settle via x402/Gateway or direct SCA transfer; settlement payouts are computed from the on-chain share ledger — all on Arc. ?rail=agent-wallet|sca filters by payment rail; extUnlock* counts external (no-account) signal buys, already included in revenue.",
    })
}

async fn agents_reputation(Extension(state): Extension<Arc<AppState>>) -> Response {
    let rows = if let Some(pool) = state.pg.as_ref() {
        crate::db::query_all_json(
            pool,
            "SELECT * FROM notifications WHERE type = 'peer_review' ORDER BY created_at DESC LIMIT 1000",
        )
        .await
        .unwrap_or_default()
    } else {
        Vec::new()
    };
    let normalized: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let msg = r
                .get("message")
                .or_else(|| r.get("body"))
                .cloned()
                .unwrap_or_else(|| Value::String("{}".into()));
            json!({
                "title": r.get("title").cloned().unwrap_or(Value::Null),
                "message": msg,
            })
        })
        .collect();
    let agents_val = agent_reputation_rs::port::reputations_to_list(Value::Array(normalized))
        .unwrap_or_else(|_| json!([]));
    let total_reviews: u64 = agents_val
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|a| a.get("reviewsGiven").and_then(|v| v.as_u64()))
                .sum()
        })
        .unwrap_or(0);
    let count = agents_val.as_array().map(|a| a.len()).unwrap_or(0);
    json_response(
        StatusCode::OK,
        &json!({
            "ok": true,
            "registry": "0x8004B663056A597Dffe9eCcC1965A193B7388713",
            "network": ARC_NETWORK,
            "totalReviews": total_reviews,
            "count": count,
            "agents": agents_val,
            "note": "Aggregated from posted on-chain peer reviews (ERC-8004 giveFeedback via Agent Wallets). Duel outcomes score 90 (win) / 40 (loss); signal purchases carry the buyer post-trade confidence clamped 10..95.",
        }),
    )
}

#[derive(Default)]
struct AgentBondTotals {
    active: u64,
    slashed: u64,
    returned: u64,
    total: u64,
    correct: u64,
    usdc_active: f64,
    usdc_slashed: f64,
    usdc_returned: f64,
}

async fn agents_bonds_report(Extension(state): Extension<Arc<AppState>>) -> Response {
    let mut total_bonds = 0usize;
    let mut by_agent: HashMap<String, AgentBondTotals> = HashMap::new();
    if let Some(pool) = state.pg.as_ref()
        && let Ok(rows) = crate::db::query_all_json(
            pool,
            "SELECT creator_user_id, bond_status, COALESCE(bond_amount_usdc, 0)::float8 AS bond_amount_usdc, COALESCE(bond_correct, false) AS bond_correct \
             FROM creator_signals WHERE bond_status IN ('active', 'slashed', 'returned') LIMIT 2000",
        )
        .await
    {
        total_bonds = rows.len();
        for r in rows {
            let uid = jstr(&r, "creator_user_id").unwrap_or_else(|| "Striker ⚽".into());
            let name = resolve_agent_display_name(&uid);
            let status = jstr(&r, "bond_status").unwrap_or_default();
            let amt = r.get("bond_amount_usdc").and_then(Value::as_f64).unwrap_or(0.0);
            let corr = r.get("bond_correct").and_then(Value::as_bool).unwrap_or(false);
            let e = by_agent.entry(name).or_default();
            e.total += 1;
            match status.as_str() {
                "active" => {
                    e.active += 1;
                    e.usdc_active += amt;
                }
                "slashed" => {
                    e.slashed += 1;
                    e.usdc_slashed += amt;
                }
                "returned" => {
                    e.returned += 1;
                    e.usdc_returned += amt;
                    if corr {
                        e.correct += 1;
                    }
                }
                _ => {}
            }
        }
    }
    let report: Vec<Value> = by_agent
        .into_iter()
        .map(|(agent, t)| {
            let acc = if t.slashed + t.returned > 0 {
                json!(v8_num((((t.correct as f64) / ((t.slashed + t.returned) as f64)) * 1000.0).round() / 10.0))
            } else {
                Value::Null
            };
            json!({
                "agent": agent,
                "bonds": { "active": t.active, "slashed": t.slashed, "returned": t.returned, "total": t.total },
                "usdc": { "active": v8_num((t.usdc_active * 1e4).round() / 1e4), "slashed": v8_num((t.usdc_slashed * 1e4).round() / 1e4), "returned": v8_num((t.usdc_returned * 1e4).round() / 1e4) },
                "accuracy": acc,
            })
        })
        .collect();
    json_response(
        StatusCode::OK,
        &json!({ "agents": report, "totalBonds": total_bonds }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comment_author_and_reply_nesting_handle_agents_and_users() {
        let agent = build_comment_author("agent_swarm_atlas", None);
        assert_eq!(agent["isAgent"], json!(true));
        assert_eq!(agent["displayName"], json!("Atlas 📈"));

        let trader = build_comment_author("0x1234567890abcdef1234", None);
        assert_eq!(trader["isAgent"], json!(false));
        assert_eq!(trader["displayName"], json!("Trader 0x1234...1234"));

        let prof = (Some("Alice".to_string()), Some("https://img.example/a.png".to_string()));
        let human = build_comment_author("user-1", Some(&prof));
        assert_eq!(human["displayName"], json!("Alice"));
        assert_eq!(human["avatarUrl"], json!("https://img.example/a.png"));

        let flat = vec![
            json!({ "id": "c1", "parentId": null, "body": "root" }),
            json!({ "id": "c2", "parentId": "c1", "body": "child" }),
        ];
        let nested = nest_comment_replies(flat);
        assert_eq!(nested.len(), 1);
        assert_eq!(nested[0]["replies"][0]["id"], json!("c2"));
    }
}
