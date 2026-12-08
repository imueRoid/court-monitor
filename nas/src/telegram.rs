use crate::{
    api::{blocking, Reply},
    auth::random_token,
    diagnostics::{Journal, Source},
    google::Google,
    store::{meta, now, set_meta, Store},
    web::{error, App},
};
use anyhow::Result;
use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use reqwest::{redirect, Client};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tokio::sync::Mutex;

const SECRET: &str = "telegram_credentials";
const DELIVERY: &str = "telegram_delivery";
const PAIR_SECONDS: f64 = 600.0;
const MESSAGE_LIMIT: usize = 4096;

pub struct Telegram {
    store: Store,
    vault: Arc<Google>,
    client: Client,
    api_root: String,
    gate: Mutex<Option<Pairing>>,
}

struct Pairing {
    token: String,
    username: String,
    code: String,
    expires: f64,
}

#[derive(Deserialize, Serialize)]
struct Connection {
    token: String,
    username: String,
    chat_id: i64,
}

#[derive(Default, Deserialize, Serialize)]
struct Delivery {
    cursor: i64,
    #[serde(default)]
    next_part: Option<(i64, usize)>,
    retry_at: f64,
    failures: u32,
    last_error: String,
    paused: bool,
}

struct Change {
    id: i64,
    court: String,
    number: String,
    party: String,
    kind: String,
    before: String,
    after: String,
}

struct BotError {
    message: &'static str,
    permanent: bool,
    delay: u64,
}

impl BotError {
    fn code(code: u16, retry_after: u64) -> Self {
        let (message, permanent) = match code {
            400 => (
                "텔레그램이 요청을 거부했습니다. 봇과 1:1 채팅을 시작했는지 확인하세요.",
                true,
            ),
            401 | 404 => (
                "봇 토큰을 확인할 수 없습니다. BotFather에서 토큰을 확인하고 다시 연결하세요.",
                true,
            ),
            403 => (
                "봇이 채팅에 메시지를 보낼 수 없습니다. 봇 차단을 해제하고 연결을 확인하세요.",
                true,
            ),
            409 => (
                "다른 앱이나 웹훅이 이 봇을 사용 중입니다. 이 설치 전용 봇을 만들어 연결하세요.",
                true,
            ),
            429 => (
                "텔레그램 전송 한도에 도달했습니다. 잠시 후 다시 시도합니다.",
                false,
            ),
            _ => (
                "텔레그램에 연결할 수 없습니다. 인터넷 연결을 확인하세요.",
                false,
            ),
        };
        Self {
            message,
            permanent,
            delay: retry_after.min(86_400),
        }
    }

    fn response(self) -> Response {
        let status = if self.permanent {
            StatusCode::UNPROCESSABLE_ENTITY
        } else {
            StatusCode::BAD_GATEWAY
        };
        error(status, self.message)
    }
}

fn valid_token(token: &str) -> bool {
    let Some((id, key)) = token.split_once(':') else {
        return false;
    };
    (4..=20).contains(&id.len())
        && id.bytes().all(|ch| ch.is_ascii_digit())
        && (20..=100).contains(&key.len())
        && key
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || b"_-".contains(&ch))
}

fn valid_username(name: &str) -> bool {
    (5..=32).contains(&name.len())
        && name
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == b'_')
}

fn matching_chat(updates: &Value, pairing: &Pairing) -> Option<i64> {
    let direct = format!("/start {}", pairing.code);
    let addressed = format!("/start@{} {}", pairing.username, pairing.code);
    let mut matched = None;
    for update in updates.as_array()? {
        let message = &update["message"];
        let Some(id) = message["chat"]["id"].as_i64() else {
            continue;
        };
        if id <= 0
            || message["chat"]["type"] != "private"
            || message["from"]["id"].as_i64() != Some(id)
            || !matches!(message["text"].as_str(), Some(text) if text == direct || text == addressed)
        {
            continue;
        }
        if matched.is_some_and(|other| other != id) {
            return None;
        }
        matched = Some(id);
    }
    matched
}

impl Change {
    fn message(&self) -> String {
        let label = match self.kind.as_str() {
            "hearing_added" => "기일 추가",
            "hearing_changed" => "기일 변경",
            "hearing_cancelled" => "기일 취소",
            "delivery" => "송달 정보 변경",
            "filing" => "서류 제출",
            "order" => "판결 주문 확인",
            "appeal" | "appeal_case" => "상소 정보 변경",
            "finality" => "확정 정보 확인",
            _ => "진행 정보 변경",
        };
        let mut heading = format!("사건 일정 관리 · {label}\n{} {}", self.court, self.number);
        let party = self.party.trim();
        if !party.is_empty() {
            heading.push_str(&format!("({party})"));
        }
        match (self.before.as_str(), self.after.as_str()) {
            ("", "") => heading,
            ("", after) => format!("{heading}\n\n{after}"),
            (before, "") => format!("{heading}\n\n{before}"),
            (before, after) => format!("{heading}\n\n변경 전\n{before}\n\n변경 후\n{after}"),
        }
    }
}

fn message_parts(message: &str) -> Vec<String> {
    const CONTINUED: &str = "사건 일정 관리 · 이어서\n";
    let mut parts = Vec::new();
    let mut start = 0;
    let mut units = 0;
    let mut prefix = "";
    // Count UTF-16 units so supplementary characters also fit the Bot API limit.
    for (index, character) in message.char_indices() {
        if units + character.len_utf16() > MESSAGE_LIMIT {
            parts.push(format!("{prefix}{}", &message[start..index]));
            start = index;
            prefix = CONTINUED;
            units = CONTINUED.encode_utf16().count();
        }
        units += character.len_utf16();
    }
    parts.push(format!("{prefix}{}", &message[start..]));
    parts
}

impl Telegram {
    pub fn new(store: Store, vault: Arc<Google>) -> Result<Self> {
        Ok(Self {
            store,
            vault,
            client: Client::builder()
                .timeout(Duration::from_secs(9))
                .redirect(redirect::Policy::none())
                .build()?,
            api_root: "https://api.telegram.org".into(),
            gate: Mutex::new(None),
        })
    }

    async fn call(
        &self,
        token: &str,
        method: &str,
        body: Value,
    ) -> std::result::Result<Value, BotError> {
        let offline = || BotError::code(502, 0);
        // Telegram embeds the token in the path. Never return or log the request URL or raw error.
        let mut response = self
            .client
            .post(format!("{}/bot{token}/{method}", self.api_root))
            .json(&body)
            .send()
            .await
            .map_err(|_| offline())?;
        let status = response.status();
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| offline())? {
            if bytes.len().saturating_add(chunk.len()) > 512 * 1024 {
                return Err(offline());
            }
            bytes.extend_from_slice(&chunk);
        }
        let mut data: Value =
            serde_json::from_slice(&bytes).map_err(|_| BotError::code(status.as_u16(), 0))?;
        if status.is_success() && data["ok"] == true {
            return Ok(data["result"].take());
        }
        let code = data["error_code"]
            .as_u64()
            .and_then(|code| u16::try_from(code).ok())
            .unwrap_or(status.as_u16());
        Err(BotError::code(
            code,
            data["parameters"]["retry_after"].as_u64().unwrap_or(0),
        ))
    }

    async fn send(
        &self,
        connection: &Connection,
        message: &str,
    ) -> std::result::Result<(), BotError> {
        self.call(&connection.token, "sendMessage", json!({
            "chat_id": connection.chat_id, "text": message, "link_preview_options": {"is_disabled": true}
        })).await.map(|_| ())
    }

    fn connection(&self) -> Result<Option<Connection>> {
        let db = self.store.connection()?;
        let secret = self.vault.secret(&db, SECRET)?;
        if secret.is_null() {
            return Ok(None);
        }
        let connection: Connection = serde_json::from_value(secret)?;
        anyhow::ensure!(
            valid_token(&connection.token),
            "invalid stored Telegram token"
        );
        Ok(Some(connection))
    }

    fn connect(&self, connection: &Connection) -> Result<()> {
        self.store.write(|db| {
            let cursor =
                db.query_row("SELECT COALESCE(MAX(id),0) FROM case_changes", [], |row| {
                    row.get(0)
                })?;
            self.vault
                .save(db, SECRET, &serde_json::to_value(connection)?)?;
            set_meta(
                db,
                DELIVERY,
                Delivery {
                    cursor,
                    ..Delivery::default()
                },
            )
        })
    }

    fn delivery(&self) -> Result<Delivery> {
        Ok(meta(&self.store.connection()?, DELIVERY)?.unwrap_or_default())
    }

    async fn deliver(&self) -> Result<()> {
        let Ok(mut pairing) = self.gate.try_lock() else {
            return Ok(());
        };
        if pairing.as_ref().is_some_and(|pair| pair.expires <= now()) {
            *pairing = None;
        }
        let Some((connection, mut state, change)) =
            tokio::task::block_in_place(|| self.next_change())?
        else {
            return Ok(());
        };
        let parts = message_parts(&change.message());
        let part = state
            .next_part
            .filter(|(id, index)| *id == change.id && *index < parts.len())
            .map_or(0, |(_, index)| index);
        match self.send(&connection, &parts[part]).await {
            Ok(()) if part + 1 == parts.len() => {
                state = Delivery {
                    cursor: change.id,
                    ..Delivery::default()
                };
            }
            Ok(()) => {
                state = Delivery {
                    cursor: state.cursor,
                    next_part: Some((change.id, part + 1)),
                    ..Delivery::default()
                };
            }
            Err(error) => {
                state.failures = state.failures.saturating_add(1);
                state.last_error = error.message.into();
                state.paused = error.permanent;
                state.retry_at =
                    now() + error.delay.max((10u64 << state.failures.min(5)).min(300)) as f64;
            }
        }
        tokio::task::block_in_place(|| self.store.set_meta(DELIVERY, state))
    }

    fn next_change(&self) -> Result<Option<(Connection, Delivery, Change)>> {
        let db = self.store.connection()?;
        let state: Delivery = meta(&db, DELIVERY)?.unwrap_or_default();
        if state.paused || state.retry_at > now() || meta::<String>(&db, SECRET)?.is_none() {
            return Ok(None);
        }
        let change = db.query_row(
            "SELECT x.id,c.court,c.case_number,c.party,x.kind,x.before_text,x.after_text
             FROM case_changes x JOIN cases c ON c.id=x.case_id
             WHERE x.id>?1 AND x.detected_at>=COALESCE((SELECT MAX(edited_at) FROM case_edit_history WHERE case_id=c.id),0)
             AND (x.kind!='finality' OR NOT EXISTS(SELECT 1 FROM lower_instance_cases WHERE id=c.id))
             ORDER BY x.id LIMIT 1",
            [state.cursor],
            |row| Ok(Change {
                id: row.get(0)?, court: row.get(1)?, number: row.get(2)?, party: row.get(3)?,
                kind: row.get(4)?, before: row.get(5)?, after: row.get(6)?,
            }),
        ).optional()?;
        let Some(change) = change else {
            return Ok(None);
        };
        Ok(self
            .connection()?
            .map(|connection| (connection, state, change)))
    }

    pub async fn run(&self, journal: Journal) {
        let mut errored = false;
        loop {
            let failed = self.deliver().await.is_err();
            if failed && !errored {
                journal.record(
                    Source::Server,
                    "Telegram delivery state could not be saved or read",
                );
            }
            errored = failed;
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }
}

pub fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/api/telegram", get(status))
        .route("/api/telegram/start", post(start))
        .route("/api/telegram/confirm", post(confirm))
        .route("/api/telegram/test", post(test_message))
        .route("/api/telegram/disconnect", post(disconnect))
}

async fn status(State(app): State<Arc<App>>) -> Reply<Response> {
    let telegram = app.telegram.clone();
    let pair = telegram.gate.lock().await;
    let pending = pair
        .as_ref()
        .filter(|pair| pair.expires > now())
        .map(pairing_json);
    drop(pair);
    blocking(move || {
        let linked = telegram.connection()?.map(|item| item.username);
        let delivery = telegram.delivery()?;
        Ok(Json(
            json!({"bot": linked, "pending": pending, "last_error": delivery.last_error,
            "paused": delivery.paused}),
        )
        .into_response())
    })
    .await
}

fn pairing_json(pair: &Pairing) -> Value {
    json!({"url": format!("https://t.me/{}?start={}", pair.username, pair.code),
        "bot": pair.username})
}

#[derive(Deserialize)]
struct TokenInput {
    token: String,
}

fn busy() -> Response {
    error(
        StatusCode::CONFLICT,
        "텔레그램 작업이 진행 중입니다. 잠시 후 다시 시도하세요.",
    )
}

async fn start(State(app): State<Arc<App>>, Json(input): Json<TokenInput>) -> Reply<Response> {
    let token = input.token.trim();
    if !valid_token(token) {
        return Ok(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "BotFather가 발급한 봇 토큰 전체를 입력하세요.",
        ));
    }
    let telegram = &app.telegram;
    let Ok(mut pair) = telegram.gate.try_lock() else {
        return Ok(busy());
    };
    let bot = match telegram.call(token, "getMe", json!({})).await {
        Ok(bot) => bot,
        Err(error) => return Ok(error.response()),
    };
    let Some(username) = bot["username"]
        .as_str()
        .filter(|value| valid_username(value))
    else {
        return Ok(error(
            StatusCode::BAD_GATEWAY,
            "텔레그램 봇 이름을 확인하지 못했습니다.",
        ));
    };
    if bot["is_bot"] != true {
        return Ok(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "텔레그램 봇 토큰을 입력하세요.",
        ));
    }
    let pairing = Pairing {
        token: token.into(),
        username: username.into(),
        code: random_token::<24>()?,
        expires: now() + PAIR_SECONDS,
    };
    let result = pairing_json(&pairing);
    *pair = Some(pairing);
    Ok(Json(result).into_response())
}

async fn confirm(State(app): State<Arc<App>>) -> Reply<Response> {
    let telegram = &app.telegram;
    let Ok(mut pending) = telegram.gate.try_lock() else {
        return Ok(busy());
    };
    let Some(pairing) = pending.as_ref().filter(|pairing| pairing.expires > now()) else {
        *pending = None;
        return Ok(error(
            StatusCode::CONFLICT,
            "연결 시간이 지났습니다. 토큰을 다시 입력해 연결을 시작하세요.",
        ));
    };
    let updates = match telegram
        .call(
            &pairing.token,
            "getUpdates",
            json!({
                "offset": -25, "limit": 25, "timeout": 0, "allowed_updates": ["message"]
            }),
        )
        .await
    {
        Ok(updates) => updates,
        Err(error) => return Ok(error.response()),
    };
    let Some(chat_id) = matching_chat(&updates, pairing) else {
        return Ok(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "텔레그램 연결 링크를 열고 봇의 시작 버튼을 누른 뒤 다시 확인하세요.",
        ));
    };
    let connection = Connection {
        token: pairing.token.clone(),
        username: pairing.username.clone(),
        chat_id,
    };
    if let Err(error) = telegram
        .send(
            &connection,
            "사건 일정 관리 · 텔레그램 알림이 연결되었습니다.",
        )
        .await
    {
        return Ok(error.response());
    }
    let username = connection.username.clone();
    let telegram = telegram.clone();
    blocking(move || telegram.connect(&connection)).await?;
    *pending = None;
    Ok(Json(json!({"bot": username})).into_response())
}

async fn test_message(State(app): State<Arc<App>>) -> Reply<Response> {
    let telegram = &app.telegram;
    let Ok(_gate) = telegram.gate.try_lock() else {
        return Ok(busy());
    };
    let stored = telegram.clone();
    let connection = blocking(move || stored.connection()).await?;
    let Some(connection) = connection else {
        return Ok(error(
            StatusCode::CONFLICT,
            "먼저 텔레그램 봇을 연결하세요.",
        ));
    };
    if let Err(error) = telegram
        .send(&connection, "사건 일정 관리 · 테스트 알림입니다.")
        .await
    {
        return Ok(error.response());
    }
    let stored = telegram.clone();
    blocking(move || {
        let state = stored.delivery()?;
        stored.store.set_meta(
            DELIVERY,
            Delivery {
                cursor: state.cursor,
                next_part: state.next_part,
                ..Delivery::default()
            },
        )
    })
    .await?;
    Ok(Json(json!({"ok": true})).into_response())
}

async fn disconnect(State(app): State<Arc<App>>) -> Reply<Response> {
    let telegram = &app.telegram;
    let Ok(mut pair) = telegram.gate.try_lock() else {
        return Ok(busy());
    };
    let store = telegram.store.clone();
    blocking(move || {
        store.write(|db| {
            db.execute(
                "DELETE FROM meta WHERE key IN (?1,?2)",
                params![SECRET, DELIVERY],
            )?;
            Ok(())
        })
    })
    .await?;
    *pair = None;
    Ok(Json(json!({"ok": true})).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Settings, store::CaseInput};
    use std::sync::atomic::{AtomicBool, Ordering};

    const TOKEN: &str = "123456:fixture_TOKEN_for_telegram";

    #[test]
    fn uses_only_the_matching_one_to_one_chat() {
        let pair = Pairing {
            token: TOKEN.into(),
            username: "fixture_bot".into(),
            code: "private-code".into(),
            expires: now() + PAIR_SECONDS,
        };
        let update = |id: i64, kind: &str, text: &str| json!({"message":{"chat":{"id":id,"type":kind},"from":{"id":id},"text":text}});
        let updates = json!([
            update(7, "private", "/start other-code"),
            update(-10, "supergroup", "/start private-code"),
            update(19, "private", "/start@fixture_bot private-code"),
        ]);
        assert_eq!(matching_chat(&updates, &pair), Some(19));
        let forwarded = json!([
            update(19, "private", "/start private-code"),
            update(21, "private", "/start private-code")
        ]);
        assert_eq!(matching_chat(&forwarded, &pair), None);
        assert!(valid_token(TOKEN));
        assert!(!valid_token("12345:token/escape?"));
    }

    #[test]
    fn renders_added_changed_and_cancelled_entries_and_splits_long_text() {
        let mut change = Change {
            id: 7,
            court: "가상지법".into(),
            number: "2026가단19".into(),
            party: "가상당사자".into(),
            kind: "hearing_changed".into(),
            before: "2026-12-10 10:00 변론 제1법정".into(),
            after: "2026-12-17 14:00 변론 제2법정".into(),
        };
        assert!(change.message().ends_with(
            "변경 전\n2026-12-10 10:00 변론 제1법정\n\n변경 후\n2026-12-17 14:00 변론 제2법정"
        ));
        change.kind = "hearing_cancelled".into();
        change.after.clear();
        assert!(change
            .message()
            .ends_with("\n\n2026-12-10 10:00 변론 제1법정"));
        change.kind = "order".into();
        change.before.clear();
        change.after = format!("원고일부승\n{}", "법원😀".repeat(2300));
        let message = change.message();
        assert!(message
            .starts_with("사건 일정 관리 · 판결 주문 확인\n가상지법 2026가단19(가상당사자)\n\n"));
        let parts = message_parts(&message);
        assert!(parts.len() > 1);
        assert!(parts
            .iter()
            .all(|part| part.encode_utf16().count() <= MESSAGE_LIMIT));
        let joined = parts
            .iter()
            .map(|part| {
                part.strip_prefix("사건 일정 관리 · 이어서\n")
                    .unwrap_or(part)
            })
            .collect::<String>();
        assert_eq!(joined, message);
        assert!(joined.contains("원고일부승"));
        let legacy: Delivery = serde_json::from_value(json!({
            "cursor": 19, "retry_at": 0.0, "failures": 0, "last_error": "", "paused": false
        }))
        .unwrap();
        assert_eq!(legacy.cursor, 19);
        assert!(legacy.next_part.is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sends_full_change_details_and_resumes_after_a_rate_limit() -> Result<()> {
        use axum::extract::Path;
        use tokio::net::TcpListener;

        let folder = tempfile::tempdir()?;
        let store = Store::open(&folder.path().join("cases.sqlite3"))?;
        let vault = Arc::new(Google::new(store.clone(), Arc::new(Settings::from_env()?))?);
        let mut telegram = Telegram::new(store.clone(), vault)?;
        let cases = store.import(&[
            CaseInput {
                court: "가상지법".into(),
                case_number: "2026가단19".into(),
                party: "가상당사자".into(),
                representative: None,
            },
            CaseInput {
                court: "가상지법".into(),
                case_number: "2026가단19".into(),
                party: "다른당사자".into(),
                representative: None,
            },
            CaseInput {
                court: "가상고법".into(),
                case_number: "2026나20".into(),
                party: "가상당사자".into(),
                representative: None,
            },
        ])?;
        let change = |case: &str, kind, before, after| {
            store.write(|db| {
                db.execute(
                    "INSERT INTO case_changes(case_id,detected_at,kind,before_text,after_text)
                VALUES(?1,?2,?3,?4,?5)",
                    params![case, now(), kind, before, after],
                )?;
                Ok(())
            })
        };
        let got = Arc::new(Mutex::new(Vec::<Value>::new()));
        let rate_limited = Arc::new(AtomicBool::new(false));
        let mock = Router::new().route(
            "/{bot}/sendMessage",
            post({
                let got = got.clone();
                let rate_limited = rate_limited.clone();
                move |Path(bot): Path<String>, Json(body): Json<Value>| {
                    let got = got.clone();
                    let rate_limited = rate_limited.clone();
                    async move {
                        assert_eq!(bot, format!("bot{TOKEN}"));
                        if rate_limited.swap(false, Ordering::SeqCst) {
                            return (
                                StatusCode::TOO_MANY_REQUESTS,
                                Json(json!({
                                    "ok": false, "error_code": 429, "parameters":{"retry_after":30}
                                })),
                            );
                        }
                        got.lock().await.push(body);
                        (
                            StatusCode::OK,
                            Json(json!({"ok":true,"result":{"message_id":1}})),
                        )
                    }
                }
            }),
        );
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        telegram.api_root = format!("http://{}", listener.local_addr()?);
        telegram.client = Client::builder().no_proxy().build()?;
        let server = tokio::spawn(async move { axum::serve(listener, mock).await });
        change(&cases[0], "order", "", "발송 전에 확정된 가상 판결")?;
        telegram.connect(&Connection {
            token: TOKEN.into(),
            username: "fixture_bot".into(),
            chat_id: 19,
        })?;
        let saved = meta::<String>(&store.connection()?, SECRET)?.unwrap();
        assert!(!saved.contains(TOKEN));
        let cursor = telegram.delivery()?.cursor;
        assert!(telegram.next_change()?.is_none());
        let detail = format!(
            "2026-12-07 · 피고 준비서면 제출\n{}",
            "가상내용😀".repeat(1000)
        );
        change(&cases[0], "filing", "", &detail)?;
        change(&cases[1], "order", "", "가상 판결 주문")?;
        change(&cases[0], "finality", "", "확정됨 (2026.12.01)")?;
        store.write(|db| {
            db.execute(
                "INSERT INTO case_links VALUES (?1,?2)",
                params![cases[0], cases[2]],
            )?;
            Ok(())
        })?;
        change(&cases[2], "finality", "", "확정됨 (2026.12.07)")?;
        telegram.deliver().await?;
        assert_eq!(got.lock().await.len(), 1);
        assert_eq!(telegram.delivery()?.cursor, cursor);
        assert!(telegram.delivery()?.next_part.is_some());
        rate_limited.store(true, Ordering::SeqCst);
        telegram.deliver().await?;
        let mut delivery = telegram.delivery()?;
        assert_eq!(delivery.cursor, cursor);
        assert!(delivery.next_part.is_some_and(|(_, index)| index == 1));
        assert!(!delivery.paused && delivery.retry_at > now());
        telegram.deliver().await?;
        assert_eq!(got.lock().await.len(), 1);
        delivery.retry_at = 0.0;
        store.set_meta(DELIVERY, delivery)?;
        for _ in 0..4 {
            telegram.deliver().await?;
        }
        let sent = got.lock().await;
        assert_eq!(sent.len(), 4);
        assert!(sent.iter().all(|message| message["chat_id"] == 19));
        let text = sent[..2]
            .iter()
            .map(|message| {
                let text = message["text"].as_str().unwrap();
                text.strip_prefix("사건 일정 관리 · 이어서\n")
                    .unwrap_or(text)
            })
            .collect::<String>();
        assert!(text.starts_with("사건 일정 관리 · 서류 제출\n가상지법 2026가단19(가상당사자)\n\n"));
        assert!(text.ends_with(&detail));
        assert!(!text.contains("발송 전에 확정된 가상 판결"));
        assert_eq!(
            sent[2]["text"],
            "사건 일정 관리 · 판결 주문 확인\n가상지법 2026가단19(다른당사자)\n\n가상 판결 주문"
        );
        assert_eq!(
            sent[3]["text"],
            "사건 일정 관리 · 확정 정보 확인\n가상고법 2026나20(가상당사자)\n\n확정됨 (2026.12.07)"
        );
        assert!(telegram.delivery()?.cursor > cursor);
        assert!(telegram.delivery()?.last_error.is_empty());
        server.abort();
        Ok(())
    }
}
